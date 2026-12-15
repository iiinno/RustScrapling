//! Multi-backend WarmBrowserPool & RSS-weighted admission control micro-benchmark (Loop 7 L7-04).
//!
//! Run with:
//! `CARGO_SAFE_JOBS=2 ./scripts/cargo-safe run --release -p rustscrapling-daemon --example bench_l7_pool`

use rustscrapling_daemon::{
    PoolKey, SlotFactory, SpawnFuture, WarmBrowserPool, WarmPoolConfig, WarmSlot,
};
use std::hint::black_box;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct BenchSlot {
    id: u64,
}

impl WarmSlot for BenchSlot {}

#[derive(Clone)]
struct BenchFactory {
    next_id: Arc<AtomicU64>,
}

impl BenchFactory {
    fn new() -> Self {
        Self {
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }
}

impl SlotFactory for BenchFactory {
    type Slot = BenchSlot;
    type Error = &'static str;

    fn spawn<'a>(&'a self, _key: &'a PoolKey) -> SpawnFuture<'a, Self::Slot, Self::Error> {
        let next_id = Arc::clone(&self.next_id);
        Box::pin(async move {
            let id = next_id.fetch_add(1, Ordering::Relaxed);
            Ok(BenchSlot { id })
        })
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    const RSS_BUDGET_MIB: u64 = 1_000;
    const ITERS_PER_BACKEND: usize = 20_000;

    println!("=== Loop 7 L7-04 Multi-Backend RSS-Weighted WarmPool Benchmark ===");

    let pool = WarmBrowserPool::new(
        BenchFactory::new(),
        WarmPoolConfig {
            max_total_idle: 32,
            max_idle_per_key: 25,
            idle_ttl: Duration::from_secs(300),
            max_slot_age: None,
            max_reuses: None,
            ..WarmPoolConfig::default()
        }
        .with_rss_budget_mib(RSS_BUDGET_MIB),
    );

    let chrome_key = PoolKey::new("chrome", "bench");
    let lightpanda_key = PoolKey::new("lightpanda", "bench");

    let max_chrome = pool.max_slots_for_backend("chrome");
    let max_lightpanda = pool.max_slots_for_backend("lightpanda");
    println!(
        "RSS budget: {} MiB | Chrome ({} MiB/slot) max={} slots | Lightpanda ({} MiB/slot) max={} slots ({:.2}x density)",
        RSS_BUDGET_MIB,
        pool.backend_weight_mib("chrome"),
        max_chrome,
        pool.backend_weight_mib("lightpanda"),
        max_lightpanda,
        max_lightpanda as f64 / max_chrome.max(1) as f64,
    );

    // Pre-warm both backend pools.
    let warmed_chrome = pool.prewarm(&chrome_key, max_chrome).await;
    let warmed_lp = pool.prewarm(&lightpanda_key, 16).await;
    println!(
        "Pre-warmed: chrome={} slots, lightpanda={} slots | idle_est_rss={} MiB",
        warmed_chrome,
        warmed_lp,
        pool.stats().idle_estimated_rss_mib
    );

    // [1] Single-threaded warm slot acquisition under RSS-weighted admission (Chrome vs Lightpanda).
    let t_chrome = Instant::now();
    for _ in 0..ITERS_PER_BACKEND {
        let g = pool.acquire(&chrome_key).await.expect("chrome acquire");
        black_box(g.id);
    }
    let chrome_elapsed = t_chrome.elapsed();

    let t_lp = Instant::now();
    for _ in 0..ITERS_PER_BACKEND {
        let g = pool
            .acquire(&lightpanda_key)
            .await
            .expect("lightpanda acquire");
        black_box(g.id);
    }
    let lp_elapsed = t_lp.elapsed();

    println!(
        "[1a] Chrome warm acquire ({ITERS_PER_BACKEND} ops): {:.2} ms ({:.0} ops/s, {:.0} ns/op)",
        chrome_elapsed.as_secs_f64() * 1_000.0,
        ITERS_PER_BACKEND as f64 / chrome_elapsed.as_secs_f64(),
        chrome_elapsed.as_nanos() as f64 / ITERS_PER_BACKEND as f64,
    );
    println!(
        "[1b] Lightpanda warm acquire ({ITERS_PER_BACKEND} ops): {:.2} ms ({:.0} ops/s, {:.0} ns/op)",
        lp_elapsed.as_secs_f64() * 1_000.0,
        ITERS_PER_BACKEND as f64 / lp_elapsed.as_secs_f64(),
        lp_elapsed.as_nanos() as f64 / ITERS_PER_BACKEND as f64,
    );

    // [2] Concurrent multi-backend mixed swarm (2 Chrome + 12 Lightpanda = 980 MiB <= 1,000 MiB).
    const CHROME_WORKERS: usize = 2;
    const LP_WORKERS: usize = 12;
    const OPS_PER_WORKER: usize = 2_000;
    let peak_rss = Arc::new(AtomicU64::new(0));
    let t_mixed = Instant::now();
    let mut handles = Vec::with_capacity(CHROME_WORKERS + LP_WORKERS);

    for _ in 0..CHROME_WORKERS {
        let pool = pool.clone();
        let key = chrome_key.clone();
        let peak_rss = Arc::clone(&peak_rss);
        handles.push(tokio::spawn(async move {
            for _ in 0..OPS_PER_WORKER {
                let g = pool.acquire(&key).await.expect("chrome swarm");
                let active_rss = pool.stats().active_estimated_rss_mib;
                peak_rss.fetch_max(active_rss, Ordering::Relaxed);
                black_box(g.id);
            }
        }));
    }
    for _ in 0..LP_WORKERS {
        let pool = pool.clone();
        let key = lightpanda_key.clone();
        let peak_rss = Arc::clone(&peak_rss);
        handles.push(tokio::spawn(async move {
            for _ in 0..OPS_PER_WORKER {
                let g = pool.acquire(&key).await.expect("lp swarm");
                let active_rss = pool.stats().active_estimated_rss_mib;
                peak_rss.fetch_max(active_rss, Ordering::Relaxed);
                black_box(g.id);
            }
        }));
    }
    for h in handles {
        h.await.expect("worker join");
    }
    let mixed_elapsed = t_mixed.elapsed();
    let total_mixed_ops = (CHROME_WORKERS + LP_WORKERS) * OPS_PER_WORKER;
    let observed_peak_rss = peak_rss.load(Ordering::Relaxed);
    assert!(
        observed_peak_rss <= RSS_BUDGET_MIB,
        "peak active RSS {observed_peak_rss} MiB exceeded budget {RSS_BUDGET_MIB} MiB"
    );

    println!(
        "[2] Mixed swarm ({CHROME_WORKERS} Chrome + {LP_WORKERS} Lightpanda, {total_mixed_ops} ops): {:.2} ms ({:.0} ops/s, peak_active_rss={} / {} MiB)",
        mixed_elapsed.as_secs_f64() * 1_000.0,
        total_mixed_ops as f64 / mixed_elapsed.as_secs_f64(),
        observed_peak_rss,
        RSS_BUDGET_MIB,
    );

    // [3] Fast-path admission checks (`can_admit` + `available_budget_mib`).
    const CHECK_ITERS: usize = 100_000;
    let t_admit = Instant::now();
    for _ in 0..CHECK_ITERS {
        black_box(pool.can_admit("lightpanda"));
        black_box(pool.can_admit("chrome"));
        black_box(pool.available_budget_mib());
    }
    let admit_elapsed = t_admit.elapsed();
    println!(
        "[3] Admission checks ({CHECK_ITERS} x 3 calls): {:.2} ms ({:.1} ns/check-trio)",
        admit_elapsed.as_secs_f64() * 1_000.0,
        admit_elapsed.as_nanos() as f64 / CHECK_ITERS as f64,
    );

    let stats = pool.stats();
    println!(
        "Final stats: warm_hits={} cold_spawns={} evictions={} active_slots={} idle_slots={} avg_acquire_ns={}",
        stats.warm_hits,
        stats.cold_spawns,
        stats.evictions,
        stats.active_slots,
        stats.idle_slots,
        pool.avg_acquire_ns(),
    );
}
