//! Deterministic `--release` micro-benchmark for Loop 7-06 Research Adaptive
//! Stopping, SimHash Saturation, and Information-Gain Frontier Scoring.
//!
//! Run with:
//! `CARGO_SAFE_JOBS=2 ./scripts/cargo-safe run --release -p rustscrapling-spider --example bench_l7_research`

use rustscrapling_spider::{
    compute_simhash, crawl, AdaptiveStoppingConfig, AdaptiveStoppingTracker, CrawlSpec,
    FetchFuture, FetchPage, Fetcher, InformationGainConfig, InformationGainScorer, SimHashIndex,
};
use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;
use std::time::Instant;

fn build_corpus() -> Vec<String> {
    vec![
        "RustScrapling HTTP/3 QUIC transport with adaptive TLS fingerprinting achieves 95.0% yield \
         across 20 live benchmark sites with zero bot walls and 0.404s P50 latency."
            .to_owned(),
        "RFC 9114 defines HTTP/3 over QUIC with QPACK header compression, stream multiplexing, \
         and 0-RTT connection resumption for low-latency web acquisition."
            .to_owned(),
        "RustScrapling HTTP/3 QUIC transport with adaptive TLS fingerprinting achieves 95.0% yield \
         across 20 live benchmark sites with zero bot walls and 0.404s P50 latency!"
            .to_owned(),
        "2026年の量子コンピュータ研究では表面符号による誤り訂正が大幅に前進し、論理量子ビットの\
         エラー率が閾値を下回る実証結果が複数の学術論文で報告された。"
            .to_owned(),
        "Maximal Marginal Relevance (MMR) with char-trigram and 64-bit SimHash similarity removes \
         syndicated news mirrors and maximizes information density per 1K tokens."
            .to_owned(),
        "RustScrapling HTTP/3 QUIC transport with adaptive TLS fingerprinting achieves 95.0% yield \
         across 20 live benchmark sites with zero bot walls and 0.404s P50 latency."
            .to_owned(),
    ]
}

fn bench_adaptive_stopping() {
    let corpus = build_corpus();
    let cfg = AdaptiveStoppingConfig {
        query_terms: vec![
            "RustScrapling".into(),
            "HTTP3".into(),
            "QUIC".into(),
            "SimHash".into(),
            "latency".into(),
        ],
        critical_terms: vec!["SimHash".into()],
        coverage_threshold: 0.80,
        min_marginal_novelty: 0.15,
        consecutive_saturated_steps: 2,
        min_docs: 2,
    };

    let iters = 20_000usize;
    let start = Instant::now();
    let mut stop_count = 0usize;
    for _ in 0..iters {
        let mut tracker = AdaptiveStoppingTracker::new(cfg.clone());
        for doc in &corpus {
            let dec = tracker.observe_document(black_box(doc));
            if dec.should_stop {
                stop_count += 1;
                break;
            }
        }
    }
    let elapsed = start.elapsed();
    let total_docs = iters * corpus.len();
    let us_per_doc = elapsed.as_secs_f64() * 1_000_000.0 / total_docs as f64;
    println!(
        "[A] AdaptiveStoppingTracker ({iters} episodes x {} docs, stopped={stop_count}): {:.2} ms total, {:.2} us/doc ({:.0} docs/s)",
        corpus.len(),
        elapsed.as_secs_f64() * 1000.0,
        us_per_doc,
        total_docs as f64 / elapsed.as_secs_f64(),
    );
}

fn bench_information_gain() {
    let scorer = InformationGainScorer::new(InformationGainConfig::from_query(
        "RustScrapling HTTP3 QUIC RFC9114 benchmark 量子コンピュータ",
    ));
    let candidates = [
        (
            "https://arxiv.org/pdf/2401.12345.pdf",
            "HTTP3 QUIC RustScrapling benchmark paper",
        ),
        (
            "https://datatracker.ietf.org/doc/html/rfc9114",
            "RFC9114 HTTP/3 specification",
        ),
        (
            "https://quora.com/tag/best-web-scrapers",
            "Top 10 scrapers roundup",
        ),
        (
            "https://docs.rs/rustscrapling/latest/rustscrapling/",
            "RustScrapling official API documentation",
        ),
        (
            "https://research.example.jp/quantum-2026",
            "量子コンピュータ誤り訂正ベンチマーク",
        ),
    ];

    let iters = 100_000usize;
    let start = Instant::now();
    let mut acc = 0i64;
    for i in 0..iters {
        let (url, anchor) = candidates[i % candidates.len()];
        let score = scorer.score_candidate(black_box(url), black_box(anchor));
        acc = acc.wrapping_add(i64::from(score.priority));
    }
    let elapsed = start.elapsed();
    black_box(acc);
    let ns_per_cand = elapsed.as_secs_f64() * 1e9 / iters as f64;
    println!(
        "[B] InformationGainScorer ({iters} candidates): {:.2} ms total, {:.1} ns/cand ({:.0} cands/s)",
        elapsed.as_secs_f64() * 1000.0,
        ns_per_cand,
        iters as f64 / elapsed.as_secs_f64(),
    );
}

fn bench_simhash_saturation() {
    let corpus = build_corpus();
    let fps: Vec<u64> = corpus.iter().map(|d| compute_simhash(d)).collect();

    let iters = 200_000usize;
    let mut index = SimHashIndex::with_capacity(64, 3);
    for &fp in &fps {
        index.insert(fp);
    }

    let start = Instant::now();
    let mut dup_hits = 0usize;
    for i in 0..iters {
        let fp = fps[i % fps.len()] ^ ((i as u64 & 1) << (i % 64));
        if index.is_near_duplicate(black_box(fp)) {
            dup_hits += 1;
        }
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_secs_f64() * 1e9 / iters as f64;
    println!(
        "[C] SimHashIndex near-dup lookup ({iters} ops, hits={dup_hits}): {:.2} ms total, {:.1} ns/op ({:.0} ops/s)",
        elapsed.as_secs_f64() * 1000.0,
        ns_per_op,
        iters as f64 / elapsed.as_secs_f64(),
    );
}

struct SaturatedCrawlMock;

impl Fetcher for SaturatedCrawlMock {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            Ok(FetchPage {
                status: 200,
                url: url.to_owned(),
                content_type: "text/html".to_owned(),
                body: "<html><body><article><h1>RustScrapling Adaptive Stopping</h1>\
                       <p>RustScrapling adaptive stopping tracks query coverage and 64-bit SimHash \
                       saturation to avoid wasted fetches on redundant syndicated mirrors.</p>\
                       </article></body></html>"
                    .to_owned(),
                headers: BTreeMap::new(),
            })
        })
    }
}

async fn bench_adaptive_crawl_savings() {
    let start_urls: Vec<String> = (0..20)
        .map(|i| format!("https://bench.example.com/doc-{i}"))
        .collect();
    let base_spec = CrawlSpec {
        start_urls,
        allowed_domains: vec!["bench.example.com".to_owned()],
        max_pages: 20,
        max_depth: 0,
        concurrency: 1,
        ..CrawlSpec::default()
    };
    let mut adaptive_spec = base_spec.clone();
    adaptive_spec.adaptive_stopping = Some(AdaptiveStoppingConfig::from_query(
        "RustScrapling adaptive stopping",
    ));

    let fetcher: Arc<dyn Fetcher> = Arc::new(SaturatedCrawlMock);
    let t0 = Instant::now();
    let full = crawl(&base_spec, Arc::clone(&fetcher), |_| Ok(()))
        .await
        .expect("full crawl");
    let full_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t1 = Instant::now();
    let early = crawl(&adaptive_spec, Arc::clone(&fetcher), |_| Ok(()))
        .await
        .expect("adaptive crawl");
    let early_ms = t1.elapsed().as_secs_f64() * 1000.0;

    println!(
        "[D] Adaptive-Stopping Crawl (20 redundant pages): baseline={} pages ({:.2} ms) -> adaptive={} pages ({:.2} ms, {:.0}% fetches saved)",
        full.successful,
        full_ms,
        early.successful,
        early_ms,
        (1.0 - early.successful as f64 / full.successful.max(1) as f64) * 100.0,
    );
}

#[tokio::main]
async fn main() {
    println!("=== Loop 7-06 Research Adaptive Stopping & Saturation Benchmark ===");
    bench_adaptive_stopping();
    bench_information_gain();
    bench_simhash_saturation();
    bench_adaptive_crawl_savings().await;
}
