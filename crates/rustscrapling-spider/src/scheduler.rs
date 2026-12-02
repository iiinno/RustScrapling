//! Priority queue with URL deduplication, mirroring upstream
//! `scrapling.spiders.scheduler`.
//!
//! Higher priorities are dequeued first. For equal priorities the crawl
//! strategy decides: `bfs` returns the oldest queued request, `dfs` the newest.
//! Duplicate URLs are filtered unless `dont_filter` is set. Dequeued requests
//! stay tracked until [`Scheduler::complete`], so a checkpoint never loses an
//! in-flight request.

use super::SpiderRequest;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};

/// Upstream `crawl_strategy`; an unknown strategy is unrepresentable here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CrawlStrategy {
    #[default]
    Bfs,
    Dfs,
}

/// Upstream `Request.update_fingerprint` options, also used by the scheduler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FingerprintOptions {
    pub include_kwargs: bool,
    pub include_headers: bool,
    pub keep_fragments: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SchedulerConfig {
    pub fingerprint: FingerprintOptions,
    pub crawl_strategy: CrawlStrategy,
}

/// A request waiting to be dispatched, with the crawl depth Rust tracks in
/// addition to the upstream request identity.
#[derive(Clone, Debug)]
pub struct QueuedEntry {
    pub request: SpiderRequest,
    pub depth: usize,
}

/// A request handed out by [`Scheduler::dequeue`]; pass its ticket back to
/// [`Scheduler::complete`] once processing finishes.
#[derive(Clone, Debug)]
pub struct ScheduledRequest {
    pub ticket: u64,
    pub request: SpiderRequest,
    pub depth: usize,
}

/// Checkpoint payload of the scheduler: pending and in-flight requests in
/// dequeue order, plus every fingerprint seen so far.
#[derive(Clone, Debug, Default)]
pub struct SchedulerSnapshot {
    pub entries: Vec<QueuedEntry>,
    pub seen: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct HeapKey {
    priority: i32,
    counter: i64,
    ticket: u64,
}

impl PartialEq for HeapKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for HeapKey {}

impl PartialOrd for HeapKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapKey {
    /// Greater means "dequeued first": higher priority, then the lowest
    /// counter (oldest for bfs, newest for dfs), then the ticket.
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.counter.cmp(&self.counter))
            .then_with(|| other.ticket.cmp(&self.ticket))
    }
}

#[derive(Clone, Debug)]
struct Entry {
    key: HeapKey,
    queued: QueuedEntry,
}

#[derive(Clone, Debug, Default)]
pub struct Scheduler {
    config: SchedulerConfig,
    seen: HashSet<String>,
    heap: BinaryHeap<HeapKey>,
    pending: HashMap<u64, Entry>,
    inflight: HashMap<u64, Entry>,
    next_ticket: u64,
    counter: i64,
}

impl Scheduler {
    pub fn new(config: SchedulerConfig) -> Self {
        Self {
            config,
            next_ticket: 1,
            ..Self::default()
        }
    }

    pub fn config(&self) -> SchedulerConfig {
        self.config
    }

    /// Request identity under this scheduler's fingerprint options.
    pub fn fingerprint(&self, request: &SpiderRequest) -> String {
        request.update_fingerprint(self.config.fingerprint)
    }

    /// Whether this fingerprint was ever queued.
    pub fn has_seen(&self, fingerprint: &str) -> bool {
        self.seen.contains(fingerprint)
    }

    /// Add a request to the queue. Returns `false` when the fingerprint was
    /// already queued and the request did not opt out of filtering.
    pub fn enqueue(&mut self, entry: QueuedEntry) -> bool {
        let fingerprint = self.fingerprint(&entry.request);
        if !entry.request.dont_filter && self.seen.contains(&fingerprint) {
            return false;
        }
        self.seen.insert(fingerprint);
        let step = match self.config.crawl_strategy {
            CrawlStrategy::Bfs => 1,
            CrawlStrategy::Dfs => -1,
        };
        self.counter += step;
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        let key = HeapKey {
            priority: entry.request.priority,
            counter: self.counter,
            ticket,
        };
        self.heap.push(key);
        let stored = Entry { key, queued: entry };
        self.pending.insert(ticket, stored);
        true
    }

    /// Take the next request. It stays tracked until [`Self::complete`].
    pub fn dequeue(&mut self) -> Option<ScheduledRequest> {
        let key = self.heap.pop()?;
        let entry = self.pending.remove(&key.ticket)?;
        let depth = entry.queued.depth;
        // Keep the entry intact for snapshotting, so an in-flight request is
        // still part of a checkpoint.
        let request = entry.queued.request.clone();
        self.inflight.insert(key.ticket, entry);
        Some(ScheduledRequest {
            ticket: key.ticket,
            request,
            depth,
        })
    }

    /// Mark a request as finished so it stops being tracked for checkpoints.
    /// Completing an unknown or already completed ticket is a no-op.
    pub fn complete(&mut self, ticket: u64) {
        self.inflight.remove(&ticket);
    }

    /// Number of queued (not yet dequeued) requests, as upstream `__len__`.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Snapshot in dequeue order, including in-flight requests. The result is a
    /// copy: mutating it cannot change the scheduler.
    pub fn snapshot(&self) -> SchedulerSnapshot {
        let total = self.pending.len() + self.inflight.len();
        let mut ordered: Vec<&Entry> = Vec::with_capacity(total);
        ordered.extend(self.pending.values());
        ordered.extend(self.inflight.values());
        ordered.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.key));
        let mut entries = Vec::with_capacity(ordered.len());
        for entry in ordered {
            entries.push(entry.queued.clone());
        }
        let mut seen: Vec<String> = Vec::with_capacity(self.seen.len());
        for fingerprint in &self.seen {
            seen.push(fingerprint.clone());
        }
        seen.sort_unstable();
        SchedulerSnapshot { entries, seen }
    }

    /// Restore a snapshot. The seen set is replaced by the snapshot's, and new
    /// fingerprints are assigned so the saved dequeue order is preserved.
    pub fn restore(&mut self, snapshot: &SchedulerSnapshot) {
        self.seen = snapshot.seen.iter().cloned().collect();
        self.seen.reserve(snapshot.entries.len());
        self.pending.reserve(snapshot.entries.len());
        self.heap.reserve(snapshot.entries.len());
        let step = match self.config.crawl_strategy {
            CrawlStrategy::Bfs => 1,
            CrawlStrategy::Dfs => -1,
        };
        let mut ordered: Vec<&QueuedEntry> = snapshot.entries.iter().collect();
        if matches!(self.config.crawl_strategy, CrawlStrategy::Dfs) {
            ordered.reverse();
        }
        for queued in ordered {
            let fingerprint = self.fingerprint(&queued.request);
            self.seen.insert(fingerprint);
            self.counter += step;
            let ticket = self.next_ticket;
            self.next_ticket += 1;
            let key = HeapKey {
                priority: queued.request.priority,
                counter: self.counter,
                ticket,
            };
            self.heap.push(key);
            let stored = Entry {
                key,
                queued: queued.clone(),
            };
            self.pending.insert(ticket, stored);
        }
    }
}
