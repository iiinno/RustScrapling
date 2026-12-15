use rustscrapling_daemon::{
    decode_ipc_frame, encode_ipc_frame_into, parse_proc_statm_rss_bytes, sample_process_rss_bytes,
    sample_process_rss_mib, DaemonClient, DaemonConfig, DaemonRequest, DaemonResponse,
    DaemonServer, FetchBackend, FetchFuture, FetchRequest, FetchResult, FetchTier, PoolError,
    PoolKey, SlotFactory, SpawnFuture, Status, WarmBrowserPool, WarmPoolConfig, WarmPoolStatus,
    WarmSlot,
};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct MockSlot {
    id: u64,
    healthy: Arc<AtomicBool>,
    dropped: Arc<AtomicUsize>,
}

impl WarmSlot for MockSlot {
    fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }
}

impl Drop for MockSlot {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct MockFactory {
    next_id: Arc<AtomicU64>,
    dropped: Arc<AtomicUsize>,
    spawn_delay: Duration,
    fail_spawns: Arc<AtomicBool>,
}

impl MockFactory {
    fn new() -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
            dropped: Arc::new(AtomicUsize::new(0)),
            spawn_delay: Duration::ZERO,
            fail_spawns: Arc::new(AtomicBool::new(false)),
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.spawn_delay = delay;
        self
    }

    fn dropped_count(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl SlotFactory for MockFactory {
    type Slot = MockSlot;
    type Error = &'static str;

    fn spawn<'a>(&'a self, _key: &'a PoolKey) -> SpawnFuture<'a, Self::Slot, Self::Error> {
        let next_id = Arc::clone(&self.next_id);
        let dropped = Arc::clone(&self.dropped);
        let delay = self.spawn_delay;
        let fail = Arc::clone(&self.fail_spawns);
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if fail.load(Ordering::Acquire) {
                return Err("spawn failed");
            }
            let id = next_id.fetch_add(1, Ordering::Relaxed);
            Ok(MockSlot {
                id,
                healthy: Arc::new(AtomicBool::new(true)),
                dropped,
            })
        })
    }
}

struct NoopBackend;

impl FetchBackend for NoopBackend {
    fn fetch<'a>(&'a self, _request: FetchRequest) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchResult {
                status: 200,
                final_url: "https://example.com/".into(),
                headers: Vec::new(),
                body: b"ok".to_vec(),
                tier: FetchTier::Http,
                protocol: Some("HTTP/2".into()),
                actions: Vec::new(),
                auth: None,
            })
        })
    }
}

#[tokio::test]
async fn warm_hit_reuses_slot_isolated_by_backend_and_profile_key() {
    let factory = MockFactory::new();
    let pool = WarmBrowserPool::with_defaults(factory);

    let cdp_default = PoolKey::new("cdp", "default");
    let cdp_work = PoolKey::new("cdp", "work");
    let headed_default = PoolKey::new("headed", "default");

    let first_id = {
        let guard = pool.acquire(&cdp_default).await.unwrap();
        assert!(!guard.is_warm_hit());
        assert_eq!(guard.reuse_count(), 1);
        assert_eq!(pool.stats().active_slots, 1);
        assert_eq!(pool.stats().cold_spawns, 1);
        guard.id
    };

    assert_eq!(pool.stats().active_slots, 0);
    assert_eq!(pool.stats().idle_slots, 1);

    // Same key hits the warm slot.
    {
        let guard = pool.acquire(&cdp_default).await.unwrap();
        assert!(guard.is_warm_hit());
        assert_eq!(guard.id, first_id);
        assert_eq!(guard.reuse_count(), 2);
        assert_eq!(pool.stats().warm_hits, 1);
        assert_eq!(pool.stats().cold_spawns, 1);
    }

    // Different profile key and different backend kind each get isolated slots.
    let work_id = {
        let guard = pool.acquire(&cdp_work).await.unwrap();
        assert!(!guard.is_warm_hit());
        guard.id
    };
    let headed_id = {
        let guard = pool.acquire(&headed_default).await.unwrap();
        assert!(!guard.is_warm_hit());
        guard.id
    };

    assert_ne!(first_id, work_id);
    assert_ne!(first_id, headed_id);
    assert_ne!(work_id, headed_id);

    let stats = pool.stats();
    assert_eq!(stats.warm_hits, 1);
    assert_eq!(stats.cold_spawns, 3);
    assert_eq!(stats.active_slots, 0);
    assert_eq!(stats.idle_slots, 3);
    assert_eq!(stats.evictions, 0);
}

#[tokio::test]
async fn semaphore_bounds_concurrency_deterministically() {
    let factory = MockFactory::new();
    let pool = WarmBrowserPool::new(
        factory,
        WarmPoolConfig {
            max_concurrency: 2,
            max_total_idle: 4,
            max_idle_per_key: 4,
            ..WarmPoolConfig::default()
        },
    );
    let key = PoolKey::new("cdp", "default");

    // Hold both permits and verify try_acquire returns Ok(None).
    let g1 = pool.acquire(&key).await.unwrap();
    let g2 = pool.acquire(&key).await.unwrap();
    assert!(pool.try_acquire(&key).await.unwrap().is_none());
    drop(g1);
    drop(g2);

    // Run 6 concurrent tasks competing for 2 permits.
    let current = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();
    for _ in 0..6 {
        let pool = pool.clone();
        let key = key.clone();
        let current = Arc::clone(&current);
        let peak = Arc::clone(&peak);
        handles.push(tokio::spawn(async move {
            let _guard = pool.acquire(&key).await.unwrap();
            let now = current.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            current.fetch_sub(1, Ordering::SeqCst);
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }

    assert_eq!(peak.load(Ordering::SeqCst), 2);
    assert_eq!(pool.stats().active_slots, 0);
    assert_eq!(pool.stats().idle_slots, 2);
    assert_eq!(pool.stats().cold_spawns, 2);
    assert_eq!(pool.stats().warm_hits, 6);
}

#[tokio::test]
async fn idle_ttl_reaping_evicts_expired_slots_and_preserves_fresh_ones() {
    let factory = MockFactory::new();
    let pool = WarmBrowserPool::new(
        factory.clone(),
        WarmPoolConfig {
            idle_ttl: Duration::from_millis(45),
            ..WarmPoolConfig::default()
        },
    );

    let stale_key = PoolKey::new("cdp", "stale");
    let fresh_key = PoolKey::new("cdp", "fresh");

    drop(pool.acquire(&stale_key).await.unwrap());
    tokio::time::sleep(Duration::from_millis(60)).await;
    drop(pool.acquire(&fresh_key).await.unwrap());

    let reaped = pool.reap_idle();
    assert_eq!(reaped, 1);
    assert_eq!(factory.dropped_count(), 1);
    assert_eq!(pool.stats().idle_slots, 1);
    assert_eq!(pool.stats().evictions, 1);

    // Background idle reaper evicts the remaining slot once its TTL passes.
    let reaper = pool.start_idle_reaper(Duration::from_millis(15));
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert_eq!(pool.stats().idle_slots, 0);
    assert_eq!(pool.stats().evictions, 2);
    assert_eq!(factory.dropped_count(), 2);

    pool.close();
    reaper.await.unwrap();
}

#[tokio::test]
async fn crash_and_unhealthy_slots_are_evicted_on_return_and_checkout() {
    let factory = MockFactory::new();
    let pool = WarmBrowserPool::with_defaults(factory.clone());
    let key = PoolKey::new("cdp", "default");

    // 1) Caller marks slot unhealthy during use -> evicted on drop.
    let crashed_id = {
        let mut guard = pool.acquire(&key).await.unwrap();
        let id = guard.id;
        guard.mark_unhealthy();
        id
    };
    assert_eq!(pool.stats().idle_slots, 0);
    assert_eq!(pool.stats().evictions, 1);
    assert_eq!(factory.dropped_count(), 1);

    // 2) Slot crashes while sitting idle -> evicted on next acquire and replaced.
    let idle_health = {
        let guard = pool.acquire(&key).await.unwrap();
        assert!(!guard.is_warm_hit());
        assert_ne!(guard.id, crashed_id);
        Arc::clone(&guard.healthy)
    };
    assert_eq!(pool.stats().idle_slots, 1);
    // Simulate out-of-band browser crash while idle.
    idle_health.store(false, Ordering::Release);

    let replacement_id = {
        let guard = pool.acquire(&key).await.unwrap();
        assert!(!guard.is_warm_hit(), "crashed idle slot must not be reused");
        assert_eq!(pool.stats().evictions, 2);
        let id = guard.id;
        // 3) Explicit immediate eviction.
        guard.evict();
        id
    };
    assert_ne!(replacement_id, crashed_id);
    assert_eq!(pool.stats().idle_slots, 0);
    assert_eq!(pool.stats().evictions, 3);
    assert_eq!(factory.dropped_count(), 3);
}

#[tokio::test]
async fn max_reuses_and_global_lru_idle_cap_evict_deterministically() {
    let factory = MockFactory::new();
    let pool = WarmBrowserPool::new(
        factory.clone(),
        WarmPoolConfig {
            max_concurrency: 4,
            max_total_idle: 2,
            max_idle_per_key: 2,
            max_reuses: Some(2),
            ..WarmPoolConfig::default()
        },
    );

    let k1 = PoolKey::new("cdp", "p1");
    let k2 = PoolKey::new("cdp", "p2");
    let k3 = PoolKey::new("cdp", "p3");

    // Populate k1, k2, then k3 -> global cap=2 evicts oldest idle (k1).
    drop(pool.acquire(&k1).await.unwrap());
    tokio::time::sleep(Duration::from_millis(5)).await;
    drop(pool.acquire(&k2).await.unwrap());
    tokio::time::sleep(Duration::from_millis(5)).await;
    drop(pool.acquire(&k3).await.unwrap());

    assert_eq!(pool.stats().idle_slots, 2);
    assert_eq!(pool.stats().evictions, 1);

    // k2 is still warm (reuse #2 hits max_reuses=2, so it is evicted on drop).
    {
        let g = pool.acquire(&k2).await.unwrap();
        assert!(g.is_warm_hit());
        assert_eq!(g.reuse_count(), 2);
    }
    assert_eq!(pool.stats().evictions, 2);
    assert_eq!(pool.stats().idle_slots, 1);

    // Next checkout of k2 must cold-spawn.
    {
        let g = pool.acquire(&k2).await.unwrap();
        assert!(!g.is_warm_hit());
    }
    assert_eq!(pool.stats().idle_slots, 2);
}

#[tokio::test]
async fn speculative_prewarm_populates_idle_slots_without_starving_callers() {
    let factory = MockFactory::new().with_delay(Duration::from_millis(2));
    let pool = WarmBrowserPool::new(
        factory,
        WarmPoolConfig {
            max_concurrency: 2,
            max_total_idle: 4,
            max_idle_per_key: 2,
            ..WarmPoolConfig::default()
        },
    );
    let key = PoolKey::new("cdp", "research");

    let warmed = pool.spawn_prewarm(key.clone(), 2).await.unwrap();
    assert_eq!(warmed, 2);
    assert_eq!(pool.stats().cold_spawns, 2);
    assert_eq!(pool.stats().idle_slots, 2);
    assert_eq!(pool.stats().active_slots, 0);

    // Both concurrent acquires get immediate warm hits with zero cold spawns.
    let g1 = pool.acquire(&key).await.unwrap();
    let g2 = pool.acquire(&key).await.unwrap();
    assert!(g1.is_warm_hit());
    assert!(g2.is_warm_hit());
    assert_eq!(pool.stats().warm_hits, 2);
    assert_eq!(pool.stats().cold_spawns, 2);

    // While all permits are held, prewarm returns 0 immediately without blocking.
    let other_key = PoolKey::new("cdp", "other");
    assert_eq!(pool.prewarm(&other_key, 2).await, 0);

    drop(g1);
    drop(g2);
    pool.close();
    assert!(matches!(pool.acquire(&key).await, Err(PoolError::Closed)));
}

#[tokio::test]
async fn daemon_status_exposes_warm_pool_telemetry_and_auth_release_evicts_profile() {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-warm-pool-ipc-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let state_file = dir.join("daemon.json");

    let config = DaemonConfig {
        state_file: state_file.clone(),
        site_interval: Duration::ZERO,
        ..DaemonConfig::default()
    };
    let server = DaemonServer::start(config, Arc::new(NoopBackend))
        .await
        .unwrap();

    let pool = WarmBrowserPool::with_defaults(MockFactory::new());
    server.attach_warm_pool(&pool);

    let cdp_work = PoolKey::new("cdp", "work-acct");
    let headed_work = PoolKey::new("headed", "work-acct");
    let cdp_default = PoolKey::new("cdp", "default");

    assert_eq!(pool.prewarm(&cdp_work, 1).await, 1);
    assert_eq!(pool.prewarm(&headed_work, 1).await, 1);
    assert_eq!(pool.prewarm(&cdp_default, 1).await, 1);

    // One warm hit on work-acct.
    {
        let g = pool.acquire(&cdp_work).await.unwrap();
        assert!(g.is_warm_hit());
    }

    let client = DaemonClient::discover(&state_file).await.unwrap().unwrap();
    let status = client.status().await.unwrap();
    assert_eq!(status.warm_pool.warm_hits, 1);
    assert_eq!(status.warm_pool.cold_spawns, 3);
    assert_eq!(status.warm_pool.idle_slots, 3);
    assert_eq!(status.warm_pool.active_slots, 0);
    assert_eq!(status.warm_pool.evictions, 0);

    // Releasing auth profile evicts both cdp and headed warm slots for work-acct,
    // leaving the default profile warm.
    assert!(client.release_auth_profile("work-acct").await.unwrap());
    let status_after = client.status().await.unwrap();
    assert_eq!(status_after.warm_pool.idle_slots, 1);
    assert_eq!(status_after.warm_pool.evictions, 2);

    // Protocol round-trip & backward compatibility check.
    let encoded = serde_json::to_vec(&status_after).unwrap();
    let decoded: Status = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded.warm_pool, status_after.warm_pool);

    let legacy_json = r#"{
        "pid": 1,
        "address": "127.0.0.1:9000",
        "requests": 10,
        "upstream_requests": 5,
        "coalesced_requests": 2,
        "cache_entries": 1,
        "learned_sites": 1
    }"#;
    let legacy: Status = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(legacy.warm_pool, WarmPoolStatus::default());

    client.stop().await.unwrap();
    server.wait().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bench_10k_concurrent_acquisitions() {
    const TOTAL_ACQUIRES: usize = 10_000;
    const WORKERS: usize = 8;
    const PER_WORKER: usize = TOTAL_ACQUIRES / WORKERS;

    let pool = WarmBrowserPool::new(
        MockFactory::new(),
        WarmPoolConfig {
            max_concurrency: WORKERS,
            max_total_idle: WORKERS,
            max_idle_per_key: WORKERS,
            idle_ttl: Duration::from_secs(60),
            max_slot_age: None,
            max_reuses: None,
            max_rss_mib: None,
            ..WarmPoolConfig::default()
        },
    );
    let key = PoolKey::new("cdp", "swarm");
    assert_eq!(pool.prewarm(&key, WORKERS).await, WORKERS);

    let started = Instant::now();
    let mut handles = Vec::with_capacity(WORKERS);
    for _ in 0..WORKERS {
        let pool = pool.clone();
        let key = key.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..PER_WORKER {
                let guard = pool.acquire(&key).await.unwrap();
                std::hint::black_box(guard.id);
                drop(guard);
            }
        }));
    }
    for handle in handles {
        handle.await.unwrap();
    }
    let elapsed = started.elapsed();

    let stats = pool.stats();
    let avg_ns = pool.avg_acquire_ns();
    let ops_per_sec = TOTAL_ACQUIRES as f64 / elapsed.as_secs_f64();

    assert_eq!(stats.warm_hits, TOTAL_ACQUIRES as u64);
    assert_eq!(stats.cold_spawns, WORKERS as u64);
    assert_eq!(stats.active_slots, 0);
    assert_eq!(stats.idle_slots, WORKERS as u64);
    assert_eq!(stats.evictions, 0);

    println!(
        "warm_pool_bench: acquires={} workers={} elapsed={:.2}ms throughput={:.0} ops/s avg_acquire={}ns ({}us) warm_hits={} cold_spawns={}",
        TOTAL_ACQUIRES,
        WORKERS,
        elapsed.as_secs_f64() * 1000.0,
        ops_per_sec,
        avg_ns,
        stats.avg_acquire_us,
        stats.warm_hits,
        stats.cold_spawns,
    );
}

#[test]
fn proc_statm_parser_and_live_rss_sampler_work() {
    assert_eq!(
        parse_proc_statm_rss_bytes("123456 2048 1024 10 0 1000 0\n", 4096),
        Some(2048 * 4096)
    );
    assert_eq!(parse_proc_statm_rss_bytes("only_one_field", 4096), None);
    assert_eq!(parse_proc_statm_rss_bytes("100 not_a_num 0", 4096), None);
    assert_eq!(
        parse_proc_statm_rss_bytes(&format!("0 {} 0", u64::MAX), 4096),
        None
    );

    #[cfg(target_os = "linux")]
    {
        let rss_bytes = sample_process_rss_bytes().expect("Linux /proc/self/statm readable");
        assert!(rss_bytes > 0, "process RSS must be positive");
        let rss_mib = sample_process_rss_mib().expect("Linux /proc/self/statm MiB readable");
        assert!(rss_mib > 0, "process RSS MiB must be positive");
        let expected_mib = rss_bytes / (1024 * 1024);
        assert!(
            rss_mib.abs_diff(expected_mib) <= 64,
            "live RSS MiB ({rss_mib}) diverged unexpectedly from byte sample ({expected_mib} MiB)"
        );
    }
}

struct RssTrackedSlot {
    rss_bytes: Arc<AtomicU64>,
    slot_rss_bytes: u64,
    dropped: Arc<AtomicUsize>,
}

impl WarmSlot for RssTrackedSlot {}

impl Drop for RssTrackedSlot {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
        let prev = self.rss_bytes.load(Ordering::Acquire);
        self.rss_bytes
            .store(prev.saturating_sub(self.slot_rss_bytes), Ordering::Release);
    }
}

#[derive(Clone)]
struct RssTrackedFactory {
    rss_bytes: Arc<AtomicU64>,
    slot_rss_bytes: u64,
    dropped: Arc<AtomicUsize>,
}

impl SlotFactory for RssTrackedFactory {
    type Slot = RssTrackedSlot;
    type Error = &'static str;

    fn spawn<'a>(&'a self, _key: &'a PoolKey) -> SpawnFuture<'a, Self::Slot, Self::Error> {
        let rss_bytes = Arc::clone(&self.rss_bytes);
        let slot_rss_bytes = self.slot_rss_bytes;
        let dropped = Arc::clone(&self.dropped);
        Box::pin(async move {
            Ok(RssTrackedSlot {
                rss_bytes,
                slot_rss_bytes,
                dropped,
            })
        })
    }
}

#[tokio::test]
async fn memory_pressure_evicts_coldest_idle_slots_under_simulated_rss_spikes() {
    const MIB: u64 = 1024 * 1024;
    let simulated_rss = Arc::new(AtomicU64::new(200 * MIB));
    let dropped = Arc::new(AtomicUsize::new(0));

    let factory = RssTrackedFactory {
        rss_bytes: Arc::clone(&simulated_rss),
        slot_rss_bytes: 100 * MIB,
        dropped: Arc::clone(&dropped),
    };
    let sampler_rss = Arc::clone(&simulated_rss);
    let pool = WarmBrowserPool::with_rss_sampler(
        factory,
        WarmPoolConfig {
            max_concurrency: 4,
            max_total_idle: 4,
            max_idle_per_key: 4,
            idle_ttl: Duration::from_secs(60),
            max_slot_age: None,
            max_reuses: None,
            max_rss_mib: Some(256),
            ..WarmPoolConfig::default()
        },
        Arc::new(move || Some(sampler_rss.load(Ordering::Acquire))),
    );

    let k1 = PoolKey::new("cdp", "coldest-1");
    let k2 = PoolKey::new("cdp", "coldest-2");
    let k3 = PoolKey::new("cdp", "warm-3");
    let k4 = PoolKey::new("cdp", "warm-4");

    // Populate 4 idle slots with strictly ordered idle_since timestamps.
    for key in [&k1, &k2, &k3, &k4] {
        drop(pool.acquire(key).await.unwrap());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(pool.stats().idle_slots, 4);
    assert_eq!(pool.stats().memory_evictions, 0);

    // Below ceiling (200 MiB <= 256 MiB): no eviction.
    assert_eq!(pool.reap_for_memory_pressure(), 0);
    assert_eq!(pool.stats().idle_slots, 4);
    assert_eq!(pool.stats().memory_evictions, 0);

    // Spike RSS to 420 MiB: each dropped slot frees 100 MiB -> 420 -> 320 -> 220 <= 256.
    // Exactly 2 coldest slots (k1, k2) must be evicted; warmest (k3, k4) remain warm.
    simulated_rss.store(420 * MIB, Ordering::Release);
    assert_eq!(pool.reap_for_memory_pressure(), 2);
    assert_eq!(dropped.load(Ordering::Relaxed), 2);
    let stats = pool.stats();
    assert_eq!(stats.idle_slots, 2);
    assert_eq!(stats.evictions, 2);
    assert_eq!(stats.memory_evictions, 2);

    // Warmest slots k3 and k4 are still warm hits.
    {
        let g3 = pool.acquire(&k3).await.unwrap();
        let g4 = pool.acquire(&k4).await.unwrap();
        assert!(
            g3.is_warm_hit(),
            "warm-3 should survive partial memory reap"
        );
        assert!(
            g4.is_warm_hit(),
            "warm-4 should survive partial memory reap"
        );
    }

    // Speculative pre-warm pauses while RSS exceeds ceiling.
    simulated_rss.store(300 * MIB, Ordering::Release);
    assert_eq!(pool.prewarm(&k1, 2).await, 0);

    // Background idle reaper automatically enforces memory ceiling on spike.
    let reaper = pool.start_idle_reaper(Duration::from_millis(15));
    tokio::time::sleep(Duration::from_millis(75)).await;
    assert_eq!(pool.stats().idle_slots, 1);
    assert_eq!(pool.stats().memory_evictions, 3);

    // Verify WarmPoolStatus::memory_evictions backward-compatible serde default.
    let legacy_warm = r#"{"warm_hits":5,"cold_spawns":2,"evictions":1,"active_slots":0,"idle_slots":1,"avg_acquire_us":4}"#;
    let decoded: WarmPoolStatus = serde_json::from_str(legacy_warm).unwrap();
    assert_eq!(decoded.memory_evictions, 0);
    assert_eq!(decoded.warm_hits, 5);

    pool.close();
    reaper.await.unwrap();
}

#[test]
fn bench_10k_ipc_frame_encode_decode_round_trips() {
    const ITERS: usize = 10_000;
    const MAX_FRAME: usize = 16 * 1024 * 1024;

    let req = DaemonRequest::Fetch {
        request: FetchRequest::get("https://example.com/articles/rust-daemon-ipc"),
    };
    let resp = DaemonResponse::Status(Status {
        pid: 4242,
        address: "127.0.0.1:49152".into(),
        requests: 12_345,
        upstream_requests: 1_234,
        coalesced_requests: 321,
        cache_entries: 64,
        learned_sites: 18,
        public_only: false,
        limitbreak: Default::default(),
        browsers_closed_idle: 3,
        browser_idle_relaunches: 1,
        fetch_errors: 0,
        session_http: 100,
        session_http_errors: 0,
        session_browser: 50,
        session_browser_errors: 0,
        warm_pool: WarmPoolStatus {
            warm_hits: 9_992,
            cold_spawns: 8,
            evictions: 2,
            memory_evictions: 1,
            active_slots: 2,
            idle_slots: 6,
            avg_acquire_us: 2,
            ..WarmPoolStatus::default()
        },
    });

    let mut req_buf = Vec::with_capacity(512);
    let mut resp_buf = Vec::with_capacity(1024);

    // Warm up buffer capacities once.
    encode_ipc_frame_into(&req, &mut req_buf, MAX_FRAME).unwrap();
    encode_ipc_frame_into(&resp, &mut resp_buf, MAX_FRAME).unwrap();
    let req_cap = req_buf.capacity();
    let resp_cap = resp_buf.capacity();

    let started = Instant::now();
    for _ in 0..ITERS {
        encode_ipc_frame_into(&req, &mut req_buf, MAX_FRAME).unwrap();
        let decoded_req: DaemonRequest = decode_ipc_frame(&req_buf).unwrap();
        std::hint::black_box(&decoded_req);

        encode_ipc_frame_into(&resp, &mut resp_buf, MAX_FRAME).unwrap();
        let decoded_resp: DaemonResponse = decode_ipc_frame(&resp_buf).unwrap();
        std::hint::black_box(&decoded_resp);
    }
    let elapsed = started.elapsed();

    // Reusable buffers must never reallocate across all 10,000 round-trips.
    assert_eq!(req_buf.capacity(), req_cap);
    assert_eq!(resp_buf.capacity(), resp_cap);

    let decoded_req: DaemonRequest = decode_ipc_frame(&req_buf).unwrap();
    let decoded_resp: DaemonResponse = decode_ipc_frame(&resp_buf).unwrap();
    assert_eq!(decoded_req, req);
    assert_eq!(decoded_resp, resp);

    let ops_per_sec = ITERS as f64 / elapsed.as_secs_f64();
    let ns_per_rt = elapsed.as_nanos() as f64 / ITERS as f64;
    println!(
        "ipc_frame_bench: round_trips={} elapsed={:.2}ms throughput={:.0} rt/s avg_round_trip={:.0}ns",
        ITERS,
        elapsed.as_secs_f64() * 1000.0,
        ops_per_sec,
        ns_per_rt,
    );
}

struct ResettableSlot {
    reset_calls: Arc<AtomicUsize>,
    reset_ok: Arc<AtomicBool>,
    dropped: Arc<AtomicUsize>,
}

impl WarmSlot for ResettableSlot {
    fn reset_for_reuse(&mut self) -> bool {
        self.reset_calls.fetch_add(1, Ordering::Relaxed);
        self.reset_ok.load(Ordering::Acquire)
    }
}

impl Drop for ResettableSlot {
    fn drop(&mut self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct ResettableFactory {
    reset_calls: Arc<AtomicUsize>,
    reset_ok: Arc<AtomicBool>,
    dropped: Arc<AtomicUsize>,
}

impl SlotFactory for ResettableFactory {
    type Slot = ResettableSlot;
    type Error = &'static str;

    fn spawn<'a>(&'a self, _key: &'a PoolKey) -> SpawnFuture<'a, Self::Slot, Self::Error> {
        let reset_calls = Arc::clone(&self.reset_calls);
        let reset_ok = Arc::clone(&self.reset_ok);
        let dropped = Arc::clone(&self.dropped);
        Box::pin(async move {
            Ok(ResettableSlot {
                reset_calls,
                reset_ok,
                dropped,
            })
        })
    }
}

#[tokio::test]
async fn reset_for_reuse_runs_on_recycle_and_evicts_when_reset_fails() {
    let reset_calls = Arc::new(AtomicUsize::new(0));
    let reset_ok = Arc::new(AtomicBool::new(true));
    let dropped = Arc::new(AtomicUsize::new(0));
    let pool = WarmBrowserPool::with_defaults(ResettableFactory {
        reset_calls: Arc::clone(&reset_calls),
        reset_ok: Arc::clone(&reset_ok),
        dropped: Arc::clone(&dropped),
    });
    let key = PoolKey::new("cdp", "reset-test");

    // Healthy reset returns the slot to the warm pool.
    {
        let guard = pool.acquire(&key).await.unwrap();
        assert!(!guard.is_warm_hit());
    }
    assert_eq!(reset_calls.load(Ordering::Relaxed), 1);
    assert_eq!(pool.stats().idle_slots, 1);
    assert_eq!(dropped.load(Ordering::Relaxed), 0);

    // Failed reset evicts the slot immediately on drop.
    reset_ok.store(false, Ordering::Release);
    {
        let guard = pool.acquire(&key).await.unwrap();
        assert!(guard.is_warm_hit());
    }
    assert_eq!(reset_calls.load(Ordering::Relaxed), 2);
    assert_eq!(pool.stats().idle_slots, 0);
    assert_eq!(pool.stats().evictions, 1);
    assert_eq!(dropped.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn rss_watchdog_evicts_immediately_on_guard_drop_without_waiting_for_reaper() {
    const MIB: u64 = 1024 * 1024;
    let simulated_rss = Arc::new(AtomicU64::new(150 * MIB));
    let dropped = Arc::new(AtomicUsize::new(0));
    let factory = RssTrackedFactory {
        rss_bytes: Arc::clone(&simulated_rss),
        slot_rss_bytes: 100 * MIB,
        dropped: Arc::clone(&dropped),
    };
    let sampler_rss = Arc::clone(&simulated_rss);
    let pool = WarmBrowserPool::with_rss_sampler(
        factory,
        WarmPoolConfig {
            max_concurrency: 4,
            max_total_idle: 4,
            max_idle_per_key: 4,
            idle_ttl: Duration::from_secs(60),
            max_slot_age: None,
            max_reuses: None,
            max_rss_mib: Some(256),
            ..WarmPoolConfig::default()
        },
        Arc::new(move || Some(sampler_rss.load(Ordering::Acquire))),
    );

    let k1 = PoolKey::new("cdp", "idle-1");
    let k2 = PoolKey::new("cdp", "active-2");
    drop(pool.acquire(&k1).await.unwrap());
    assert_eq!(pool.stats().idle_slots, 1);

    // Hold k2 while RSS spikes to 400 MiB; dropping k2 must immediately evict
    // k2 (400 -> 300) AND reap idle k1 (300 -> 200 <= 256) with zero reaper wait.
    let guard = pool.acquire(&k2).await.unwrap();
    simulated_rss.store(400 * MIB, Ordering::Release);
    drop(guard);

    let stats = pool.stats();
    assert_eq!(stats.idle_slots, 0);
    assert_eq!(stats.memory_evictions, 2);
    assert_eq!(dropped.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn fast_fail_daemon_probe_and_discover_with_status() {
    let dir = std::env::temp_dir().join(format!("rustscrapling-fast-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    // 1) Missing state file returns Ok(None) immediately.
    let missing = dir.join("missing.json");
    assert!(!DaemonClient::probe_fast(&missing).await);
    assert!(DaemonClient::discover_with_status(&missing)
        .await
        .unwrap()
        .is_none());

    // 2) Stale state file pointing at a closed loopback port fails fast.
    let closed_addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    let stale = dir.join("stale.json");
    let stale_json = serde_json::json!({
        "version": 1,
        "address": closed_addr,
        "token": "a".repeat(64),
        "pid": 999_999
    });
    std::fs::write(&stale, serde_json::to_vec(&stale_json).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stale, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(!DaemonClient::probe_fast(&stale).await);
    assert!(DaemonClient::discover_with_status(&stale)
        .await
        .unwrap()
        .is_none());

    // 3) Live daemon returns (client, status) in a single IPC round-trip and reuses the socket.
    let live_state = dir.join("live.json");
    let server = DaemonServer::start(
        DaemonConfig {
            state_file: live_state.clone(),
            site_interval: Duration::ZERO,
            ..DaemonConfig::default()
        },
        Arc::new(NoopBackend),
    )
    .await
    .unwrap();

    assert!(DaemonClient::probe_fast(&live_state).await);
    let (client, status) = DaemonClient::discover_with_status(&live_state)
        .await
        .unwrap()
        .expect("live daemon discovered");
    assert_eq!(status.address, server.address());
    let fetched = client
        .fetch(FetchRequest::get("https://example.com/warm-reuse"))
        .await
        .unwrap();
    assert_eq!(fetched.status, 200);

    client.stop().await.unwrap();
    server.wait().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn multi_backend_rss_weighted_admission_allows_more_lightpanda_slots() {
    use rustscrapling_daemon::{
        BackendRssWeights, DEFAULT_CHROME_RSS_WEIGHT_MIB, DEFAULT_LIGHTPANDA_RSS_WEIGHT_MIB,
    };

    // 500 MiB budget: fits 2 Chrome slots (2 * 250 = 500) OR 12 Lightpanda slots (12 * 40 = 480)
    // OR 1 Chrome (250) + 6 Lightpanda (240) = 490 MiB!
    let pool = WarmBrowserPool::new(
        MockFactory::new(),
        WarmPoolConfig {
            max_total_idle: 16,
            max_idle_per_key: 16,
            ..WarmPoolConfig::default()
        }
        .with_rss_budget_mib(500),
    );

    assert_eq!(
        pool.backend_weight_mib("chrome"),
        DEFAULT_CHROME_RSS_WEIGHT_MIB
    );
    assert_eq!(
        pool.backend_weight_mib("lightpanda"),
        DEFAULT_LIGHTPANDA_RSS_WEIGHT_MIB
    );
    assert_eq!(pool.max_slots_for_backend("chrome"), 2);
    assert_eq!(pool.max_slots_for_backend("lightpanda"), 12);
    assert_eq!(pool.available_budget_mib(), Some(500));

    let chrome_key = PoolKey::new("chrome", "default");
    let lp_key = PoolKey::new("lightpanda", "default");

    // Checkout 1 Chrome (250 MiB) -> 250 MiB remaining.
    let c1 = pool.acquire(&chrome_key).await.unwrap();
    assert_eq!(c1.rss_weight_mib(), 250);
    assert_eq!(pool.available_budget_mib(), Some(250));
    assert_eq!(pool.stats().active_estimated_rss_mib, 250);
    assert!(pool.can_admit("chrome"));
    assert!(pool.can_admit("lightpanda"));

    // Checkout 6 Lightpanda slots (6 * 40 = 240 MiB) -> 10 MiB remaining.
    let mut lp_guards = Vec::new();
    for _ in 0..6 {
        let g = pool.try_acquire(&lp_key).await.unwrap().expect("admitted");
        assert_eq!(g.rss_weight_mib(), 40);
        lp_guards.push(g);
    }
    assert_eq!(pool.available_budget_mib(), Some(10));
    assert_eq!(pool.stats().active_slots, 7);
    assert_eq!(pool.stats().active_estimated_rss_mib, 490);
    assert!(!pool.can_admit("chrome"));
    assert!(!pool.can_admit("lightpanda"));

    // 7th Lightpanda and 2nd Chrome are both rejected by try_acquire (budget exhausted).
    assert!(pool.try_acquire(&lp_key).await.unwrap().is_none());
    assert!(pool.try_acquire(&chrome_key).await.unwrap().is_none());

    // Dropping Chrome frees 250 MiB -> 260 MiB available -> 6 more Lightpanda slots fit!
    drop(c1);
    assert_eq!(pool.available_budget_mib(), Some(260));
    assert_eq!(pool.stats().active_estimated_rss_mib, 240);
    assert_eq!(pool.stats().idle_estimated_rss_mib, 250);
    assert_eq!(pool.estimated_rss_mib(), 490);

    for _ in 0..6 {
        let g = pool.try_acquire(&lp_key).await.unwrap().expect("admitted");
        lp_guards.push(g);
    }
    assert_eq!(lp_guards.len(), 12);
    assert_eq!(pool.available_budget_mib(), Some(20));
    assert_eq!(pool.stats().active_slots, 12);
    assert_eq!(pool.stats().active_estimated_rss_mib, 480);

    // Custom weights sanity check
    let custom = BackendRssWeights {
        chrome_mib: 300,
        lightpanda_mib: 50,
        obscura_mib: 200,
        default_mib: 250,
    };
    assert_eq!(custom.max_slots_for_budget("lightpanda", 600), 12);
    assert_eq!(custom.max_slots_for_budget("chrome", 600), 2);

    drop(lp_guards);
    assert_eq!(pool.available_budget_mib(), Some(500));
    assert_eq!(pool.stats().active_estimated_rss_mib, 0);
    assert_eq!(pool.stats().idle_estimated_rss_mib, 250 + 12 * 40);
}

#[tokio::test]
async fn memory_pressure_reaps_heavier_chrome_slots_before_lightpanda_slots() {
    const MIB: u64 = 1024 * 1024;
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_sampler = Arc::clone(&calls);
    let pool = WarmBrowserPool::with_rss_sampler(
        MockFactory::new(),
        WarmPoolConfig {
            max_concurrency: 8,
            max_total_idle: 8,
            max_idle_per_key: 8,
            idle_ttl: Duration::from_secs(60),
            max_slot_age: None,
            max_reuses: None,
            max_rss_mib: Some(250),
            ..WarmPoolConfig::default()
        },
        Arc::new(move || {
            let n = calls_sampler.fetch_add(1, Ordering::AcqRel);
            // First 2 checks (during drops) <= 250; next check spikes to 400; after 1 eviction drops to 150.
            if n == 2 {
                Some(400 * MIB)
            } else {
                Some(150 * MIB)
            }
        }),
    );

    let lp_key = PoolKey::new("lightpanda", "old-lp");
    let chrome_key = PoolKey::new("chrome", "newer-chrome");

    // Put an older Lightpanda slot in idle first, then a newer Chrome slot.
    drop(pool.acquire(&lp_key).await.unwrap());
    tokio::time::sleep(Duration::from_millis(5)).await;
    drop(pool.acquire(&chrome_key).await.unwrap());
    assert_eq!(pool.stats().idle_slots, 2);
    assert_eq!(pool.stats().idle_estimated_rss_mib, 290);

    // Trigger memory pressure: heavier Chrome (250 MiB) must be evicted BEFORE older Lightpanda (40 MiB).
    assert_eq!(pool.reap_for_memory_pressure(), 1);
    assert_eq!(pool.stats().idle_slots, 1);
    assert_eq!(pool.stats().idle_estimated_rss_mib, 40);

    // Lightpanda slot survived as a warm hit; Chrome slot was evicted (cold spawn).
    let lp_hit = pool.acquire(&lp_key).await.unwrap();
    assert!(lp_hit.is_warm_hit(), "Lightpanda slot should survive");
    let chrome_miss = pool.acquire(&chrome_key).await.unwrap();
    assert!(
        !chrome_miss.is_warm_hit(),
        "Heavier Chrome slot should be evicted first"
    );
}

#[test]
fn warm_pool_status_legacy_json_defaults_estimated_rss_to_zero() {
    let legacy = r#"{"warm_hits":10,"cold_spawns":3,"evictions":1,"memory_evictions":0,"active_slots":1,"idle_slots":2,"avg_acquire_us":5}"#;
    let decoded: WarmPoolStatus = serde_json::from_str(legacy).unwrap();
    assert_eq!(decoded.warm_hits, 10);
    assert_eq!(decoded.active_estimated_rss_mib, 0);
    assert_eq!(decoded.idle_estimated_rss_mib, 0);
}
