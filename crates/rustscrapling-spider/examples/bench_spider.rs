//! Deterministic throughput & memory benchmark for `rustscrapling-spider`.
//!
//! Run with:
//! `./scripts/cargo-safe run --release -p rustscrapling-spider --example bench_spider`

use rustscrapling_spider::{
    crawl, CrawlSpec, CrawlStrategy, FetchFuture, FetchPage, Fetcher, FingerprintOptions,
    LinkExtractor, LinkExtractorConfig, QueuedEntry, Scheduler, SchedulerConfig, SessionSet,
    SpiderRequest,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

struct CountingAlloc;

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() {
            if new_size >= layout.size() {
                LIVE_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        }
        next
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn build_300kb_html() -> String {
    let mut html = String::with_capacity(320 * 1024);
    html.push_str("<!DOCTYPE html><html><head><title>Bench</title></head><body><main>\n");
    for i in 0..2400usize {
        match i % 10 {
            0 => html.push_str(&format!(
                "<article><a href=\"/articles/2026/post-{i}?b=2&amp;a=1#section-{i}\">Post {i}</a><p>Summary text padding for realistic 300KB page size and DOM density.</p></article>\n"
            )),
            1 => html.push_str(&format!(
                "<div><a href=\"https://example.com/category/{}/item-{i}\">Item {i}</a><span>Details padding text for realistic page size.</span></div>\n",
                i % 25
            )),
            2 => html.push_str(&format!(
                "<div><a href=\"javascript:void({i})\">JS Action {i}</a><a href=\"mailto:user{i}@example.com\">Email</a></div>\n"
            )),
            3 => html.push_str(&format!(
                "<div><a href=\"#anchor-{i}\">Jump {i}</a><a href=\"data:text/plain;base64,SGVsbG8=\">Data</a></div>\n"
            )),
            4 => html.push_str(&format!(
                "<div><a href=\"/assets/image-{i}.png\">Img {i}</a><a href=\"/docs/manual-{i}.pdf\">PDF</a></div>\n"
            )),
            5 => html.push_str(&format!(
                "<div><a href=\"https://sub.example.com/feed/{i}?utm=1&amp;ref=home\">Sub {i}</a><p>More realistic body prose padding here.</p></div>\n"
            )),
            6 => html.push_str(&format!(
                "<div><a href=\"https://external-{}.other.org/page-{i}\">External {i}</a><p>External link description padding text.</p></div>\n",
                i % 7
            )),
            7 => html.push_str(&format!(
                "<div><a href=\"/articles/2026/post-{}?a=1&amp;b=2\">Duplicate Post</a><p>Duplicate link entry to test dedup.</p></div>\n",
                (i / 10) * 10
            )),
            8 => html.push_str(&format!(
                "<div><a href=\"  ../relative/path-{i}/index.html  \">Relative {i}</a><p>Whitespace-padded relative URL entry.</p></div>\n"
            )),
            _ => html.push_str(&format!(
                "<div><a href=\"https://example.com/search?z={i}&amp;m=10&amp;a=alpha\">Search {i}</a><p>Multi-query URL for canonicalization test.</p></div>\n"
            )),
        }
    }
    html.push_str("</main></body></html>");
    html
}

struct MockCacheFetcher;

impl Fetcher for MockCacheFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchPage {
                status: 200,
                url: url.to_owned(),
                content_type: "text/html; charset=utf-8".to_owned(),
                body: format!(
                    "<html><body><h1>Page</h1><p>{url}</p><p>{}</p></body></html>",
                    "cached payload body content ".repeat(40)
                ),
                headers: BTreeMap::new(),
            })
        })
    }
}

struct FastMockFetcher;

impl Fetcher for FastMockFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchPage {
                status: 200,
                url: url.to_owned(),
                content_type: "text/html".to_owned(),
                body: String::new(),
                headers: BTreeMap::new(),
            })
        })
    }
}

fn bench_links() {
    let html = build_300kb_html();
    let extractor = LinkExtractor::new(LinkExtractorConfig {
        allow_domains: vec!["example.com".to_owned()],
        ..LinkExtractorConfig::default()
    })
    .expect("valid extractor");
    let base = "https://example.com/blog/index.html";

    // Warmup
    let warmup = extractor.extract(base, &html).expect("extract");
    let link_count = warmup.len();

    let iters = 20usize;
    let allocs_before = ALLOC_COUNT.load(Ordering::Relaxed);
    let start = Instant::now();
    for _ in 0..iters {
        let out = extractor
            .extract(black_box(base), black_box(&html))
            .expect("extract");
        black_box(out);
    }
    let elapsed = start.elapsed();
    let allocs_per_iter = (ALLOC_COUNT.load(Ordering::Relaxed) - allocs_before) / iters;
    let per_iter_ms = elapsed.as_secs_f64() * 1000.0 / iters as f64;
    println!(
        "[A] LinkExtractor (HTML={} KiB, out_links={}): {:.3} ms/iter ({:.1} pages/s, allocs/iter={})",
        html.len() / 1024,
        link_count,
        per_iter_ms,
        1000.0 / per_iter_ms,
        allocs_per_iter
    );
}

fn bench_scheduler() {
    let total_urls = 50_000usize;
    let mut requests = Vec::with_capacity(total_urls);
    for i in 0..total_urls {
        // 80% unique across 100 domains, 20% duplicates
        let idx = if i % 5 == 0 { i / 5 } else { i };
        let domain = idx % 100;
        let url = format!("https://site-{domain}.example.com/items/{idx}?page=1&sort=asc");
        let mut req = SpiderRequest::new(url);
        req.priority = (idx % 5) as i32;
        requests.push(QueuedEntry {
            request: req,
            depth: idx % 3,
        });
    }

    let mut scheduler = Scheduler::new(SchedulerConfig {
        fingerprint: FingerprintOptions::default(),
        crawl_strategy: CrawlStrategy::Bfs,
    });

    let live_before = LIVE_BYTES.load(Ordering::Relaxed);
    let allocs_before = ALLOC_COUNT.load(Ordering::Relaxed);
    let start_enq = Instant::now();
    let mut accepted = 0usize;
    for entry in requests {
        if scheduler.enqueue(entry) {
            accepted += 1;
        }
    }
    let enq_elapsed = start_enq.elapsed();
    let live_after_enq = LIVE_BYTES.load(Ordering::Relaxed);
    let enq_allocs = ALLOC_COUNT.load(Ordering::Relaxed) - allocs_before;

    let start_deq = Instant::now();
    let mut dequeued = 0usize;
    while let Some(item) = scheduler.dequeue() {
        scheduler.complete(item.ticket);
        black_box(item.depth);
        dequeued += 1;
    }
    let deq_elapsed = start_deq.elapsed();
    let live_after_drain = LIVE_BYTES.load(Ordering::Relaxed);
    let queued_bytes = live_after_enq.saturating_sub(live_before);
    drop(scheduler);
    let live_after_drop = LIVE_BYTES.load(Ordering::Relaxed);
    let retained_bytes = live_after_drain.saturating_sub(live_after_drop);
    let total_ms = (enq_elapsed + deq_elapsed).as_secs_f64() * 1000.0;
    println!(
        "[B] Scheduler (50k URLs, accepted={accepted}, dequeued={dequeued}): enqueue={:.2} ms ({:.0} ops/s), dequeue+complete={:.2} ms ({:.0} ops/s), total={:.2} ms",
        enq_elapsed.as_secs_f64() * 1000.0,
        total_urls as f64 / enq_elapsed.as_secs_f64(),
        deq_elapsed.as_secs_f64() * 1000.0,
        dequeued as f64 / deq_elapsed.as_secs_f64(),
        total_ms
    );
    println!(
        "    Scheduler memory: queued_delta={:.1} B/url, retained_after_drain={:.1} B/url, enq_allocs={}",
        queued_bytes as f64 / accepted as f64,
        retained_bytes as f64 / accepted as f64,
        enq_allocs
    );
}

async fn bench_cache() {
    let dir =
        std::env::temp_dir().join(format!("rustscrapling-bench-cache-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let page_count = 200usize;
    let start_urls: Vec<String> = (0..page_count)
        .map(|i| format!("https://cache-bench.example.com/page/{i}"))
        .collect();
    let spec = CrawlSpec {
        start_urls,
        allowed_domains: vec!["cache-bench.example.com".to_owned()],
        max_pages: page_count,
        max_depth: 0,
        concurrency: 8,
        obey_robots: false,
        delay_ms: 0,
        development_mode: true,
        development_cache_dir: Some(dir.clone()),
        ..CrawlSpec::default()
    };
    let fetcher: Arc<dyn Fetcher> = Arc::new(MockCacheFetcher);

    let start_insert = Instant::now();
    let s1 = crawl(&spec, Arc::clone(&fetcher), |_| Ok(()))
        .await
        .expect("cold crawl");
    let insert_elapsed = start_insert.elapsed();

    // Warm lookup pass (re-uses same directory; 100% cache hits)
    let start_lookup = Instant::now();
    let s2 = crawl(&spec, Arc::clone(&fetcher), |_| Ok(()))
        .await
        .expect("warm crawl");
    let lookup_elapsed = start_lookup.elapsed();

    println!(
        "[C] DevCache ({page_count} pages): insert={:.2} ms ({:.0} pages/s, misses={}), lookup={:.2} ms ({:.0} pages/s, hits={})",
        insert_elapsed.as_secs_f64() * 1000.0,
        page_count as f64 / insert_elapsed.as_secs_f64(),
        s1.cache_misses,
        lookup_elapsed.as_secs_f64() * 1000.0,
        page_count as f64 / lookup_elapsed.as_secs_f64(),
        s2.cache_hits
    );

    let _ = std::fs::remove_dir_all(&dir);
}

async fn bench_sessions() {
    let mock: Arc<dyn Fetcher> = Arc::new(FastMockFetcher);
    let sessions = SessionSet::new(
        vec![
            ("default".to_owned(), Arc::clone(&mock)),
            ("api".to_owned(), Arc::clone(&mock)),
            ("stealth".to_owned(), Arc::clone(&mock)),
            ("mobile".to_owned(), Arc::clone(&mock)),
        ],
        "default",
    )
    .expect("session set");

    let reqs = [
        SpiderRequest::new("https://example.com/1"),
        SpiderRequest::new("https://example.com/2").sid("api"),
        SpiderRequest::new("https://example.com/3").sid("stealth"),
        SpiderRequest::new("https://example.com/4").sid("mobile"),
    ];

    let iters = 50_000usize;
    let start = Instant::now();
    for i in 0..iters {
        let req = &reqs[i & 3];
        let page = sessions.fetch_request(req).await.expect("fetch");
        black_box(page.status);
    }
    let elapsed = start.elapsed();
    println!(
        "[D] SessionSet dispatch ({iters} requests): {:.2} ms ({:.0} req/s)",
        elapsed.as_secs_f64() * 1000.0,
        iters as f64 / elapsed.as_secs_f64()
    );
}

#[tokio::main]
async fn main() {
    println!("=== rustscrapling-spider benchmark ===");
    bench_links();
    bench_scheduler();
    bench_cache().await;
    bench_sessions().await;
}
