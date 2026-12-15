//! Deterministic `--release` micro-benchmark for Loop 7 Track L7-01:
//! - WCXB 7-type lightweight page classification
//! - Adaptive extraction across all 7 archetypes (with tables, code, math)
//! - 2-pass zero-LLM `fit_markdown` (BM25F EN + JP) & `pack_to_token_budget`
//!
//! Run with:
//!   CARGO_SAFE_JOBS=2 ./scripts/cargo-safe run --release -p rustscrapling-extract --example bench_l7_extract

use std::hint::black_box;
use std::time::Instant;

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_extract::{
    classify_page_dom, classify_page_html, estimate_tokens, extract_adaptive, extract_dom_adaptive,
    fit_markdown, fit_markdown_detailed, pack_to_token_budget, ExtractOptions, PageType,
};

fn build_docs_math_table_page() -> String {
    let mut html = String::with_capacity(64_000);
    html.push_str(
        r#"<!doctype html><html lang="en"><head>
<title>WCXB Benchmark Documentation</title>
<script type="application/ld+json">{"@context":"https://schema.org","@type":"TechArticle","headline":"WCXB Benchmark Documentation"}</script>
</head><body><main class="docs documentation">
<h1>High-Throughput Extraction Engine</h1>
<p>We use cookies to measure traffic. Manage your cookie preferences.</p>
"#,
    );
    for i in 0..16 {
        html.push_str(&format!(
            r#"<section>
<h2>Section {i}: BM25F Ranking and Math Fidelity</h2>
<p>Section {i} describes how arena-indexed traversal preserves inline math <math><semantics><mi>E</mi><annotation encoding="application/x-tex">E_{i} = m c^2 + \alpha_{i}</annotation></semantics></math> and <span data-latex="f(x) = \sum_{{k=1}}^{{n}} w_k x_k">fx</span> without dropping cells.</p>
<pre><code class="language-rust">pub fn score_block_{i}(tf_h: f64, tf_c: f64, tf_b: f64) -> f64 {{
    let weighted = 2.5 * tf_h + 1.5 * tf_c + 1.0 * tf_b;
    weighted / (weighted + 1.2)
}}</code></pre>
<table>
  <thead>
    <tr><th rowspan="2">Metric</th><th colspan="2">Run {i}</th></tr>
    <tr><th>EN</th><th>JP</th></tr>
  </thead>
  <tbody>
    <tr><td rowspan="2">Latency (us)</td><td>{l1}</td><td>{l2}</td></tr>
    <tr><td>{l3}</td><td>{l4}</td></tr>
  </tbody>
</table>
</section>"#,
            l1 = 120 + i * 3,
            l2 = 140 + i * 3,
            l3 = 95 + i * 2,
            l4 = 110 + i * 2,
        ));
    }
    html.push_str(
        r#"<section>
<h2>日本語の省電力データセンター最適化</h2>
<p>次世代の省電力データセンターでは液冷技術と高効率半導体を組み合わせ、PUE値を1.18まで削減する運用が標準化している。</p>
</section>
</main></body></html>"#,
    );
    html
}

fn build_forum_page() -> String {
    let mut html = String::with_capacity(32_000);
    html.push_str(
        r#"<!doctype html><html lang="en"><head>
<script type="application/ld+json">{"@context":"https://schema.org","@type":"DiscussionForumPosting","headline":"Zero-copy HTML parsing"}</script>
</head><body><main class="forum-thread">
<h1>Zero-copy HTML parsing trade-offs</h1>
<div class="comments">"#,
    );
    for i in 0..40 {
        html.push_str(&format!(
            r#"<div class="comment" data-comment-id="{i}"><p>Comment #{i}: Arena indices keep DOM traversal cache-friendly while avoiding recursive stack overflows on deeply nested pages.</p></div>"#
        ));
    }
    html.push_str("</div></main></body></html>");
    html
}

fn build_product_page() -> String {
    r#"<!doctype html><html lang="en"><head>
<script type="application/ld+json">{
  "@context":"https://schema.org","@type":"Product",
  "name":"UltraLight Carbon Tripod","brand":{"@type":"Brand","name":"OptiMount"},
  "sku":"OM-CF-900",
  "offers":{"@type":"Offer","price":"349.00","priceCurrency":"USD","availability":"https://schema.org/InStock"},
  "aggregateRating":{"@type":"AggregateRating","ratingValue":"4.9","reviewCount":"518"},
  "additionalProperty":[
    {"@type":"PropertyValue","name":"Weight","value":"890 g"},
    {"@type":"PropertyValue","name":"Max Load","value":"18 kg"}
  ]
}</script>
</head><body><main class="product-detail">
<h1>UltraLight Carbon Tripod</h1>
<p>Ten-layer braided carbon fiber tripod designed for backcountry landscape photography and cinema rigs.</p>
</main></body></html>"#
        .to_owned()
}

fn main() {
    let docs_html = build_docs_math_table_page();
    let forum_html = build_forum_page();
    let product_html = build_product_page();

    // Sanity checks
    let docs_res = extract_adaptive(&docs_html, ExtractOptions::default()).unwrap();
    assert_eq!(docs_res.classification.page_type, PageType::Documentation);
    let forum_res = extract_adaptive(&forum_html, ExtractOptions::default()).unwrap();
    assert_eq!(forum_res.classification.page_type, PageType::Forum);
    assert!(forum_res.page.markdown.contains("Comment #39"));
    let prod_res = extract_adaptive(&product_html, ExtractOptions::default()).unwrap();
    assert_eq!(prod_res.classification.page_type, PageType::Product);
    assert!(prod_res.page.markdown.contains("349.00 USD"));

    let docs_dom = parse_html(&docs_html, &Html5Options::default()).unwrap();
    let docs_md = docs_res.page.markdown.clone();

    let iters = 100usize;

    // Warmup
    for _ in 0..5 {
        black_box(classify_page_dom(black_box(&docs_dom)));
        black_box(extract_dom_adaptive(black_box(&docs_dom), ExtractOptions::default()).unwrap());
        black_box(fit_markdown(
            black_box(&docs_md),
            "bm25f_score math fidelity",
            400,
        ));
    }

    // 1. classify_page_dom (pre-parsed DOM)
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(classify_page_dom(black_box(&docs_dom)));
    }
    let dt_classify_dom = t0.elapsed();

    // 2. classify_page_html (parse + classify)
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(classify_page_html(black_box(&docs_html)).unwrap());
    }
    let dt_classify_html = t0.elapsed();

    // 3. extract_dom_adaptive (Documentation + math + colspan/rowspan tables)
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(extract_dom_adaptive(black_box(&docs_dom), ExtractOptions::default()).unwrap());
    }
    let dt_adaptive_dom = t0.elapsed();

    // 4. extract_adaptive (Forum with 40 comments preserved)
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(extract_adaptive(black_box(&forum_html), ExtractOptions::default()).unwrap());
    }
    let dt_forum = t0.elapsed();

    // 5. fit_markdown EN (2-pass BM25F, budget=400 tokens)
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(fit_markdown(
            black_box(&docs_md),
            "score_block_7 BM25F ranking math",
            400,
        ));
    }
    let dt_fit_en = t0.elapsed();

    // 6. fit_markdown JP+EN (2-pass BM25F CJK bi-grams, budget=300 tokens)
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(fit_markdown(
            black_box(&docs_md),
            "省電力 データセンター PUE",
            300,
        ));
    }
    let dt_fit_jp = t0.elapsed();

    // 7. pack_to_token_budget (budget=400 tokens)
    let t0 = Instant::now();
    for _ in 0..iters {
        black_box(pack_to_token_budget(black_box(&docs_md), 400));
    }
    let dt_pack = t0.elapsed();

    let fit_sample = fit_markdown_detailed(&docs_md, "score_block_7 BM25F ranking math", 400);
    let report = |label: &str, bytes: usize, dur: std::time::Duration| {
        let us = dur.as_secs_f64() * 1_000_000.0 / iters as f64;
        let mb_s = (bytes as f64 * iters as f64) / (1024.0 * 1024.0) / dur.as_secs_f64();
        println!("  {label:<28} | {us:>8.1} us/op | {mb_s:>7.2} MB/s");
    };

    println!(
        "=== L7-01 Micro-Benchmark (docs={} bytes, md={} bytes / {} tok, iters={}) ===",
        docs_html.len(),
        docs_md.len(),
        estimate_tokens(&docs_md),
        iters
    );
    report("classify_page_dom (docs)", docs_html.len(), dt_classify_dom);
    report(
        "classify_page_html (docs)",
        docs_html.len(),
        dt_classify_html,
    );
    report(
        "extract_dom_adaptive (docs)",
        docs_html.len(),
        dt_adaptive_dom,
    );
    report("extract_adaptive (forum)", forum_html.len(), dt_forum);
    report("fit_markdown EN (400 tok)", docs_md.len(), dt_fit_en);
    report("fit_markdown JP (300 tok)", docs_md.len(), dt_fit_jp);
    report("pack_to_token_budget (400)", docs_md.len(), dt_pack);
    println!(
        "  fit_markdown compression     | {} -> {} tokens ({:.1}% reduction, pruned_blocks={})",
        fit_sample.input_tokens,
        fit_sample.output_tokens,
        (1.0 - (fit_sample.output_tokens as f64 / fit_sample.input_tokens.max(1) as f64)) * 100.0,
        fit_sample.pruned_blocks,
    );
}
