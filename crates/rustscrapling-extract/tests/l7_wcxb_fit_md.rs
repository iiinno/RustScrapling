//! Comprehensive tests for Loop 7 Track L7-01:
//! - WCXB 7-type lightweight page classifier (`PageType`)
//! - Adaptive extraction routing (Forum, Product, Service/Listing, Union fallback)
//! - Table (`colspan`/`rowspan`), Code (`<pre>`/`<code>` indentation), and Math
//!   (`<math>`, `<annotation encoding="application/x-tex">`, `data-latex`) fidelity
//! - 2-pass zero-LLM `fit_markdown` (BM25F heading 2.5x / code&table 1.5x / body 1.0x)
//!   and `pack_to_token_budget` (EN + JP + mixed).

use rustscrapling_extract::{
    classify_page_html, estimate_tokens, extract, extract_adaptive, extract_tables_from_html,
    fit_markdown, fit_markdown_detailed, pack_to_token_budget, ExtractOptions, ExtractionStrategy,
    PageType,
};

#[test]
fn classifies_all_seven_wcxb_page_types() {
    // 1. Article
    let article_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"NewsArticle","headline":"Rust 2026"}</script>
    </head><body>
        <article>
            <h1>Rust Memory Safety in Production</h1>
            <p>Engineering teams across the industry are adopting Rust to eliminate memory corruption bugs at compile time while retaining deterministic tail latency.</p>
            <p>Benchmarks show that zero-copy parsing and arena allocation keep memory footprints predictable under sustained load.</p>
            <p>Long-term maintenance costs also drop as strong type invariants prevent entire classes of concurrency regressions.</p>
        </article>
    </body></html>"#;
    let res = classify_page_html(article_html).unwrap();
    assert_eq!(
        res.page_type,
        PageType::Article,
        "features={:?}",
        res.features
    );
    assert!(res.confidence >= 0.5);

    // 2. Documentation
    let docs_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"TechArticle","headline":"API Reference"}</script>
    </head><body>
        <main class="docs documentation">
            <h1>Parser API Reference</h1>
            <h2>Overview</h2>
            <p>Use <code>parse_html</code> and <code>extract_dom</code> for arena-backed extraction.</p>
            <pre><code class="language-rust">fn main() {
    let dom = parse_html(input, &amp;Html5Options::default()).unwrap();
    println!("{}", dom.nodes.len());
}</code></pre>
            <h2>Options</h2>
            <p>Configure <code>ExtractOptions</code> with <code>page_url</code> and <code>query</code>.</p>
            <pre><code class="language-rust">let opts = ExtractOptions {
    page_url: Some("https://example.com"),
    query: Some("arena"),
    content_language: None,
};</code></pre>
        </main>
    </body></html>"#;
    let res = classify_page_html(docs_html).unwrap();
    assert_eq!(
        res.page_type,
        PageType::Documentation,
        "features={:?}",
        res.features
    );

    // 3. Service
    let service_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"Service","name":"Cloud Extraction API"}</script>
    </head><body>
        <main>
            <section class="hero"><h1>Enterprise Web Extraction Service</h1><p>Deterministic HTML to Markdown at millisecond latency.</p></section>
            <section class="features"><h2>Core Features</h2><p>Zero external browser required for static pages with automatic fallback.</p></section>
            <section class="solutions"><h2>Industry Solutions</h2><p>Built for AI research agents, compliance teams, and knowledge graphs.</p></section>
            <section class="testimonials"><h2>Customer Stories</h2><p>Teams report 4x faster ingestion pipelines with 70% lower token usage.</p></section>
        </main>
    </body></html>"#;
    let res = classify_page_html(service_html).unwrap();
    assert_eq!(
        res.page_type,
        PageType::Service,
        "features={:?}",
        res.features
    );

    // 4. Forum
    let forum_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"DiscussionForumPosting","headline":"Best arena allocator?"}</script>
    </head><body>
        <main class="forum-thread">
            <h1>Best arena allocator for HTML DOM?</h1>
            <div class="thread-op"><p>We are evaluating flat Vec arenas versus typed-arena for 500KB HTML documents.</p></div>
            <div class="comment" data-comment-id="1"><p>Flat Vec with u32 NodeId indices avoids pointer chasing and halves cache misses.</p></div>
            <div class="comment" data-comment-id="2"><p>Agree — pre-allocating nodes by input_bytes / 16 also eliminates reallocations.</p></div>
            <div class="reply" data-comment-id="3"><p>We measured a 35% speedup in release mode after switching from Rc to u32 indices.</p></div>
        </main>
    </body></html>"#;
    let res = classify_page_html(forum_html).unwrap();
    assert_eq!(
        res.page_type,
        PageType::Forum,
        "features={:?}",
        res.features
    );

    // 5. Collection
    let collection_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"CollectionPage","name":"Design Systems Gallery"}</script>
    </head><body>
        <main>
            <h1>Curated Design Systems Collection</h1>
            <div class="gallery">
                <div class="showcase-card"><figure><figcaption>System Alpha: Minimalist grid with strict 8px baseline rhythm and accessible contrast tokens.</figcaption></figure></div>
                <div class="showcase-card"><figure><figcaption>System Beta: Editorial typography pairing serif display headlines with crisp monospace tables.</figcaption></figure></div>
                <div class="showcase-card"><figure><figcaption>System Gamma: High-density data dashboard components engineered for real-time telemetry.</figcaption></figure></div>
                <div class="showcase-card"><figure><figcaption>System Delta: Tactile mobile-first card surfaces with smooth spring transitions.</figcaption></figure></div>
            </div>
        </main>
    </body></html>"#;
    let res = classify_page_html(collection_html).unwrap();
    assert_eq!(
        res.page_type,
        PageType::Collection,
        "features={:?}",
        res.features
    );

    // 6. Listing
    let listing_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"ItemList","name":"Latest Rust Crates"}</script>
    </head><body>
        <main>
            <h1>Latest Systems Crates Directory</h1>
            <ul class="crate-list">
                <li class="listing-row"><a href="/c/1">fast-html-arena — Zero-copy HTML5 arena DOM</a></li>
                <li class="listing-row"><a href="/c/2">bm25f-lite — Field-weighted BM25F scorer</a></li>
                <li class="listing-row"><a href="/c/3">table-grid — Colspan/rowspan grid normalizer</a></li>
                <li class="listing-row"><a href="/c/4">mathml-tex — MathML to LaTeX extractor</a></li>
                <li class="listing-row"><a href="/c/5">token-pack — Deterministic token budget packer</a></li>
            </ul>
        </main>
    </body></html>"#;
    let res = classify_page_html(listing_html).unwrap();
    assert_eq!(
        res.page_type,
        PageType::Listing,
        "features={:?}",
        res.features
    );

    // 7. Product
    let product_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"Product","name":"ErgoMech Split Keyboard","sku":"EM-2026","offers":{"@type":"Offer","price":"249.00","priceCurrency":"USD","availability":"https://schema.org/InStock"},"aggregateRating":{"@type":"AggregateRating","ratingValue":"4.9","reviewCount":"312"}}</script>
    </head><body>
        <main class="product-page">
            <h1>ErgoMech Split Keyboard</h1>
            <div class="price-box" itemprop="price">$249.00</div>
            <p>Hot-swappable low-profile mechanical split keyboard with machined aluminum chassis and QMK firmware.</p>
        </main>
    </body></html>"#;
    let res = classify_page_html(product_html).unwrap();
    assert_eq!(
        res.page_type,
        PageType::Product,
        "features={:?}",
        res.features
    );
}

#[test]
fn forum_preserves_comment_containers_while_article_strips_them() {
    let forum_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"DiscussionForumPosting"}</script>
    </head><body>
        <main>
            <h1>How do you benchmark HTML extractors?</h1>
            <div class="comments">
                <div class="comment"><p>First commenter: Always run with --release and use black_box around both input and output.</p></div>
                <div class="comment"><p>Second commenter: Measure both P50 latency and bytes per second across EN and CJK corpora.</p></div>
                <div class="comment"><p>Third commenter: Include malformed tables and deeply nested code blocks in your fixture set.</p></div>
            </div>
        </main>
    </body></html>"#;

    let adaptive = extract_adaptive(forum_html, ExtractOptions::default()).unwrap();
    assert_eq!(adaptive.classification.page_type, PageType::Forum);
    assert_eq!(adaptive.strategy, ExtractionStrategy::ForumPreserveComments);
    assert!(
        adaptive
            .page
            .markdown
            .contains("First commenter: Always run with --release"),
        "forum comments must be preserved:\n{}",
        adaptive.page.markdown
    );
    assert!(adaptive
        .page
        .markdown
        .contains("Third commenter: Include malformed tables"));

    // Contrast: regular Article page still strips its trailing `<div class="comments">` chrome.
    let article_html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"Article"}</script>
    </head><body>
        <article>
            <h1>Quarterly Performance Report</h1>
            <p>Our distributed storage engine reduced P99 read latency from 18ms to 4.2ms after introducing lock-free page caches and io_uring batch submissions across all production clusters.</p>
            <p>In addition, background compaction overhead fell by 42% thanks to adaptive write-amplification throttling tuned for NVMe namespaces.</p>
        </article>
        <div class="comments"><p>Random reader comment that should be stripped on normal articles.</p></div>
    </body></html>"#;

    let article_res = extract_adaptive(article_html, ExtractOptions::default()).unwrap();
    assert_eq!(article_res.classification.page_type, PageType::Article);
    assert!(!article_res.page.markdown.contains("Random reader comment"));
}

#[test]
fn product_page_merges_structured_json_ld_specs_with_dom_body() {
    let html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{
            "@context": "https://schema.org",
            "@type": "Product",
            "name": "Studio DAC Pro X1",
            "brand": {"@type": "Brand", "name": "AcoustiLab"},
            "sku": "AL-DAC-X1",
            "offers": {
                "@type": "Offer",
                "price": "599.00",
                "priceCurrency": "USD",
                "availability": "https://schema.org/InStock"
            },
            "aggregateRating": {
                "@type": "AggregateRating",
                "ratingValue": "4.8",
                "reviewCount": "142"
            },
            "additionalProperty": [
                {"@type": "PropertyValue", "name": "Dynamic Range", "value": "132 dB"},
                {"@type": "PropertyValue", "name": "Sample Rate", "value": "768 kHz PCM / DSD512"}
            ]
        }</script>
    </head><body>
        <main class="product-detail">
            <h1>Studio DAC Pro X1</h1>
            <p>Reference-grade balanced digital-to-analog converter engineered for mastering studios and audiophile desktop rigs.</p>
        </main>
    </body></html>"#;

    let res = extract_adaptive(html, ExtractOptions::default()).unwrap();
    assert_eq!(res.classification.page_type, PageType::Product);
    assert_eq!(res.strategy, ExtractionStrategy::ProductJsonLdMerged);
    assert!(res.page.markdown.contains("Reference-grade balanced"));
    assert!(res.page.markdown.contains("AcoustiLab"));
    assert!(res.page.markdown.contains("599.00 USD"));
    assert!(res.page.markdown.contains("4.8/5 (142 reviews)"));
    assert!(res.page.markdown.contains("AL-DAC-X1"));
    assert!(res.page.markdown.contains("132 dB"));
    assert!(res.page.markdown.contains("768 kHz PCM / DSD512"));
}

#[test]
fn service_page_combines_multiple_high_density_sections() {
    let html = r#"<!doctype html><html><head>
        <script type="application/ld+json">{"@context":"https://schema.org","@type":"Service","name":"Edge Compute"}</script>
    </head><body>
        <header><nav><a href="/login">Login</a></nav></header>
        <main>
            <section class="hero">
                <h1>Global Edge Runtime</h1>
                <p>Deploy Rust WebAssembly workers to 300+ edge locations with sub-millisecond cold starts and deterministic isolation guarantees.</p>
            </section>
            <section class="features">
                <h2>Zero-Cold-Start Architecture</h2>
                <p>Snapshot-based isolate instantiation boots your handlers in under 400 microseconds without container overhead.</p>
            </section>
            <section class="solutions">
                <h2>Compliance and Telemetry</h2>
                <p>Real-time OpenTelemetry traces, regional data residency controls, and automatic DDoS mitigation are enabled by default.</p>
            </section>
        </main>
    </body></html>"#;

    let res = extract_adaptive(html, ExtractOptions::default()).unwrap();
    assert_eq!(res.classification.page_type, PageType::Service);
    assert!(res.page.markdown.contains("Global Edge Runtime"));
    assert!(res.page.markdown.contains("Zero-Cold-Start Architecture"));
    assert!(res.page.markdown.contains("Compliance and Telemetry"));
}

#[test]
fn preserves_pre_code_indentation_and_newlines() {
    let html = r#"<!doctype html><html><body><article>
        <h1>Indentation Test</h1>
        <p>Python and Rust code blocks must preserve exact indentation and blank lines.</p>
        <pre><code class="language-python">def compute(items):
    total = 0
    for x in items:
        if x > 0:
            total += x

    return total</code></pre>
        <pre><code>	tab_indented_line()
		double_tab_line()</code></pre>
    </article></body></html>"#;

    let page = extract(html, ExtractOptions::default()).unwrap();
    let expected_py = "```python\ndef compute(items):\n    total = 0\n    for x in items:\n        if x > 0:\n            total += x\n\n    return total\n```";
    assert!(
        page.markdown.contains(expected_py),
        "Python indentation/blank line was mangled:\n{}",
        page.markdown
    );
    assert!(
        page.markdown
            .contains("\ttab_indented_line()\n\t\tdouble_tab_line()"),
        "Tab indentation was mangled:\n{}",
        page.markdown
    );
}

#[test]
fn preserves_mathml_annotations_and_data_latex_attributes() {
    let html = r#"<!doctype html><html><body><article>
        <h1>Physics Equations</h1>
        <p>Einstein's mass-energy equivalence is
            <math xmlns="http://www.w3.org/1998/Math/MathML">
                <semantics>
                    <mrow><mi>E</mi><mo>=</mo><mi>m</mi><msup><mi>c</mi><mn>2</mn></msup></mrow>
                    <annotation encoding="application/x-tex">E = mc^2</annotation>
                </semantics>
            </math>
            in special relativity.</p>
        <math display="block" xmlns="http://www.w3.org/1998/Math/MathML">
            <semantics>
                <mrow><mo>∫</mo><msup><mi>e</mi><mrow><mo>-</mo><msup><mi>x</mi><mn>2</mn></msup></mrow></msup><mi>d</mi><mi>x</mi></mrow>
                <annotation encoding="application/x-tex">\int_{-\infty}^{\infty} e^{-x^2}\,dx = \sqrt{\pi}</annotation>
            </semantics>
        </math>
        <p>Inline KaTeX span: <span class="katex" data-latex="a^2 + b^2 = c^2">a2+b2=c2</span>.</p>
        <div class="math-block" data-latex="\sum_{n=1}^{\infty} \frac{1}{n^2} = \frac{\pi^2}{6}">sum</div>
    </article></body></html>"#;

    let page = extract(html, ExtractOptions::default()).unwrap();
    assert!(
        page.markdown.contains("$E = mc^2$"),
        "inline MathML annotation missing:\n{}",
        page.markdown
    );
    assert!(
        page.markdown
            .contains(r#"$$\int_{-\infty}^{\infty} e^{-x^2}\,dx = \sqrt{\pi}$$"#),
        "display MathML annotation missing:\n{}",
        page.markdown
    );
    assert!(
        page.markdown.contains("$a^2 + b^2 = c^2$"),
        "inline data-latex missing:\n{}",
        page.markdown
    );
    assert!(
        page.markdown
            .contains(r#"$$\sum_{n=1}^{\infty} \frac{1}{n^2} = \frac{\pi^2}{6}$$"#),
        "block data-latex missing:\n{}",
        page.markdown
    );
    assert!(
        !page.markdown.contains("a2+b2=c2"),
        "garbled fallback span leaked:\n{}",
        page.markdown
    );
}

#[test]
fn expands_colspan_and_rowspan_cleanly_in_markdown_and_structured_tables() {
    let html = r#"<!doctype html><html><body><article>
        <h1>Quarterly Revenue</h1>
        <p>Breakdown by region and half-year period.</p>
        <table>
            <thead>
                <tr>
                    <th rowspan="2">Region</th>
                    <th colspan="2">2026 Revenue</th>
                </tr>
                <tr>
                    <th>H1</th>
                    <th>H2</th>
                </tr>
            </thead>
            <tbody>
                <tr>
                    <td rowspan="2">APAC</td>
                    <td>120M</td>
                    <td>145M</td>
                </tr>
                <tr>
                    <td>130M</td>
                    <td>160M</td>
                </tr>
                <tr>
                    <td>EMEA</td>
                    <td colspan="2">210M (Combined)</td>
                </tr>
            </tbody>
        </table>
    </article></body></html>"#;

    let page = extract(html, ExtractOptions::default()).unwrap();
    let table_lines: Vec<&str> = page
        .markdown
        .lines()
        .filter(|l| l.trim_start().starts_with('|'))
        .collect();
    assert!(
        table_lines.len() >= 6,
        "expected header rows + separator + 3 body rows, got:\n{}",
        page.markdown
    );
    // Every Markdown table row must have the exact same number of columns (3 cols => 4 pipes).
    for line in &table_lines {
        let pipes = line.matches('|').count();
        assert_eq!(pipes, 4, "non-rectangular table row: {line}");
    }
    assert!(page.markdown.contains("| APAC | 130M | 160M |"));
    assert!(page
        .markdown
        .contains("| EMEA | 210M (Combined) | 210M (Combined) |"));

    // Structured table extraction remains consistent.
    let extracted = extract_tables_from_html(html).unwrap();
    assert_eq!(extracted.total_tables, 1);
    assert_eq!(extracted.tables[0].headers.len(), 3);
    assert_eq!(extracted.tables[0].rows.len(), 3);
    assert_eq!(extracted.tables[0].rows[1][0], "APAC");
    assert_eq!(extracted.tables[0].rows[2][2], "210M (Combined)");
}

#[test]
fn fit_markdown_two_pass_bm25f_ranks_headings_and_code_above_body_and_handles_jp_en() {
    let md = r#"# Introduction

We use cookies to personalize ads. Please manage your cookie preferences.

Subscribe to our newsletter for weekly updates!

[Home](/home) [About](/about) [Pricing](/pricing) [Blog](/blog) [Careers](/careers)

## Arena Memory Layout

General discussion about allocation strategies in systems programming languages.

## BM25F Scoring Algorithm

The BM25F scoring function weights headings at 2.5x and code or tables at 1.5x relative to body prose.

```rust
fn bm25f_score(tf_heading: f64, tf_code: f64, tf_body: f64) -> f64 {
    2.5 * tf_heading + 1.5 * tf_code + 1.0 * tf_body
}
```

## 日本語の省電力データセンター設計

国内の次世代データセンターでは、液冷システムと省電力半導体の導入によりPUE値を1.18まで低減する実証が進んでいる。

| 項目 | 2025年 | 2026年 |
| --- | --- | --- |
| 省電力PUE | 1.29 | 1.18 |
| 再エネ比率 | 56% | 68% |

## Unrelated Gardening Notes

Tomatoes grow best in sunny soil with regular watering during early summer months.
"#;

    // English query: should prune boilerplate, select BM25F section + code block, drop gardening.
    let en_res = fit_markdown_detailed(md, "bm25f_score heading weights", 120);
    assert!(en_res.used_bm25f);
    assert!(
        en_res.pruned_blocks >= 2,
        "expected Pass 1 pruning: {en_res:?}"
    );
    assert!(
        en_res.output_tokens <= 120,
        "exceeded budget: {}",
        en_res.output_tokens
    );
    assert!(en_res.markdown.contains("BM25F Scoring Algorithm"));
    assert!(en_res.markdown.contains("fn bm25f_score"));
    assert!(!en_res.markdown.contains("cookie preferences"));
    assert!(!en_res.markdown.contains("Tomatoes grow best"));

    // Japanese + English mixed query: CJK bi-grams match JP section & table.
    let jp_md = fit_markdown(md, "省電力 データセンター PUE", 120);
    assert!(estimate_tokens(&jp_md) <= 120);
    assert!(
        jp_md.contains("省電力データセンター設計") || jp_md.contains("省電力PUE"),
        "expected JP section match:\n{jp_md}"
    );
    assert!(!jp_md.contains("Tomatoes grow best"));

    // Token budget packer standalone test
    let packed = pack_to_token_budget(md, 60);
    assert!(!packed.is_empty());
    assert!(
        estimate_tokens(&packed) <= 60,
        "packed tokens {} > 60",
        estimate_tokens(&packed)
    );
    assert_eq!(pack_to_token_budget(md, 0), "");
    assert_eq!(fit_markdown(md, "query", 0), "");
}
