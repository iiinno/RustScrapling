//! Deterministic hot-path benchmark for `rustscrapling-browser`:
//!   (a) `net_guard` URL/domain filtering across 10,000 realistic requests with
//!       `block_ads=true` + custom blocked domains, plus `SmartResourceFilter`
//!       and `NetGuard::check`.
//!   (b) `pre_extract` candidate selection + 300KB SPA tab-harvest HTML processing.
//!   (c) `nav_ready` stability evaluation & probe parsing.
//!
//! Run with:
//!   ./scripts/cargo-safe run --release -p rustscrapling-browser --example bench_browser_hotpath

use std::hint::black_box;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use rustscrapling_browser::bench_support::{
    format_init_script_command, format_isolated_eval_command,
};
use rustscrapling_browser::nav_ready::{
    parse_nav_probe, NavProbe, NavReadinessTracker, PostCommitReadiness,
};
use rustscrapling_browser::pre_extract::{
    build_tab_harvest_html, select_consent_action, select_expand_candidate_for_mode,
    select_unfold_accordion_candidate, select_unfold_tabs, AccordionCandidate, ConsentCandidate,
    ExpandCandidate, HarvestedTab, TabCandidate,
};
use rustscrapling_browser::{
    chrome_launch_args, upstream_launch_args, DestinationResolver, GuardResolving, InitScript,
    LaunchOptions, NetGuard, SmartResourceFilter,
};
use serde_json::json;
use std::path::Path;

struct StaticPublicResolver;

impl DestinationResolver for StaticPublicResolver {
    fn resolve(&self, _host: &str, port: u16) -> GuardResolving {
        Box::pin(async move {
            Ok(vec![SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
                port,
            )])
        })
    }
}

fn build_realistic_urls() -> Vec<(&'static str, Option<&'static str>)> {
    const TEMPLATES: &[(&str, Option<&str>)] = &[
        ("https://www.example.com/articles/rust-performance-2026", Some("Document")),
        ("https://cdn.redditstatic.com/desktop2x/runtime~Reddit.js", Some("Script")),
        ("https://api.github.com/repos/rust-lang/rust/issues?per_page=50", Some("Fetch")),
        ("https://images.unsplash.com/photo-1518770660439?auto=format&w=1200", Some("Image")),
        ("https://fonts.gstatic.com/s/inter/v13/UcCO3FwrK3iLTeHuS_fvQtMwCp50KnMw2boKoduKmMEVuLyfAZ9hiA.woff2", Some("Font")),
        ("https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js", Some("Script")),
        ("https://ad.doubleclick.net/ddm/trackimp/N12345.site/B67890", Some("Image")),
        ("https://PIXEL.ADS.TABOOLA.COM/t.gif?id=999", Some("Image")),
        ("https://a.b.c.33across.com/sync?pid=42", Some("Fetch")),
        ("https://sub.aa-metrics.trip-ai.jp/collect?v=2", Some("XHR")),
        ("https://www.google-analytics.com/g/collect?v=2&tid=G-12345", Some("Fetch")),
        ("https://telemetry.corp-internal.example/v1/ping", Some("Ping")),
        ("https://ads.custom-tracker.test/beacon.js", Some("Script")),
        ("https://metrics.my-blocked-analytics.io/v2/events", Some("XHR")),
        ("https://challenges.cloudflare.com/turnstile/v0/api.js", Some("Script")),
        ("https://protected.example/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1", Some("Script")),
        ("https://news.ycombinator.com/item?id=42000001", Some("Document")),
        ("https://static.cloudflareinsights.com/beacon.min.js", Some("Script")),
        ("https://cdn.jsdelivr.net/npm/chart.js@4.4.0/dist/chart.umd.min.js", Some("Script")),
        ("https://Sub.Docs.Rs/tokio/latest/tokio/index.html", Some("Document")),
    ];

    let mut urls = Vec::with_capacity(10_000);
    for i in 0..10_000 {
        urls.push(TEMPLATES[i % TEMPLATES.len()]);
    }
    urls
}

struct SpaFixture {
    consent: Vec<ConsentCandidate>,
    expand: Vec<ExpandCandidate>,
    accordions: Vec<AccordionCandidate>,
    tabs: Vec<TabCandidate>,
    harvested: Vec<HarvestedTab>,
}

fn build_spa_300kb_fixture() -> SpaFixture {
    let mut consent = Vec::with_capacity(120);
    for i in 0..118 {
        consent.push(ConsentCandidate {
            index: i,
            cmp: "generic".into(),
            selector: format!("div.banner > button.choice-{i}"),
            tag: "BUTTON".into(),
            text: format!("  Accept   All   Cookies  #{i} "),
            id: format!("cookie-accept-btn-{i}"),
            classes: "btn primary accept-all".into(),
            is_fixed_overlay: false,
            is_clickable_control: true,
        });
    }
    consent.push(ConsentCandidate {
        index: 118,
        cmp: "onetrust".into(),
        selector: "#onetrust-reject-all-handler".into(),
        tag: "button".into(),
        text: "  Reject   Non-Essential  ".into(),
        id: "onetrust-reject-all-handler".into(),
        classes: "ot-btn reject".into(),
        is_fixed_overlay: false,
        is_clickable_control: true,
    });
    consent.push(ConsentCandidate {
        index: 119,
        cmp: "generic".into(),
        selector: "div#consent-modal".into(),
        tag: "div".into(),
        text: "Cookie settings".into(),
        id: "consent-modal".into(),
        classes: "modal fixed-overlay".into(),
        is_fixed_overlay: true,
        is_clickable_control: false,
    });

    let mut expand = Vec::with_capacity(120);
    for i in 0..119 {
        expand.push(ExpandCandidate {
            index: i,
            selector: format!("form.search button.item-{i}"),
            tag: if i % 2 == 0 {
                "A".into()
            } else {
                "BUTTON".into()
            },
            button_type: if i % 3 == 0 {
                "submit".into()
            } else {
                "button".into()
            },
            text: if i % 4 == 0 {
                "Sign in to read more".into()
            } else {
                format!("  View   item   details  {i} ")
            },
            href: Some(format!("https://external.example/checkout/{i}")),
            resolved_href: Some(format!("https://external.example/checkout/{i}")),
            target_attr: if i % 5 == 0 {
                "_blank".into()
            } else {
                String::new()
            },
            in_form: i % 3 == 0,
            has_form_action: false,
            mutating_method: String::new(),
            onclick: if i % 7 == 0 {
                "window.fetch('/api/buy')".into()
            } else {
                "toggleRow()".into()
            },
            id: format!("row-btn-{i}"),
            classes: "card-action secondary".into(),
            disabled: false,
            from_playbook: false,
        });
    }
    expand.push(ExpandCandidate {
        index: 119,
        selector: "article.main button.read-more".into(),
        tag: "BUTTON".into(),
        button_type: "button".into(),
        text: "  Read   more  ".into(),
        href: None,
        resolved_href: None,
        target_attr: String::new(),
        in_form: false,
        has_form_action: false,
        mutating_method: String::new(),
        onclick: "expandArticle()".into(),
        id: "article-expand".into(),
        classes: "prose-expand-btn".into(),
        disabled: false,
        from_playbook: false,
    });

    let mut accordions = Vec::with_capacity(120);
    for i in 0..119 {
        accordions.push(AccordionCandidate {
            index: i,
            selector: format!("nav.sidebar button.menu-{i}"),
            tag: "BUTTON".into(),
            role: "button".into(),
            button_type: "button".into(),
            text: format!("  Checkout   Section  {i} "),
            aria_expanded: "false".into(),
            aria_haspopup: if i % 2 == 0 {
                "menu".into()
            } else {
                String::new()
            },
            href: None,
            resolved_href: None,
            target_attr: String::new(),
            in_form: false,
            has_form_action: false,
            mutating_method: String::new(),
            onclick: String::new(),
            id: format!("acc-{i}"),
            classes: "nav-toggle".into(),
            disabled: false,
            in_chrome_landmark: i % 3 == 0,
        });
    }
    accordions.push(AccordionCandidate {
        index: 119,
        selector: "section.faq button.q-119".into(),
        tag: "button".into(),
        role: "button".into(),
        button_type: "button".into(),
        text: "  How does payload compression work? ".into(),
        aria_expanded: "false".into(),
        aria_haspopup: String::new(),
        href: None,
        resolved_href: None,
        target_attr: String::new(),
        in_form: false,
        has_form_action: false,
        mutating_method: String::new(),
        onclick: "toggleFaq(119)".into(),
        id: "faq-119".into(),
        classes: "faq-question".into(),
        disabled: false,
        in_chrome_landmark: false,
    });

    let mut tabs = Vec::with_capacity(60);
    for i in 0..60 {
        tabs.push(TabCandidate {
            index: i,
            group_id: i / 10,
            selector: format!("div.tablist button#tab-{i}"),
            label: format!("  API   Spec   &   Examples  #{i} "),
            tag: "button".into(),
            button_type: "button".into(),
            aria_selected: if i % 10 == 0 {
                "true".into()
            } else {
                "false".into()
            },
            aria_controls: format!("panel-{i}"),
            href: None,
            resolved_href: None,
            target_attr: String::new(),
            in_form: false,
            has_form_action: false,
            mutating_method: String::new(),
            onclick: "selectTab()".into(),
            id: format!("tab-{i}"),
            classes: "docs-tab".into(),
            disabled: false,
        });
    }

    // Build a 300KB SPA snapshot split across 12 harvested tabs (~25KB each).
    let chunk = "<article class=\"spa-card\" data-hydrated=\"true\"><h4>Benchmark Section &amp; Metrics</h4><p>RustScrapling browser tier extracts structured prose from modern single-page applications without redundant heap allocations or layout thrashing.</p><ul><li>Latency p50: 1.2ms</li><li>Latency p99: 4.8ms</li><li>Memory overhead: bounded</li></ul></article>\n";
    let repeats_per_tab = (25 * 1024) / chunk.len() + 1;
    let mut tab_html = String::with_capacity(repeats_per_tab * chunk.len());
    for _ in 0..repeats_per_tab {
        tab_html.push_str(chunk);
    }
    let harvested: Vec<HarvestedTab> = (0..12)
        .map(|i| HarvestedTab {
            label: format!("Tab <{i}> & \"Overview\""),
            html: tab_html.clone(),
        })
        .collect();

    SpaFixture {
        consent,
        expand,
        accordions,
        tabs,
        harvested,
    }
}

fn build_nav_probe_payloads() -> Vec<serde_json::Value> {
    vec![
        json!({"result": {"type": "object", "value": {"href": "https://www.reddit.com/r/rust/?js_challenge=1", "state": "loading", "title": "Just a moment...", "len": 600.0}}}),
        json!({"result": {"type": "object", "value": {"href": "https://www.reddit.com/r/rust/", "state": "loading", "title": "r/rust", "len": 450.0}}}),
        json!({"result": {"type": "object", "value": {"href": "https://www.reddit.com/r/rust/", "state": "loading", "title": "r/rust", "len": 1350.0}}}),
        json!({"result": {"type": "object", "value": {"href": "https://www.reddit.com/r/rust/", "state": "loading", "title": "r/rust", "len": 1680.0}}}),
        json!({"result": {"type": "object", "value": {"href": "https://www.reddit.com/r/rust/", "state": "loading", "title": "r/rust", "len": 2150.0}}}),
        json!({"result": {"type": "object", "value": {"href": "https://www.reddit.com/r/rust/", "state": "interactive", "title": "r/rust", "len": 2160.0}}}),
        json!({"result": {"type": "object", "value": {"href": "https://www.reddit.com/r/rust/", "state": "interactive", "title": "r/rust", "len": 2165.0}}}),
        json!({"result": {"type": "object", "value": {"href": "https://www.reddit.com/r/rust/", "state": "complete", "title": "r/rust", "len": 2200.0}}}),
    ]
}

#[tokio::main]
async fn main() {
    let urls = build_realistic_urls();
    let custom_blocked = vec![
        "corp-internal.example".to_owned(),
        "custom-tracker.test".to_owned(),
        "my-blocked-analytics.io".to_owned(),
    ];

    // --- (a1) NetGuard O(1) URL/domain filtering across 10,000 requests (block_ads=true + custom) ---
    let guard_filter = NetGuard::new(Arc::new(|ip: IpAddr| ip.is_loopback()))
        .with_block_ads(true)
        .with_blocked_domains(&custom_blocked);
    // Warm the lazy AD_DOMAIN_SET once (mirroring BEFORE's resolve_blocked_domains setup).
    let _ = guard_filter.is_url_blocked("https://doubleclick.net/");
    let t0 = Instant::now();
    let mut blocked_count = 0usize;
    for &(url_str, _) in &urls {
        if guard_filter.is_url_blocked(black_box(url_str)) {
            blocked_count += 1;
        }
    }
    let a1_elapsed = t0.elapsed();
    assert_eq!(
        blocked_count, 5000,
        "O(1) filter must match exact blocked count"
    );

    // --- (a2) SmartResourceFilter::fast_fetch().should_block across 10,000 requests ---
    let filter = SmartResourceFilter::fast_fetch();
    let t0 = Instant::now();
    let mut filter_blocked = 0usize;
    for &(url_str, rtype) in &urls {
        if filter.should_block(black_box(url_str), black_box(rtype)) {
            filter_blocked += 1;
        }
    }
    let a2_elapsed = t0.elapsed();

    // --- (a3) NetGuard::check across 10,000 host checks ---
    let allowed: Vec<String> = (0..32)
        .map(|i| format!("allowed-{i}.internal.test"))
        .collect();
    let guard = NetGuard::new(Arc::new(|ip: IpAddr| ip.is_loopback()))
        .with_resolver(Arc::new(StaticPublicResolver))
        .with_allowed_hosts(allowed);
    let hosts: Vec<&str> = urls
        .iter()
        .map(|(u, _)| {
            let rest = u.split_once("://").unwrap().1;
            rest.split('/').next().unwrap()
        })
        .collect();
    let t0 = Instant::now();
    let mut ok_count = 0usize;
    for &h in &hosts {
        if guard.check(black_box(h), 443).await.is_ok() {
            ok_count += 1;
        }
    }
    let a3_elapsed = t0.elapsed();

    // --- (b) pre_extract candidate selection + 300KB SPA HTML processing ---
    let SpaFixture {
        consent,
        expand,
        accordions,
        tabs,
        harvested,
    } = build_spa_300kb_fixture();
    let total_spa_bytes: usize = harvested.iter().map(|t| t.html.len()).sum();
    let page_url = "https://app.example.com/dashboard/metrics";
    let pre_iters = 200usize;
    let t0 = Instant::now();
    let mut pre_checksum = 0usize;
    for _ in 0..pre_iters {
        if let Some(d) = select_consent_action(black_box(&consent)) {
            pre_checksum += format!("{d:?}").len();
        }
        if let Some(d) = select_expand_candidate_for_mode(black_box(&expand), page_url, true) {
            pre_checksum += d.index;
        }
        if let Some(d) = select_unfold_accordion_candidate(black_box(&accordions), page_url) {
            pre_checksum += d.index;
        }
        let selected_tabs = select_unfold_tabs(black_box(&tabs), page_url, 20);
        pre_checksum += selected_tabs.len();
        let html = build_tab_harvest_html(black_box(&harvested));
        pre_checksum += html.len();
    }
    let b_elapsed = t0.elapsed();

    // --- (c) nav_ready stability evaluation (100,000 sequences = 800,000 probes) ---
    let payloads = build_nav_probe_payloads();
    let probes: Vec<NavProbe> = payloads.iter().filter_map(parse_nav_probe).collect();
    let target_url = "https://www.reddit.com/r/rust/";
    let prior_url = Some("https://www.reddit.com/r/programming/");
    let nav_iters = 100_000usize;
    let t0 = Instant::now();
    let mut ready_count = 0usize;
    for _ in 0..nav_iters {
        let mut tracker = NavReadinessTracker::default();
        for p in &probes {
            if tracker.observe_pending(black_box(p), target_url, prior_url, 4) {
                ready_count += 1;
            }
        }
        tracker.reset();
        for p in &probes {
            if tracker.observe_post_commit(black_box(p), target_url, prior_url, 4)
                != PostCommitReadiness::NotReady
            {
                ready_count += 1;
            }
        }
    }
    let c_elapsed = t0.elapsed();

    println!("=== bench_browser_hotpath (release) ===");
    println!(
        "(a1) URL/domain filter (10,000 reqs, block_ads+custom): {:>8.3} ms  (blocked={blocked_count})",
        a1_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(a2) SmartResourceFilter::should_block (10,000 reqs):   {:>8.3} ms  (blocked={filter_blocked})",
        a2_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(a3) NetGuard::check (10,000 reqs):                     {:>8.3} ms  (ok={ok_count})",
        a3_elapsed.as_secs_f64() * 1e3
    );
    println!(
        "(b)  pre_extract ({pre_iters}x, {}KB SPA + 420 candidates): {:>8.3} ms  ({:.3} us/iter, checksum={pre_checksum})",
        total_spa_bytes / 1024,
        b_elapsed.as_secs_f64() * 1e3,
        b_elapsed.as_secs_f64() * 1e6 / pre_iters as f64
    );
    // --- (d1) Chrome launch flag assembly + feature switch merging (10,000 calls) ---
    let mut launch_opts = LaunchOptions::new("/usr/bin/chromium");
    launch_opts.extra_args = upstream_launch_args(true);
    let profile_path = Path::new("/tmp/rustscrapling-bench-profile");
    let launch_iters = 10_000usize;
    let t0 = Instant::now();
    let mut launch_checksum = 0usize;
    for _ in 0..launch_iters {
        let args = chrome_launch_args(black_box(&launch_opts), black_box(profile_path));
        launch_checksum += args.len();
    }
    let d1_elapsed = t0.elapsed();

    // --- (d2) Fast-path InitScript + Isolated World CDP JSON framing (10,000 calls) ---
    let stealth_js = format!(
        "(() => {{ Object.defineProperty(navigator, 'webdriver', {{ get: () => undefined }}); /* {} */ }})();",
        "x".repeat(4096)
    );
    let init_script = InitScript::from_source(stealth_js);
    let cdp_iters = 10_000usize;
    let t0 = Instant::now();
    let mut cdp_bytes = 0usize;
    for i in 0..cdp_iters {
        let f1 = format_init_script_command(
            black_box(i as u64 + 1),
            black_box(&init_script),
            black_box(Some("S1")),
        );
        let f2 = format_isolated_eval_command(
            black_box(i as u64 + 2),
            black_box("document.readyState"),
            black_box(7),
            black_box(Some("S1")),
        );
        cdp_bytes += f1.len() + f2.len();
    }
    let d2_elapsed = t0.elapsed();

    println!(
        "(c)  nav_ready ({nav_iters}x, {} probes):             {:>8.3} ms  ({:.1} ns/probe, ready={ready_count})",
        nav_iters * probes.len() * 2,
        c_elapsed.as_secs_f64() * 1e3,
        c_elapsed.as_secs_f64() * 1e9 / (nav_iters * probes.len() * 2) as f64
    );
    println!(
        "(d1) chrome_launch_args + merge ({launch_iters} calls):    {:>8.3} ms  ({:.2} us/call, chk={launch_checksum})",
        d1_elapsed.as_secs_f64() * 1e3,
        d1_elapsed.as_secs_f64() * 1e6 / launch_iters as f64
    );
    println!(
        "(d2) CDP init_script+isolated framing ({cdp_iters}x2): {:>8.3} ms  ({:.2} us/pair, bytes={cdp_bytes})",
        d2_elapsed.as_secs_f64() * 1e3,
        d2_elapsed.as_secs_f64() * 1e6 / cdp_iters as f64
    );
}
