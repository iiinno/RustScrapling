use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::libxml_backend::{parse_selector_content, CompatOptions, SelectorContent};
use rustscrapling_dom::serialize::outer_html;
use std::hint::black_box;
use std::time::Instant;

fn generate_realistic_html() -> String {
    let mut s = String::with_capacity(400_000);
    s.push_str("<!DOCTYPE html>\n<html lang=\"ja\">\n<head>\n");
    s.push_str("  <meta charset=\"utf-8\">\n");
    s.push_str("  <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n");
    s.push_str("  <title>RustScrapling Benchmark &amp; 日本語テストページ</title>\n");
    s.push_str("  <link rel=\"stylesheet\" href=\"/assets/main.css\">\n");
    s.push_str("  <style>body { font-family: sans-serif; } .card > p { margin: 0; }</style>\n");
    s.push_str("  <script>window.__DATA__ = { ok: true, count: 1 < 2 && 3 > 1 };</script>\n");
    s.push_str("</head>\n<body class=\"page-root theme-light\" data-testid=\"bench-body\">\n");
    s.push_str("<header id=\"site-header\" role=\"banner\"><nav aria-label=\"Primary\">");
    for i in 0..12 {
        s.push_str(&format!(
            "<a class=\"nav-link\" href=\"/section/{i}\" data-id=\"nav-{i}\" rel=\"noopener\">Section {i} / セクション{i}</a>"
        ));
    }
    s.push_str("</nav></header>\n<main id=\"content\" role=\"main\">\n");

    // 60 nested articles with Japanese + English text, entities, comments, lists, and a table each.
    for a in 0..60 {
        s.push_str(&format!(
            "<!-- article block {a} start -->\n\
             <article id=\"article-{a}\" class=\"post-card featured\" data-id=\"art-{a}\" data-state=\"published\">\n\
               <header class=\"post-header\">\n\
                 <h2 class=\"post-title\"><a href=\"https://example.com/posts/{a}?ref=home&amp;lang=ja\" title=\"Post &quot;{a}&quot;\">Article #{a}: 高速HTMLパーサとDOM構築の最適化 &amp; Benchmarks</a></h2>\n\
                 <div class=\"meta\"><span class=\"author\" data-testid=\"author-{a}\">Author {a}</span> <time datetime=\"2026-12-14\">2026-12-14</time></div>\n\
               </header>\n\
               <div class=\"post-body\">\n\
                 <p class=\"lead\">This paragraph mixes English &amp; 日本語のテキスト with entities like &lt;div&gt;, &quot;quotes&quot;, &amp;nbsp;&nbsp;and <strong>inline <em>formatting</em></strong> for realistic DOM trees.</p>\n\
                 <p>Second paragraph in article {a}: 並列処理とゼロコピー設計により、メモリアロケーションを最小化しつつHTML5仕様に完全準拠した解析を実現します。Performance &gt; 100 MB/s is the target.</p>\n\
                 <ul class=\"tag-list\">\n\
                   <li class=\"tag-item\" data-value=\"rust\">Rust</li>\n\
                   <li class=\"tag-item\" data-value=\"dom\">DOM &amp; HTML5</li>\n\
                   <li class=\"tag-item\" data-value=\"perf\">最適化 #{a}</li>\n\
                 </ul>\n\
                 <table class=\"metrics-table\" cellpadding=\"4\" cellspacing=\"0\">\n\
                   <thead><tr><th scope=\"col\">Metric</th><th scope=\"col\">Value</th><th scope=\"col\">Notes</th></tr></thead>\n\
                   <tbody>\n"
        ));
        for r in 0..8 {
            s.push_str(&format!(
                "                     <tr class=\"row-{r}\" data-id=\"r-{a}-{r}\">\n\
                       <td class=\"col-name\">metric_{a}_{r}</td>\n\
                       <td class=\"col-val\" data-value=\"{val}\">{val} &mu;s</td>\n\
                       <td class=\"col-note\"><a href=\"/detail/{a}/{r}\" class=\"detail-link\" aria-label=\"Detail {a}-{r}\">詳細リンク &amp; Info ({r})</a></td>\n\
                     </tr>\n",
                val = (a * 17 + r * 31) % 997
            ));
        }
        s.push_str(
            "                   </tbody>\n\
                 </table>\n\
                 <button type=\"button\" class=\"btn-expand\" disabled hidden>Expand</button>\n\
               </div>\n\
             </article>\n",
        );
    }

    s.push_str("</main>\n<footer id=\"site-footer\"><p>&copy; 2026 RustScrapling Benchmark Suite</p></footer>\n</body>\n</html>\n");
    s
}

fn bench_us<F: FnMut()>(warmup: usize, iters: usize, mut f: F) -> (f64, f64) {
    for _ in 0..warmup {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    (samples[0], samples[samples.len() / 2])
}

fn main() {
    let html = generate_realistic_html();
    let bytes = html.len();
    let mb = bytes as f64 / (1024.0 * 1024.0);

    let html5_opts = Html5Options::default();
    let compat_opts = CompatOptions::default();

    // Baseline verification checksums
    let dom5 = parse_html5(&html, &html5_opts).unwrap();
    let dom_xml = parse_selector_content(SelectorContent::Text(&html), &compat_opts).unwrap();
    let txt5 = dom5.text_content(dom5.root);
    let ser5 = outer_html(&dom5, dom5.root);
    let desc5 = dom5.descendants_or_self(dom5.root);

    let mut attr_hits = 0usize;
    let mut elem_sample = Vec::new();
    for (idx, &n) in desc5.iter().enumerate() {
        if dom5.node(n).is_element() {
            if dom5.attr(n, "class").is_some() {
                attr_hits += 1;
            }
            if dom5.attr(n, "id").is_some() {
                attr_hits += 1;
            }
            if dom5.attr(n, "href").is_some() {
                attr_hits += 1;
            }
            if dom5.attr(n, "data-id").is_some() {
                attr_hits += 1;
            }
            if idx % 10 == 0 {
                elem_sample.push(n);
            }
        }
    }
    let path_len_sum: usize = elem_sample
        .iter()
        .map(|&n| dom5.element_path(n).len())
        .sum();

    println!("=== rustscrapling-dom benchmark ===");
    println!(
        "HTML size: {} bytes ({:.2} KiB) | html5 nodes={} elems={} | libxml nodes={} elems={}",
        bytes,
        bytes as f64 / 1024.0,
        dom5.nodes.len(),
        dom5.element_count(),
        dom_xml.nodes.len(),
        dom_xml.element_count(),
    );
    println!(
        "Checksums: text_len={} outer_html_len={} attr_hits={} path_len_sum={}",
        txt5.len(),
        ser5.len(),
        attr_hits,
        path_len_sum,
    );

    let t_parse_html5 = bench_us(5, 40, || {
        let d = parse_html5(black_box(&html), &html5_opts).unwrap();
        black_box(d.nodes.len());
    });

    let t_parse_libxml = bench_us(5, 40, || {
        let d =
            parse_selector_content(SelectorContent::Text(black_box(&html)), &compat_opts).unwrap();
        black_box(d.nodes.len());
    });

    let t_text_content = bench_us(10, 100, || {
        let t = dom5.text_content(black_box(dom5.root));
        black_box(t.len());
    });

    let t_descendants = bench_us(10, 100, || {
        let d = dom5.descendants_or_self(black_box(dom5.root));
        black_box(d.len());
    });

    let t_attr_scan = bench_us(10, 100, || {
        let mut hits = 0usize;
        for &n in &desc5 {
            if dom5.node(n).is_element() {
                if dom5.attr(n, "class").is_some() {
                    hits += 1;
                }
                if dom5.attr(n, "id").is_some() {
                    hits += 1;
                }
                if dom5.attr(n, "href").is_some() {
                    hits += 1;
                }
                if dom5.attr(n, "data-id").is_some() {
                    hits += 1;
                }
            }
        }
        black_box(hits);
    });

    let t_elem_path = bench_us(10, 100, || {
        let mut sum = 0usize;
        for &n in &elem_sample {
            sum += dom5.element_path(black_box(n)).len();
        }
        black_box(sum);
    });

    let t_outer_html = bench_us(10, 100, || {
        let s = outer_html(&dom5, black_box(dom5.root));
        black_box(s.len());
    });

    let t_full_html5 = bench_us(5, 30, || {
        let d = parse_html5(black_box(&html), &html5_opts).unwrap();
        let desc = d.descendants_or_self(d.root);
        let mut hits = 0usize;
        for &n in &desc {
            if d.node(n).is_element() {
                if d.attr(n, "class").is_some() {
                    hits += 1;
                }
                if d.attr(n, "href").is_some() {
                    hits += 1;
                }
            }
        }
        let txt = d.text_content(d.root);
        let ser = outer_html(&d, d.root);
        black_box((hits, txt.len(), ser.len()));
    });

    let t_full_libxml = bench_us(5, 30, || {
        let d =
            parse_selector_content(SelectorContent::Text(black_box(&html)), &compat_opts).unwrap();
        let desc = d.descendants_or_self(d.root);
        let mut hits = 0usize;
        for &n in &desc {
            if d.node(n).is_element() {
                if d.attr(n, "class").is_some() {
                    hits += 1;
                }
                if d.attr(n, "href").is_some() {
                    hits += 1;
                }
            }
        }
        let txt = d.text_content(d.root);
        let ser = outer_html(&d, d.root);
        black_box((hits, txt.len(), ser.len()));
    });

    let rows = [
        ("parse_html5", t_parse_html5),
        ("parse_libxml", t_parse_libxml),
        ("text_content", t_text_content),
        ("descendants_or_self", t_descendants),
        ("attr_scan", t_attr_scan),
        ("element_path_batch", t_elem_path),
        ("outer_html", t_outer_html),
        ("full_pipeline_html5", t_full_html5),
        ("full_pipeline_libxml", t_full_libxml),
    ];

    println!(
        "{:<22} {:>10} {:>10} {:>12}",
        "Benchmark", "Min µs", "Median µs", "Throughput"
    );
    println!("{:-<57}", "");
    for (name, (min_us, med_us)) in rows {
        let mb_s = mb / (min_us / 1_000_000.0);
        println!(
            "{:<22} {:>10.1} {:>10.1} {:>9.1} MB/s",
            name, min_us, med_us, mb_s
        );
    }
}
