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
use std::hash::{BuildHasherDefault, Hasher};

/// Fast zero-overhead hasher for pre-hashed 32-byte Blake3 digests.
/// Because Blake3 output is already cryptographically uniformly distributed,
/// reading its leading 8 bytes directly avoids redundant SipHash work.
#[derive(Default)]
struct Blake3PrefixHasher(u64);

impl Hasher for Blake3PrefixHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
        } else {
            let mut acc = 0u64;
            for &b in bytes {
                acc = (acc << 8) | u64::from(b);
            }
            self.0 = acc;
        }
    }
}

/// Fast multiplicative mixer for monotonic `u64` ticket keys.
#[derive(Default)]
struct TicketHasher(u64);

impl Hasher for TicketHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self
                .0
                .wrapping_mul(0x517c_c1b7_2722_0a95)
                .wrapping_add(u64::from(b));
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

#[inline]
fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Decode a lowercase 64-character hex Blake3 fingerprint into compact 32 bytes
/// without heap allocation. Returns `None` for non-hex or non-64-byte legacy keys.
#[inline]
fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = decode_hex_nibble(bytes[i * 2])?;
        let lo = decode_hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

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

/// 24-byte heap key carrying `slot` directly into the `Scheduler::slab`,
/// eliminating per-item heap allocations and the secondary `pending` HashMap.
#[derive(Clone, Copy, Debug)]
struct HeapKey {
    priority: i32,
    slot: u32,
    counter: i64,
    ticket: u64,
}

impl PartialEq for HeapKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for HeapKey {}

impl PartialOrd for HeapKey {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HeapKey {
    /// Greater means "dequeued first": higher priority, then the lowest
    /// counter (oldest for bfs, newest for dfs), then the ticket.
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.priority
            .cmp(&other.priority)
            .then_with(|| other.counter.cmp(&self.counter))
            .then_with(|| other.ticket.cmp(&self.ticket))
    }
}

#[derive(Clone, Debug)]
struct SlotEntry {
    key: HeapKey,
    queued: QueuedEntry,
}

#[derive(Clone, Debug, Default)]
pub struct Scheduler {
    config: SchedulerConfig,
    /// Compact 32-byte Blake3 fingerprints (zero heap allocation per URL).
    seen: HashSet<[u8; 32], BuildHasherDefault<Blake3PrefixHasher>>,
    /// Fallback set for any non-64-hex legacy fingerprints loaded via `restore`.
    legacy_seen: HashSet<String>,
    heap: BinaryHeap<HeapKey>,
    /// Contiguous arena holding both pending and in-flight entries with zero
    /// per-request Box allocations.
    slab: Vec<Option<SlotEntry>>,
    free_slots: Vec<u32>,
    /// Compact `ticket -> slab slot` index for in-flight requests.
    inflight: HashMap<u64, u32, BuildHasherDefault<TicketHasher>>,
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
        if let Some(bytes) = decode_hex_32(fingerprint) {
            self.seen.contains(&bytes)
        } else {
            self.legacy_seen.contains(fingerprint)
        }
    }

    /// Fast internal membership check using raw 32-byte Blake3 digest.
    #[inline]
    pub(crate) fn has_seen_bytes(&self, digest: &[u8; 32]) -> bool {
        self.seen.contains(digest)
    }

    #[inline]
    fn alloc_slot(&mut self, entry: SlotEntry) -> u32 {
        if let Some(slot) = self.free_slots.pop() {
            self.slab[slot as usize] = Some(entry);
            slot
        } else {
            let slot = self.slab.len() as u32;
            self.slab.push(Some(entry));
            slot
        }
    }

    /// Add a request to the queue. Returns `false` when the fingerprint was
    /// already queued and the request did not opt out of filtering.
    pub fn enqueue(&mut self, entry: QueuedEntry) -> bool {
        let digest = entry.request.fingerprint_bytes(self.config.fingerprint);
        if !entry.request.dont_filter && self.seen.contains(&digest) {
            return false;
        }
        self.seen.insert(digest);
        let step = match self.config.crawl_strategy {
            CrawlStrategy::Bfs => 1,
            CrawlStrategy::Dfs => -1,
        };
        self.counter += step;
        let ticket = self.next_ticket;
        self.next_ticket += 1;
        let slot = self
            .free_slots
            .last()
            .copied()
            .unwrap_or(self.slab.len() as u32);
        let key = HeapKey {
            priority: entry.request.priority,
            slot,
            counter: self.counter,
            ticket,
        };
        let actual_slot = self.alloc_slot(SlotEntry { key, queued: entry });
        debug_assert_eq!(actual_slot, slot);
        self.heap.push(key);
        true
    }

    /// Take the next request. It stays tracked until [`Self::complete`].
    pub fn dequeue(&mut self) -> Option<ScheduledRequest> {
        let key = self.heap.pop()?;
        let slot_entry = self.slab.get(key.slot as usize)?.as_ref()?;
        let depth = slot_entry.queued.depth;
        // Keep the entry in the slab for snapshotting until `complete`.
        let request = slot_entry.queued.request.clone();
        self.inflight.insert(key.ticket, key.slot);
        Some(ScheduledRequest {
            ticket: key.ticket,
            request,
            depth,
        })
    }

    /// Mark a request as finished so it stops being tracked for checkpoints.
    /// Completing an unknown or already completed ticket is a no-op.
    #[inline]
    pub fn complete(&mut self, ticket: u64) {
        if let Some(slot) = self.inflight.remove(&ticket) {
            if let Some(cell) = self.slab.get_mut(slot as usize) {
                *cell = None;
                self.free_slots.push(slot);
            }
            if self.heap.is_empty() && self.inflight.is_empty() {
                self.slab.clear();
                self.free_slots.clear();
                if self.slab.capacity() > 1024 {
                    self.slab.shrink_to_fit();
                    self.free_slots.shrink_to_fit();
                }
            }
        }
    }

    /// Number of queued (not yet dequeued) requests, as upstream `__len__`.
    #[inline]
    pub fn len(&self) -> usize {
        self.heap.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.heap.is_empty()
    }

    /// Snapshot in dequeue order, including in-flight requests. The result is a
    /// copy: mutating it cannot change the scheduler.
    pub fn snapshot(&self) -> SchedulerSnapshot {
        let total = self.heap.len() + self.inflight.len();
        let mut ordered: Vec<&SlotEntry> = Vec::with_capacity(total);
        for entry in self.slab.iter().flatten() {
            ordered.push(entry);
        }
        ordered.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.key));
        let mut entries = Vec::with_capacity(ordered.len());
        for entry in ordered {
            entries.push(entry.queued.clone());
        }
        let mut seen: Vec<String> = Vec::with_capacity(self.seen.len() + self.legacy_seen.len());
        for digest in &self.seen {
            seen.push(blake3::Hash::from_bytes(*digest).to_hex().to_string());
        }
        for legacy in &self.legacy_seen {
            seen.push(legacy.clone());
        }
        seen.sort_unstable();
        SchedulerSnapshot { entries, seen }
    }

    /// Restore a snapshot. The seen set is replaced by the snapshot's, and new
    /// fingerprints are assigned so the saved dequeue order is preserved.
    pub fn restore(&mut self, snapshot: &SchedulerSnapshot) {
        self.seen.clear();
        self.legacy_seen.clear();
        self.seen
            .reserve(snapshot.seen.len() + snapshot.entries.len());
        for fingerprint in &snapshot.seen {
            if let Some(bytes) = decode_hex_32(fingerprint) {
                self.seen.insert(bytes);
            } else {
                self.legacy_seen.insert(fingerprint.clone());
            }
        }
        self.heap.reserve(snapshot.entries.len());
        self.slab.reserve(snapshot.entries.len());
        let step = match self.config.crawl_strategy {
            CrawlStrategy::Bfs => 1,
            CrawlStrategy::Dfs => -1,
        };
        let mut ordered: Vec<&QueuedEntry> = snapshot.entries.iter().collect();
        if matches!(self.config.crawl_strategy, CrawlStrategy::Dfs) {
            ordered.reverse();
        }
        for queued in ordered {
            let digest = queued.request.fingerprint_bytes(self.config.fingerprint);
            self.seen.insert(digest);
            self.counter += step;
            let ticket = self.next_ticket;
            self.next_ticket += 1;
            let slot = self
                .free_slots
                .last()
                .copied()
                .unwrap_or(self.slab.len() as u32);
            let key = HeapKey {
                priority: queued.request.priority,
                slot,
                counter: self.counter,
                ticket,
            };
            let actual_slot = self.alloc_slot(SlotEntry {
                key,
                queued: queued.clone(),
            });
            debug_assert_eq!(actual_slot, slot);
            self.heap.push(key);
        }
    }
}
