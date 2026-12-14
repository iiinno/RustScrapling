//! Focused microbenchmark for `rustscrapling-select` (CSS, XPath, translator,
//! text_search, text_handler, public_selector).
//! Uses the same 2000-product synthetic page as `bench_appendix`.

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_select::css;
use rustscrapling_select::public_selector::{RegexOptions, RegexPattern, Selector};
use rustscrapling_select::text_handler::{ReOpts, TextHandler};
use rustscrapling_select::text_search::{
    find_by_regex, find_by_text, FindByRegexOpts, FindByTextOpts,
};
use rustscrapling_select::translator::css_to_xpath;
use rustscrapling_select::xpath;
use std::hint::black_box;
use std::time::Instant;

fn appendix_page() -> String {
    let mut items = String::new();
    for i in 0..2000 {
        items.push_str(&format!(
            "<div class=\"product p{}\" data-id=\"{}\"><h3 class=\"title\"><a href=\"/p/{}\">Product number {} name</a></h3><span class=\"price\">${}.99</span><p class=\"desc\">Description text for item {} lorem ipsum</p></div>",
            i % 7, i, i, i, i, i
        ));
    }
    format!("<html><body><div id='list'>{}</div></body></html>", items)
}

fn bench_us(label: &str, iters: usize, mut f: impl FnMut()) {
    // Warm up
    for _ in 0..3 {
        f();
    }
    let mut best_us = f64::MAX;
    for _ in 0..5 {
        let start = Instant::now();
        for _ in 0..iters {
            f();
        }
        let elapsed_us = start.elapsed().as_secs_f64() * 1_000_000.0 / (iters as f64);
        best_us = best_us.min(elapsed_us);
    }
    println!("{:<46} {:9.2} us/op", label, best_us);
}

fn main() {
    let page = appendix_page();
    let dom = parse_html(&page, &Html5Options::default()).unwrap();
    let sel = Selector::new(&dom, dom.root).unwrap();

    println!("=== CSS Engine (2000 products, ~14000 nodes) ===");
    bench_us("css('#list')", 50, || {
        let r = css::css(&dom, dom.root, "#list").unwrap();
        assert_eq!(r.len(), 1);
        black_box(r);
    });
    bench_us("css('.price')", 50, || {
        let r = css::css(&dom, dom.root, ".price").unwrap();
        assert_eq!(r.len(), 2000);
        black_box(r);
    });
    bench_us("css('.price::text')", 50, || {
        let r = css::css(&dom, dom.root, ".price::text").unwrap();
        assert_eq!(r.len(), 2000);
        black_box(r);
    });
    bench_us("css('span')", 50, || {
        let r = css::css(&dom, dom.root, "span").unwrap();
        assert_eq!(r.len(), 2000);
        black_box(r);
    });
    bench_us("css('span.price')", 50, || {
        let r = css::css(&dom, dom.root, "span.price").unwrap();
        assert_eq!(r.len(), 2000);
        black_box(r);
    });
    bench_us("css('[data-id]')", 50, || {
        let r = css::css(&dom, dom.root, "[data-id]").unwrap();
        assert_eq!(r.len(), 2000);
        black_box(r);
    });
    bench_us("css(\"[data-id='1500']\")", 50, || {
        let r = css::css(&dom, dom.root, "[data-id='1500']").unwrap();
        assert_eq!(r.len(), 1);
        black_box(r);
    });
    bench_us("css('div.product > h3.title > a::attr(href)')", 25, || {
        let r = css::css(&dom, dom.root, "div.product > h3.title > a::attr(href)").unwrap();
        assert_eq!(r.len(), 2000);
        black_box(r);
    });

    println!("\n=== XPath Engine (2000 products) ===");
    bench_us("xpath //span[@class='price']", 25, || {
        let r = xpath::xpath(&dom, dom.root, "//span[@class='price']", &[]).unwrap();
        assert_eq!(r.len(), 2000);
        black_box(r);
    });
    bench_us("xpath //div[@id='list']", 25, || {
        let r = xpath::xpath(&dom, dom.root, "//div[@id='list']", &[]).unwrap();
        assert_eq!(r.len(), 1);
        black_box(r);
    });
    bench_us("xpath //span[@class='price']/text()", 25, || {
        let r = xpath::xpath(&dom, dom.root, "//span[@class='price']/text()", &[]).unwrap();
        assert_eq!(r.len(), 2000);
        black_box(r);
    });
    bench_us("xpath //div[@data-id='1500']//a/@href", 25, || {
        let r = xpath::xpath(&dom, dom.root, "//div[@data-id='1500']//a/@href", &[]).unwrap();
        assert_eq!(r.len(), 1);
        black_box(r);
    });
    bench_us("xpath //div[contains(@class, 'p3')]//h3/a", 25, || {
        let r = xpath::xpath(&dom, dom.root, "//div[contains(@class, 'p3')]//h3/a", &[]).unwrap();
        assert_eq!(r.len(), 286);
        black_box(r);
    });

    println!("\n=== Translator (css_to_xpath) ===");
    bench_us("css_to_xpath complex selector", 5000, || {
        let r = css_to_xpath("div.product > h3.title > a::attr(href)").unwrap();
        black_box(r);
    });

    println!("\n=== Text Search ===");
    bench_us("find_by_text (ci, exact, first)", 25, || {
        let r = find_by_text(
            &dom,
            dom.root,
            "product number 1500 name",
            FindByTextOpts::default(),
        );
        assert_eq!(r.len(), 1);
        black_box(r);
    });
    bench_us("find_by_text (ci, partial, all)", 10, || {
        let r = find_by_text(
            &dom,
            dom.root,
            "product number 150",
            FindByTextOpts {
                first_match: false,
                partial: true,
                case_sensitive: false,
                clean_match: true,
            },
        );
        assert_eq!(r.len(), 11);
        black_box(r);
    });
    bench_us("find_by_regex (ci, first)", 25, || {
        let r = find_by_regex(&dom, dom.root, r"^\$1500\.99$", FindByRegexOpts::default()).unwrap();
        assert_eq!(r.len(), 1);
        black_box(r);
    });

    println!("\n=== TextHandler & Selector::re ===");
    let th = TextHandler::new("  Price:   $1,234.99 &amp; free shipping \t\n ");
    bench_us("TextHandler::clean(true)", 20000, || {
        let r = th.clean(true);
        black_box(r);
    });
    bench_us("TextHandler::re (cached pattern)", 1000, || {
        let r = th.re(r"\$([0-9,]+\.\d+)", ReOpts::default()).unwrap();
        assert_eq!(r.len(), 1);
        black_box(r);
    });
    bench_us("TextHandler::re_check", 1000, || {
        let r = th.re_check(r"\$([0-9,]+\.\d+)", ReOpts::default()).unwrap();
        assert!(r);
        black_box(r);
    });
    let prices = sel.css(".price").unwrap();
    bench_us("Selector::re x 200 (uncompiled pattern)", 10, || {
        let mut count = 0;
        for p in prices.iter().take(200) {
            let m = p
                .re(RegexPattern::Text(r"\$(\d+)\.99"), RegexOptions::default())
                .unwrap();
            count += m.len();
        }
        assert_eq!(count, 200);
        black_box(count);
    });
}
