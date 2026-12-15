use std::hint::black_box;
use std::time::Instant;

use rustscrapling_http::{
    builtin_api_pacing_profile, detect_alternate_markdown_href, parse_agent_markdown,
    parse_content_signals_from_headers, parse_content_signals_from_robots_txt,
    validate_signature_agent, WebBotAuthParams,
};

fn bench<F: FnMut()>(name: &str, iters: u64, mut f: F) {
    // Warmup
    for _ in 0..(iters / 20).max(100) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let ns_per_op = elapsed.as_nanos() as f64 / iters as f64;
    let mops = (iters as f64 / elapsed.as_secs_f64()) / 1_000_000.0;
    println!(
        "{name:<48} {:>9.1} ns/op  ({:>6.2} M ops/s, {iters} iters)",
        ns_per_op, mops
    );
}

fn main() {
    let md_raw = concat!(
        "---\n",
        "title: RustScrapling 2026 Standards\n",
        "url: https://docs.example.com/guide\n",
        "---\n",
        "# RustScrapling\n\n",
        "Native Markdown content negotiation avoids HTML-to-Markdown overhead.\n\n",
        "## Features\n- Tier 0.5 Primary-Source APIs\n- Zero-alloc Content Signals\n\n",
        "```json\n",
        "{\"@context\":\"https://schema.org\",\"@type\":\"TechArticle\",\"headline\":\"RustScrapling\"}\n",
        "```\n"
    );
    let md_headers = vec![
        (
            "Content-Type".to_owned(),
            "text/markdown; charset=utf-8".to_owned(),
        ),
        ("x-markdown-tokens".to_owned(), "256".to_owned()),
    ];

    let html_head = concat!(
        "<!doctype html><html lang=\"en\"><head>",
        "<meta charset=\"utf-8\">",
        "<title>Docs</title>",
        "<link rel=\"stylesheet\" href=\"/assets/app.css\">",
        "<link rel=\"alternate\" type=\"application/rss+xml\" href=\"/feed.xml\">",
        "<link rel=\"alternate\" type=\"text/markdown; charset=utf-8\" href=\"/docs/guide.md\">",
        "</head><body><main><h1>Docs</h1></main></body></html>"
    );

    let signal_headers = vec![
        (
            "Content-Signal".to_owned(),
            "ai-train=no, search=yes, ai-input=yes".to_owned(),
        ),
        (
            "Content-Usage".to_owned(),
            "bots=y, train-ai=n, search=y".to_owned(),
        ),
    ];

    let robots_txt = concat!(
        "User-agent: *\n",
        "Disallow: /admin/\n",
        "Content-Signal: ai-train=no, search=yes, ai-input=no\n",
        "Content-Usage: train-ai=n\n\n",
        "User-agent: RustScrapling\n",
        "Content-Signal: ai-train=no, search=yes, ai-input=yes\n"
    );

    let wba_params = WebBotAuthParams::new(
        "poqkLGiymh_W0uP6PZFw-dSqlMDLovES6_2lk7b5s2E",
        "https://bot.rustscrapling.dev",
        "api.example.org",
        1_765_800_000,
        1_765_800_300,
    );

    println!("=== L7-02 HTTP Standards Micro-Benchmarks (--release) ===");
    bench(
        "parse_agent_markdown (FM + body + JSON-LD)",
        200_000,
        || {
            let doc = parse_agent_markdown(black_box(md_raw), black_box(&md_headers));
            black_box(doc);
        },
    );
    bench(
        "detect_alternate_markdown_href (<head> scan)",
        200_000,
        || {
            let href = detect_alternate_markdown_href(black_box(html_head));
            black_box(href);
        },
    );
    bench("parse_content_signals_from_headers", 500_000, || {
        let sig = parse_content_signals_from_headers(black_box(&signal_headers));
        black_box(sig);
    });
    bench("parse_content_signals_from_robots_txt", 200_000, || {
        let sig = parse_content_signals_from_robots_txt(
            black_box(robots_txt),
            black_box("RustScrapling/1.0"),
        );
        black_box(sig);
    });
    bench("validate_signature_agent (RFC 8941)", 500_000, || {
        let agent = validate_signature_agent(black_box("\"https://bot.rustscrapling.dev\""));
        black_box(agent).ok();
    });
    bench(
        "web_bot_auth sign_with_ed25519 (base+headers)",
        100_000,
        || {
            let signed = wba_params.sign_with_ed25519(|_base| Ok([0x42u8; 64]));
            black_box(signed).ok();
        },
    );
    bench(
        "builtin_api_pacing_profile (Tier 0.5 lookup)",
        500_000,
        || {
            let p = builtin_api_pacing_profile(black_box("api.crossref.org"));
            black_box(p);
        },
    );
}
