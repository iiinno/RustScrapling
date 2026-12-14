use rustscrapling_daemon::{
    DaemonClient, DaemonConfig, DaemonServer, FetchBackend, FetchFuture, FetchRequest, FetchResult,
    FetchTier, PoolError, PoolKey, SlotFactory, SpawnFuture, Status, WarmBrowserPool,
    WarmPoolConfig, WarmPoolStatus, WarmSlot,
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
    server.set_warm_pool_stats(pool.stats_provider());
    server.set_warm_pool_evictor(pool.profile_evictor());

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
