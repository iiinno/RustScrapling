//! Integration tests and `--release` Before-vs-After micro-benchmarks for
//! Track L6-04 (zero-alloc `Retry-After`, sharded per-host AIMD `HostPacer`,
//! and HTTP/2 + conditional header conformance).
//!
//! Run the release micro-benchmarks with:
//! `scripts/cargo-safe test -p rustscrapling-http --release --lib polite_bench::bench_before_vs_after -- --ignored --nocapture`

use crate::conformance::{
    parse_cache_control, validate_h2_headers_zero_alloc, ConditionalValidatorStore,
};
use crate::pacer::{HostPacer, HostPacerConfig, TryAcquireOutcome};
use crate::retry_after::{parse_retry_after_bytes, RetryBackoffPolicy};
use crate::{HttpClient, HttpOptions, HttpRequest};
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Spawn a minimal local HTTP/1.1 test server that invokes `handler(request_text, seq)`
/// and writes the returned raw HTTP response bytes.
async fn spawn_local_server<F>(handler: F) -> String
where
    F: Fn(&str, usize) -> String + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let seq = Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            let seq = Arc::clone(&seq);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                if let Ok(n) = socket.read(&mut buf).await {
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let idx = seq.fetch_add(1, Ordering::SeqCst);
                    let resp = handler(&req, idx);
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                }
            });
        }
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn client_honors_retry_after_on_429_and_updates_pacer() {
    let base_url = spawn_local_server(|_req, idx| {
        if idx == 0 {
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait"
                .to_owned()
        } else {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_owned()
        }
    })
    .await;

    let pacer = HostPacer::new(HostPacerConfig {
        initial_concurrency: 4,
        throttle_min_interval: Duration::from_millis(5),
        backoff: RetryBackoffPolicy {
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(50),
            max_retry_after: Duration::from_secs(2),
            jitter_ratio: 0.0,
        },
        ..HostPacerConfig::default()
    });

    let opts = HttpOptions {
        impersonate: None,
        stealthy_headers: false,
        retries: 2,
        retry_on_status: true,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    };
    let client = HttpClient::new(opts)
        .unwrap()
        .with_host_pacer(Arc::clone(&pacer))
        .with_backoff_policy(RetryBackoffPolicy {
            base_delay: Duration::from_millis(5),
            max_delay: Duration::from_millis(50),
            max_retry_after: Duration::from_secs(2),
            jitter_ratio: 0.0,
        });

    let resp = client.get(format!("{base_url}/item")).await.unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.attempts, 2);
    assert_eq!(resp.body, b"ok");

    let snap = pacer.snapshot("127.0.0.1").unwrap();
    assert_eq!(snap.total_throttles, 1);
    assert_eq!(snap.total_successes, 1);
    assert_eq!(snap.in_flight, 0);
}

#[tokio::test]
async fn client_conditional_validator_store_cuts_body_on_304() {
    let base_url = spawn_local_server(|req, _idx| {
        if req.contains("if-none-match: \"v1\"") || req.contains("If-None-Match: \"v1\"") {
            "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".to_owned()
        } else {
            "HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nLast-Modified: Tue, 15 Dec 2026 00:00:00 GMT\r\nCache-Control: public, max-age=60\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world"
                .to_owned()
        }
    })
    .await;

    let store = Arc::new(ConditionalValidatorStore::new(32));
    let opts = HttpOptions {
        impersonate: None,
        stealthy_headers: false,
        retries: 0,
        timeout: Duration::from_secs(5),
        ..HttpOptions::default()
    };
    let client = HttpClient::new(opts)
        .unwrap()
        .with_conditional_validator_store(Arc::clone(&store));

    let url = format!("{base_url}/doc");
    let first = client.get(&url).await.unwrap();
    assert_eq!(first.status, 200);
    assert_eq!(first.body, b"hello world");
    assert_eq!(first.cache_control().max_age, Some(60));
    assert_eq!(
        first.conditional_validators().etag.as_deref(),
        Some("\"v1\"")
    );

    let second = client.request(HttpRequest::get(&url)).await.unwrap();
    assert!(second.is_not_modified());
    assert!(second.body.is_empty());
}

// ---------------------------------------------------------------------------
// Naive "Before" baselines used strictly for --release Before vs After benches
// ---------------------------------------------------------------------------

fn baseline_parse_retry_after_alloc(raw: &str, now_unix: u64) -> Option<Duration> {
    let trimmed = raw.trim().to_string();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let parts: Vec<String> = trimmed
        .split_whitespace()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    if parts.len() == 6 && parts[5] == "gmt" {
        let day: u8 = parts[1].parse().ok()?;
        let month: u8 = match parts[2].as_str() {
            "jan" => 1,
            "feb" => 2,
            "mar" => 3,
            "apr" => 4,
            "may" => 5,
            "jun" => 6,
            "jul" => 7,
            "aug" => 8,
            "sep" => 9,
            "oct" => 10,
            "nov" => 11,
            "dec" => 12,
            _ => return None,
        };
        let year: i32 = parts[3].parse().ok()?;
        let hms: Vec<u8> = parts[4].split(':').filter_map(|p| p.parse().ok()).collect();
        if hms.len() != 3 {
            return None;
        }
        let approx_days = ((year as i64 - 1970) * 365) + ((month as i64 - 1) * 30) + day as i64;
        let ts =
            (approx_days * 86_400) + (hms[0] as i64 * 3_600) + (hms[1] as i64 * 60) + hms[2] as i64;
        return Some(Duration::from_secs(
            (ts.max(0) as u64).saturating_sub(now_unix),
        ));
    }
    None
}

struct BaselineGlobalMutexPacer {
    hosts: Mutex<HashMap<String, (u32, u32)>>,
}

impl BaselineGlobalMutexPacer {
    fn new() -> Self {
        Self {
            hosts: Mutex::new(HashMap::new()),
        }
    }

    fn acquire_and_release(&self, host: &str) -> bool {
        let key = host.trim().trim_end_matches('.').to_ascii_lowercase();
        {
            let mut guard = self.hosts.lock().unwrap();
            let entry = guard.entry(key.clone()).or_insert((0, 16));
            if entry.0 >= entry.1 {
                return false;
            }
            entry.0 += 1;
        }
        {
            let mut guard = self.hosts.lock().unwrap();
            if let Some(entry) = guard.get_mut(&key) {
                entry.0 = entry.0.saturating_sub(1);
            }
        }
        true
    }
}

#[allow(clippy::manual_ignore_case_cmp)]
fn baseline_validate_h2_and_cache_control_alloc(
    headers: &[(&str, &str)],
    cc_header: &str,
) -> (bool, Option<u64>) {
    let mut h2_ok = true;
    for (k, v) in headers {
        let kl = k.to_ascii_lowercase();
        if kl.starts_with(':')
            || matches!(
                kl.as_str(),
                "connection" | "keep-alive" | "proxy-connection" | "transfer-encoding" | "upgrade"
            )
            || (kl == "te" && v.trim().to_ascii_lowercase() != "trailers")
        {
            h2_ok = false;
            break;
        }
    }
    let mut max_age = None;
    for token in cc_header.split(',') {
        let lower = token.trim().to_ascii_lowercase();
        if let Some(val) = lower.strip_prefix("max-age=") {
            max_age = val.trim_matches('"').parse::<u64>().ok();
        }
    }
    (h2_ok, max_age)
}

#[test]
#[ignore]
fn bench_before_vs_after() {
    let now_unix = 1_797_300_000u64;

    // 1. Retry-After parsing benchmark (delta-seconds + IMF-fixdate)
    let retry_samples = [
        "120",
        "0",
        "Sun, 06 Nov 1994 08:49:37 GMT",
        "Tue, 15 Dec 2026 03:00:00 GMT",
    ];
    let iters_retry = 500_000usize;

    let t0 = Instant::now();
    let mut acc_before = 0u64;
    for i in 0..iters_retry {
        let s = black_box(retry_samples[i & 3]);
        if let Some(d) = baseline_parse_retry_after_alloc(s, now_unix) {
            acc_before = acc_before.wrapping_add(d.as_secs());
        }
    }
    let before_retry = t0.elapsed();
    black_box(acc_before);

    let t1 = Instant::now();
    let mut acc_after = 0u64;
    for i in 0..iters_retry {
        let s = black_box(retry_samples[i & 3]);
        if let Some(d) = parse_retry_after_bytes(s.as_bytes(), now_unix) {
            acc_after = acc_after.wrapping_add(d.as_secs());
        }
    }
    let after_retry = t1.elapsed();
    black_box(acc_after);

    // 2. Per-host AIMD pacer multi-threaded contention benchmark (8 threads x 50k ops)
    let hosts: Vec<String> = (0..16).map(|i| format!("Host-{i}.Example.COM.")).collect();
    let threads = 8usize;
    let ops_per_thread = 50_000usize;

    let before_pacer = Arc::new(BaselineGlobalMutexPacer::new());
    let t2 = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..threads {
            let pacer = Arc::clone(&before_pacer);
            let hosts = &hosts;
            s.spawn(move || {
                let mut ok = 0usize;
                for i in 0..ops_per_thread {
                    let h = &hosts[(tid + i) & 15];
                    if pacer.acquire_and_release(h) {
                        ok += 1;
                    }
                }
                black_box(ok);
            });
        }
    });
    let before_pacer_dur = t2.elapsed();

    let after_pacer = HostPacer::new(HostPacerConfig {
        initial_concurrency: 16,
        max_concurrency: 16,
        ..HostPacerConfig::default()
    });
    let t3 = Instant::now();
    std::thread::scope(|s| {
        for tid in 0..threads {
            let pacer = Arc::clone(&after_pacer);
            let hosts = &hosts;
            s.spawn(move || {
                let mut ok = 0usize;
                for i in 0..ops_per_thread {
                    let h = &hosts[(tid + i) & 15];
                    if let TryAcquireOutcome::Acquired(permit) = pacer.try_acquire(h) {
                        ok += 1;
                        drop(permit);
                    }
                }
                black_box(ok);
            });
        }
    });
    let after_pacer_dur = t3.elapsed();

    // 3. HTTP/2 header validation + Cache-Control parsing benchmark
    let sample_headers = [
        ("User-Agent", "Mozilla/5.0"),
        ("Accept", "text/html,application/xhtml+xml"),
        ("Accept-Encoding", "gzip, deflate, br, zstd"),
        ("Accept-Language", "en-US,en;q=0.9"),
        ("TE", "trailers"),
        ("If-None-Match", "W/\"etag-42\""),
    ];
    let sample_cc = "public, max-age=3600, s-maxage=\"7200\", stale-while-revalidate=60";
    let iters_hdr = 500_000usize;

    let t4 = Instant::now();
    let mut hdr_acc_before = 0u64;
    for _ in 0..iters_hdr {
        let (ok, ma) = baseline_validate_h2_and_cache_control_alloc(
            black_box(&sample_headers),
            black_box(sample_cc),
        );
        hdr_acc_before = hdr_acc_before.wrapping_add(u64::from(ok) + ma.unwrap_or(0));
    }
    let before_hdr_dur = t4.elapsed();
    black_box(hdr_acc_before);

    let t5 = Instant::now();
    let mut hdr_acc_after = 0u64;
    for _ in 0..iters_hdr {
        let ok = validate_h2_headers_zero_alloc(black_box(&sample_headers).iter().copied()).is_ok();
        let cc = parse_cache_control(black_box(sample_cc));
        hdr_acc_after = hdr_acc_after.wrapping_add(u64::from(ok) + cc.max_age.unwrap_or(0));
    }
    let after_hdr_dur = t5.elapsed();
    black_box(hdr_acc_after);

    let total_pacer_ops = (threads * ops_per_thread) as f64;
    println!("=== L6-04 --release Micro-Benchmarks (Before vs After) ===");
    println!(
        "1. Retry-After parse ({iters_retry} ops): Before = {:?} ({:.1} ns/op) | After = {:?} ({:.1} ns/op) | Speedup = {:.2}x",
        before_retry,
        before_retry.as_nanos() as f64 / iters_retry as f64,
        after_retry,
        after_retry.as_nanos() as f64 / iters_retry as f64,
        before_retry.as_secs_f64() / after_retry.as_secs_f64(),
    );
    println!(
        "2. Per-Host AIMD Pacer ({} ops, {threads} threads, 16 hosts): Before = {:?} ({:.2} M ops/s) | After = {:?} ({:.2} M ops/s) | Speedup = {:.2}x",
        threads * ops_per_thread,
        before_pacer_dur,
        total_pacer_ops / before_pacer_dur.as_secs_f64() / 1e6,
        after_pacer_dur,
        total_pacer_ops / after_pacer_dur.as_secs_f64() / 1e6,
        before_pacer_dur.as_secs_f64() / after_pacer_dur.as_secs_f64(),
    );
    println!(
        "3. H2 Header + Cache-Control ({iters_hdr} ops): Before = {:?} ({:.1} ns/op) | After = {:?} ({:.1} ns/op) | Speedup = {:.2}x",
        before_hdr_dur,
        before_hdr_dur.as_nanos() as f64 / iters_hdr as f64,
        after_hdr_dur,
        after_hdr_dur.as_nanos() as f64 / iters_hdr as f64,
        before_hdr_dur.as_secs_f64() / after_hdr_dur.as_secs_f64(),
    );
}
