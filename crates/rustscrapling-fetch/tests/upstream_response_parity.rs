//! Ports of the upstream `Response`/`Selector` tests
//! (`tests/parser/test_general.py`, `tests/parser/test_ancestor_navigation.py`
//! and `tests/fetchers/test_response_handling.py` at 95cf9019) against
//! `rustscrapling_fetch::response::Response`, which is upstream's `Response`
//! subclass of `Selector`.

use regex::Regex;
use rustscrapling_adaptive::element_to_dict;
use rustscrapling_fetch::response::{
    AllTextOptions, RegexOptions, RelocateTarget, Response, ResponseError, ResponseInit, Selected,
    SimilarOptions,
};
use rustscrapling_http::fetcher::ParserConfig;
use rustscrapling_http::{Fetcher as HttpFetcher, HttpResponse, RequestArgs};
use rustscrapling_select::public_selector::{
    FindFilter, PublicSelectorError, RawBody, Selector as PublicSelector,
};
use rustscrapling_select::text_search::{FindByRegexOpts, FindByTextOpts};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The page fixture of upstream `tests/parser/test_general.py`.
const PAGE: &str = r##"
    <html>
    <head>
        <title>Complex Web Page</title>
        <style>
            .hidden { display: none; }
        </style>
    </head>
    <body>
        <header>
            <nav>
                <ul>
                    <li><a href="#home">Home</a></li>
                    <li><a href="#about">About</a></li>
                    <li><a href="#contact">Contact</a></li>
                </ul>
            </nav>
        </header>
        <main>
            <section id="products" schema='{"jsonable": "data"}'>
                <h2>Products</h2>
                <div class="product-list">
                    <article class="product" data-id="1">
                        <h3>Product 1</h3>
                        <p class="description">This is product 1</p>
                        <span class="price">$10.99</span>
                        <div class="hidden stock">In stock: 5</div>
                    </article>
                    <article class="product" data-id="2">
                        <h3>Product 2</h3>
                        <p class="description">This is product 2</p>
                        <span class="price">$20.99</span>
                        <div class="hidden stock">In stock: 3</div>
                    </article>
                    <article class="product" data-id="3">
                        <h3>Product 3</h3>
                        <p class="description">This is product 3</p>
                        <span class="price">$15.99</span>
                        <div class="hidden stock">Out of stock</div>
                    </article>
                </div>
            </section>
            <section id="reviews">
                <h2>Customer Reviews</h2>
                <div class="review-list">
                    <div class="review" data-rating="5">
                        <p class="review-text">Great product!</p>
                        <span class="reviewer">John Doe</span>
                    </div>
                    <div class="review" data-rating="4">
                        <p class="review-text">Good value for money.</p>
                        <span class="reviewer">Jane Smith</span>
                    </div>
                </div>
            </section>
        </main>
        <footer>
            <p>&copy; 2024 Our Company</p>
        </footer>
        <script id="page-data" type="application/json">
            {"lastUpdated": "2024-09-22T10:30:00Z", "totalProducts": 3}
        </script>
    </body>
    </html>
"##;

/// The nested page fixture of upstream `tests/parser/test_ancestor_navigation.py`.
const NESTED: &str = r#"
    <html><body>
        <div id="level1">
            <section id="level2" class="wrapper">
                <article id="level3" class="card">
                    <p id="level4"><span id="target">deep text</span></p>
                </article>
            </section>
        </div>
    </body></html>
"#;

fn page() -> Response {
    Response::new(ResponseInit::new(
        "https://example.com",
        PAGE.as_bytes(),
        200,
        "OK",
    ))
    .unwrap()
}

fn element(items: &[Selected], index: usize) -> &Response {
    items[index].element().expect("an element result")
}

async fn server<F>(respond: F) -> String
where
    F: Fn(&[u8]) -> Vec<u8> + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let respond = Arc::new(respond);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let respond = respond.clone();
            tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(read) = socket.read(&mut chunk).await {
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&chunk[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = socket.write_all(&respond(&request)).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    format!("http://{address}")
}

fn reply(body: &[u8], extra: &str) -> Vec<u8> {
    let mut bytes = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    )
    .into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

#[test]
fn selector_view_carries_the_raw_response_bytes() {
    // Upstream keeps the fetched `content` on `Response._raw_body`
    // (`engines/toolbelt/convertor.py`), so the `Selector` view of a response
    // reports bytes, including a payload that is not valid UTF-8.
    let response = Response::new(ResponseInit::new(
        "https://example.com/api",
        b"{\"ok\": true}",
        200,
        "OK",
    ))
    .unwrap();
    assert_eq!(response.body(), b"{\"ok\": true}");
    let selector = response.selector().expect("selector view");
    assert_eq!(selector.body(), RawBody::Bytes(b"{\"ok\": true}"));
    assert_eq!(selector.json().expect("JSON body")["ok"], Value::Bool(true));

    let binary = Response::new(ResponseInit::new(
        "https://example.com/binary",
        b"\xff\xferaw",
        200,
        "OK",
    ))
    .unwrap();
    let selector = binary.selector().expect("selector view");
    assert_eq!(selector.body(), RawBody::Bytes(b"\xff\xferaw"));
    assert!(matches!(
        selector.json(),
        Err(PublicSelectorError::Decode(_))
    ));
}

#[test]
fn response_init_keeps_the_request_method_and_metadata() {
    // tests/fetchers/test_response_handling.py::test_response_keeps_request_method
    let response = Response::new(ResponseInit::new(
        "https://example.com",
        b"saved",
        200,
        "OK",
    ))
    .unwrap();
    assert_eq!(response.method, "GET");
    assert_eq!(response.status, 200);
    assert_eq!(response.reason, "OK");
    assert_eq!(response.url, "https://example.com");
    assert_eq!(response.body(), b"saved");
    assert_eq!(response.encoding, "utf-8");
    assert!(response.cookies.is_empty());
    assert!(response.headers.is_empty());
    assert!(response.request_headers.is_empty());
    assert!(response.history.is_empty());
    assert!(response.meta.is_empty());

    let mut init = ResponseInit::new("https://example.com", b"saved", 200, "OK");
    init.method = "POST";
    assert_eq!(Response::new(init).unwrap().method, "POST");
}

#[test]
fn css_and_xpath_match_the_selector_engine() {
    let page = page();
    let products = page
        .css("main #products .product-list article.product")
        .unwrap();
    assert_eq!(products.len(), 3);
    assert_eq!(element(&products, 0).attribute("data-id"), Some("1"));

    let first_heading = element(&products, 0).css("h3").unwrap();
    assert_eq!(element(&first_heading, 0).text(), "Product 1");

    // ::text returns the string, as Scrapling's text pseudo-elements do.
    let stock = page.css(".stock::text").unwrap();
    assert_eq!(stock[0].as_text(), Some("In stock: 5"));

    let reviews = page
        .xpath(r#"//section[@id="reviews"]//div[contains(@class, "review") and @data-rating >= 4]"#)
        .unwrap();
    assert_eq!(reviews.len(), 2);

    let expensive = page
        .xpath(
            r#"//article[contains(@class, "product")][number(translate(substring-after(.//span[@class="price"], "$"), ",", "")) > 15]"#,
        )
        .unwrap();
    assert_eq!(expensive.len(), 2);
}

#[test]
fn text_and_regex_search_match_upstream() {
    let page = page();
    // test_regex_multiple_matches / test_regex_first_match
    let all = page
        .find_by_regex(
            r"In stock: \d+",
            FindByRegexOpts {
                first_match: false,
                case_sensitive: true,
                clean_match: true,
            },
        )
        .unwrap();
    assert_eq!(all.len(), 2);
    let first = page
        .find_by_regex(
            r"In stock: \d+",
            FindByRegexOpts {
                first_match: true,
                case_sensitive: true,
                clean_match: true,
            },
        )
        .unwrap();
    assert_eq!(first[0].text(), "In stock: 5");

    // test_partial_text_match / test_exact_text_match
    let partial = page.find_by_text(
        "In stock:",
        FindByTextOpts {
            first_match: false,
            partial: true,
            ..FindByTextOpts::default()
        },
    );
    assert_eq!(partial.len(), 2);
    let exact = page.find_by_text(
        "Out of stock",
        FindByTextOpts {
            first_match: false,
            partial: false,
            ..FindByTextOpts::default()
        },
    );
    assert_eq!(exact.len(), 1);
}

#[test]
fn get_all_text_skips_script_and_style_content() {
    let page = page();
    let text = page.get_all_text(AllTextOptions::default());
    assert!(text.contains("Products"));
    assert!(text.contains("Great product!"));
    assert!(!text.contains("totalProducts"), "script text leaked");
    assert!(!text.contains("display: none"), "style text leaked");
    assert!(!page.get_all_text(AllTextOptions::default()).is_empty());
    // An explicit ignore list adds tags to skip.
    let custom = page.get_all_text(AllTextOptions {
        ignore_tags: &["script", "style", "footer"],
        ..AllTextOptions::default()
    });
    assert!(!custom.contains("Our Company"));
}

#[test]
fn navigation_matches_the_upstream_tests() {
    let page = page();
    let products = page.css(".product-list").unwrap();
    let list = element(&products, 0);
    assert_eq!(list.children().len(), 3);
    assert_eq!(list.below_elements().len(), 15);

    let section = list.parent().expect("a parent");
    assert_eq!(section.attribute("id"), Some("products"));
    assert_eq!(section.siblings().len(), 1);
    assert_eq!(section.path().last().map(Response::tag), Some("html"));

    let articles = page.css(".product").unwrap();
    let first = element(&articles, 0);
    let next = first.next().expect("a next sibling");
    assert_eq!(next.attribute("data-id"), Some("2"));
    assert_eq!(
        next.previous().map(|previous| previous.tag().to_owned()),
        Some("article".to_string())
    );

    // test_ancestor_finding
    let prices = page.css(".price").unwrap();
    assert_eq!(prices.len(), 3);
    for price in prices {
        let product = price
            .element()
            .and_then(|price| price.find_ancestor(|ancestor| ancestor.has_class("product")));
        assert!(product.is_some());
    }

    // The root element has no ancestors above it.
    assert!(!page.children().is_empty());
    assert!(page.parent().is_none());
    assert!(page.find_ancestor(|_| true).is_none());
    assert!(page.iterancestors().is_empty());
}

#[test]
fn iterancestors_order_matches_upstream() {
    let nested = Response::new(ResponseInit::new(
        "https://example.com",
        NESTED.as_bytes(),
        200,
        "OK",
    ))
    .unwrap();
    let target = nested.css("#target").unwrap();
    let target = element(&target, 0);
    let ancestors = target.iterancestors();
    let tags: Vec<&str> = ancestors.iter().map(Response::tag).collect();
    assert_eq!(
        tags.iter().take(4).copied().collect::<Vec<_>>(),
        ["p", "article", "section", "div"]
    );
    assert!(tags.contains(&"body"));
    assert!(tags.contains(&"html"));
    assert_eq!(target.iterancestors()[0].attribute("id"), Some("level4"));

    let card = target
        .find_ancestor(|ancestor| ancestor.has_class("card"))
        .expect("the nearest .card ancestor");
    assert_eq!(card.attribute("id"), Some("level3"));
    assert!(target
        .find_ancestor(|ancestor| ancestor.has_class("nonexistent-class"))
        .is_none());
    assert_eq!(
        target
            .find_ancestor(|_| true)
            .map(|ancestor| ancestor.tag().to_owned()),
        Some("p".to_string())
    );
}

#[test]
fn generated_selectors_round_trip() {
    // test_full_path_selector_no_duplicate_ids
    let html = r#"<html><body><div id="main"><p id="target">Hello</p></div></body></html>"#;
    let page = Response::new(ResponseInit::new(
        "https://example.com",
        html.as_bytes(),
        200,
        "OK",
    ))
    .unwrap();
    let target = page.css("#target").unwrap();
    let target = element(&target, 0);
    let css_full = target.generate_full_css_selector().unwrap();
    assert_eq!(css_full.matches("#target").count(), 1, "{css_full}");
    assert_eq!(css_full.matches("#main").count(), 1, "{css_full}");
    let selected = page.css(&css_full).unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(element(&selected, 0).text(), "Hello");

    let xpath_full = target.generate_full_xpath_selector().unwrap();
    assert_eq!(
        xpath_full.matches("@id='target'").count(),
        1,
        "{xpath_full}"
    );
    assert_eq!(xpath_full.matches("@id='main'").count(), 1, "{xpath_full}");
    let selected = page.xpath(&xpath_full).unwrap();
    assert_eq!(selected.len(), 1);
    assert_eq!(element(&selected, 0).text(), "Hello");

    assert!(!target.generate_css_selector().unwrap().is_empty());
    assert!(!target.generate_xpath_selector().unwrap().is_empty());

    // test_full_path_selector_mixed_id_and_no_id
    let html =
        r#"<html><body><div id="wrapper"><section><p>Text</p></section></div></body></html>"#;
    let page = Response::new(ResponseInit::new(
        "https://example.com",
        html.as_bytes(),
        200,
        "OK",
    ))
    .unwrap();
    let paragraph = page.css("p").unwrap();
    let css_full = element(&paragraph, 0).generate_full_css_selector().unwrap();
    assert!(css_full.contains("#wrapper"), "{css_full}");
    assert_eq!(page.css(&css_full).unwrap().len(), 1);
}

#[test]
fn json_attributes_and_regex_match_upstream() {
    let page = page();
    // Script text is JSON, as in test_json_conversion.
    let script = page.css("#page-data::text").unwrap();
    let data: Value = serde_json::from_str(script[0].as_text().expect("text result")).unwrap();
    assert_eq!(data["totalProducts"], 3);
    assert!(data.get("lastUpdated").is_some());

    // A JSON body is parsed by Response::json.
    let response = Response::new(ResponseInit::new(
        "https://example.com/api",
        br#"{"total": 3, "items": []}"#,
        200,
        "OK",
    ))
    .unwrap();
    assert_eq!(response.json().unwrap()["total"], 3);

    // test_attribute_operations
    let products = page.css(".product").unwrap();
    let ids: Vec<&str> = products
        .iter()
        .map(|product| product.element().unwrap().attribute("data-id").unwrap())
        .collect();
    assert_eq!(ids, ["1", "2", "3"]);
    assert!(element(&products, 0).contains_attribute("data-id"));
    assert!(!element(&products, 0).contains_attribute("nope"));
    assert!(element(&products, 0).has_class("product"));
    assert!(!element(&products, 0).has_class("missing"));

    // test_regex_on_text
    let prices = page.css(".price").unwrap();
    let price = element(&prices, 0);
    assert_eq!(
        price.re_first(r"[\.\d]+", RegexOptions::default()).unwrap(),
        Some("10.99".to_string())
    );
    let digits = price
        .re(
            r"(\d+)",
            RegexOptions {
                replace_entities: false,
                ..RegexOptions::default()
            },
        )
        .unwrap();
    assert_eq!(digits, ["10", "99"]);
}

#[test]
fn urljoin_joins_relative_urls() {
    let response = Response::new(ResponseInit::new(
        "https://example.com/a/b",
        b"<html></html>",
        200,
        "OK",
    ))
    .unwrap();
    assert_eq!(response.urljoin("c").unwrap(), "https://example.com/a/c");
    assert_eq!(response.urljoin("/x").unwrap(), "https://example.com/x");
}

#[test]
fn the_declared_charset_decodes_accented_text() {
    // tests/fetchers/test_response_handling.py::HTML_WITH_ACCENTED_TEXT
    let content = b"<html><body>B\xfcrger</body></html>";
    let mut init = ResponseInit::new("https://example.com", content, 200, "OK");
    init.encoding = "iso-8859-15";
    let response = Response::new(init).unwrap();
    assert_eq!(response.get_all_text(AllTextOptions::default()), "Bürger");
    assert_eq!(response.text(), "");

    let body = HttpResponse {
        status: 200,
        final_url: "https://example.com".into(),
        headers: vec![(
            "content-type".into(),
            "text/html; charset=iso-8859-15".into(),
        )],
        body: content.to_vec(),
        http_version: "HTTP/1.1".into(),
        attempts: 1,
        http3_attempted: false,
        ip_family: None,
        ip_family_failed_over: false,
    };
    let response = Response::from_http("GET", &body, Vec::new(), &ParserConfig::default()).unwrap();
    assert_eq!(response.encoding, "iso-8859-15");
    assert_eq!(response.get_all_text(AllTextOptions::default()), "Bürger");
}

#[test]
fn cookies_come_from_set_cookie_headers() {
    let body = HttpResponse {
        status: 200,
        final_url: "https://example.com".into(),
        headers: vec![
            ("set-cookie".into(), "session=abc; Path=/; HttpOnly".into()),
            ("set-cookie".into(), "theme=dark".into()),
        ],
        body: b"<html></html>".to_vec(),
        http_version: "HTTP/1.1".into(),
        attempts: 1,
        http3_attempted: false,
        ip_family: None,
        ip_family_failed_over: false,
    };
    let response = Response::from_http("GET", &body, Vec::new(), &ParserConfig::default()).unwrap();
    assert_eq!(
        response.cookies,
        vec![
            ("session".to_string(), "abc".to_string()),
            ("theme".to_string(), "dark".to_string()),
        ]
    );
    assert_eq!(response.status, 200);
    assert_eq!(response.body(), b"<html></html>");
}

#[tokio::test]
async fn parser_config_reaches_the_response_like_upstream() {
    let base = server(|_: &[u8]| reply(PAGE.as_bytes(), "")).await;
    let http = HttpFetcher::get(&base, RequestArgs::default())
        .await
        .unwrap();

    let mut config = ParserConfig::default();
    assert_eq!(config.adaptive_domain, "");
    let response = Response::from_http("GET", &http, Vec::new(), &config).unwrap();
    assert_eq!(response.url, http.final_url);

    config
        .configure("adaptive_domain", json!("configured.test"))
        .unwrap();
    let configured = Response::from_http("GET", &http, Vec::new(), &config).unwrap();
    assert_eq!(configured.url, "configured.test");
    assert_eq!(configured.css(".product").unwrap().len(), 3);

    // A per-request selector_config overrides the configured default.
    let mut per_request = config.clone();
    per_request
        .configure("adaptive_domain", json!("from-request.test"))
        .unwrap();
    let overridden = Response::from_http("GET", &http, Vec::new(), &per_request).unwrap();
    assert_eq!(overridden.url, "from-request.test");

    let mut meta = BTreeMap::new();
    meta.insert("proxy".to_string(), Value::Null);
    let mut init = ResponseInit::new(&base, PAGE.as_bytes(), 200, "OK");
    init.meta = meta;
    assert!(Response::new(init).unwrap().meta.contains_key("proxy"));
}

#[test]
fn huge_tree_selector_config_reaches_the_parser() {
    // Upstream passes `huge_tree` through `selector_config` to
    // `HTMLParser(huge_tree=...)`; the default lifts libxml2's depth limit
    // and `False` re-enables it, truncating a recovered parse.
    let deep = format!("{}x{}", "<div>".repeat(300), "</div>".repeat(300));
    let response = Response::new(ResponseInit::new(
        "https://example.com",
        deep.as_bytes(),
        200,
        "OK",
    ))
    .unwrap();
    assert_eq!(response.css("div").unwrap().len(), 300);

    let mut init = ResponseInit::new("https://example.com", deep.as_bytes(), 200, "OK");
    init.config.huge_tree = false;
    let response = Response::new(init).unwrap();
    assert!(
        response.css("div").unwrap().len() < 300,
        "the depth limit must truncate the recovered tree"
    );
}

#[test]
fn an_unknown_encoding_label_is_a_typed_error() {
    // Upstream raises `LookupError` when the `encoding` label is not a known
    // codec; the Rust Response refuses the label instead of silently
    // substituting a different decoder.
    let mut init = ResponseInit::new("https://example.com", b"<html></html>", 200, "OK");
    init.encoding = "not-a-codec";
    assert!(matches!(Response::new(init), Err(ResponseError::Parse(_))));
}

// ------------------------------------------------------- find / find_all

#[test]
fn find_and_find_all_reach_the_selector_vocabulary() {
    let page = page();

    // test_find_all_matches_multi_class_element
    let stock = page.find_all(&[FindFilter::Tag("div")], &[("class", "stock")]);
    assert_eq!(stock.unwrap().len(), 3);
    let found = page.find(&[FindFilter::Tag("div")], &[("class", "stock")]);
    assert!(found.unwrap().is_some());

    // test_find_all_matches_all_of_multiple_tokens
    for tokens in ["hidden stock", "stock hidden"] {
        let both = page.find_all(&[FindFilter::Tag("div")], &[("class", tokens)]);
        assert_eq!(both.unwrap().len(), 3, "{tokens}");
    }
    let missing = page.find_all(&[FindFilter::Tag("div")], &[("class", "hidden nope")]);
    assert!(missing.unwrap().is_empty());

    // A tag list and an attribute mapping select the same element.
    let filters = [FindFilter::Tags(&["article"])];
    let articles = page.find_all(&filters, &[("data-id", "2")]);
    assert_eq!(articles.unwrap().len(), 1);

    let attributes = [FindFilter::Attributes(&[("data-id", "3")])];
    let mapped = page.find_all(&attributes, &[]).unwrap();
    assert_eq!(mapped.len(), 1);
    assert_eq!(mapped[0].attribute("data-id"), Some("3"));

    // A compiled pattern filters on the element's own text.
    let pattern = Regex::new(r"This is product 2$").unwrap();
    let filters = [FindFilter::Tag("p"), FindFilter::Pattern(&pattern)];
    let matched = page.find_all(&filters, &[]).unwrap();
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].text(), "This is product 2");

    // A predicate receives the selector view of each candidate.
    let heading = |item: &PublicSelector<'_>| item.text() == "Product 1";
    let filters = [FindFilter::Tag("h3"), FindFilter::Predicate(&heading)];
    let matched = page.find_all(&filters, &[]).unwrap();
    assert_eq!(matched.len(), 1);

    // Without any filter upstream raises TypeError.
    let without_filters = page.find_all(&[], &[]);
    match without_filters {
        Err(ResponseError::Public(PublicSelectorError::Type(_))) => {}
        other => panic!("upstream raises TypeError, got {other:?}"),
    }
}

// ------------------------------------------------ get / html_content

#[test]
fn get_serialises_elements_like_upstream() {
    let page = page();
    let lists = page.css(".product-list").unwrap();
    let list = element(&lists, 0);
    let outer = list.get();
    assert!(outer.starts_with("<div class=\"product-list\">"), "{outer}");
    assert!(outer.ends_with("</div>"), "{outer}");
    assert!(outer.contains("<h3>Product 1</h3>"), "{outer}");

    // html_content is the same serialisation for an element.
    assert_eq!(list.html_content(), outer);
    assert_eq!(list.getall(), vec![outer.clone()]);

    // A nested element serialises without its tail.
    let headings = list.css("h3").unwrap();
    assert_eq!(element(&headings, 0).get(), "<h3>Product 1</h3>");

    // prettify is lxml's `pretty_print=True` dump: the source indentation is
    // part of the parsed text nodes, so only the printer's own newlines are
    // asserted here; the exact string is covered by
    // `prettify_serialises_a_compact_page_like_lxml` and by
    // `rustscrapling-select`'s prettify fixture.
    let pretty = list.prettify().expect("prettify");
    assert!(
        pretty.starts_with("<div class=\"product-list\">"),
        "{pretty}"
    );
    assert!(pretty.contains("<h3>Product 1</h3>"), "{pretty}");
    assert!(pretty.ends_with("</div>"), "{pretty}");
    assert!(pretty.contains('\n'), "{pretty}");
    assert_ne!(pretty, outer);
}

#[test]
fn prettify_serialises_a_compact_page_like_lxml() {
    // Expected value from the pinned upstream call
    // (`tostring(root, encoding="utf-8", pretty_print=True, method="html",
    // with_tail=False).strip()` with lxml 6.2.0 / libxml2 2.14.6).
    let page = Response::new(ResponseInit::new(
        "https://example.com",
        b"<html><body><div class=\"p\"><p>a</p><p>b</p></div></body></html>",
        200,
        "OK",
    ))
    .unwrap();
    let block = page.css("div").unwrap();
    let block = element(&block, 0);
    assert_eq!(
        block.prettify().expect("prettify"),
        "<div class=\"p\">\n<p>a</p>\n<p>b</p>\n</div>"
    );

    // Text results are their own string, as upstream returns `str(root)`.
    let texts = page.css("p::text").unwrap();
    assert_eq!(texts[0].as_text(), Some("a"));
}

// ------------------------------------------------------- find_similar

#[test]
fn find_similar_matches_the_upstream_tests() {
    let page = page();
    // test_finding_similar_products
    let products = page.css(".product").unwrap();
    let similar = element(&products, 0).find_similar(SimilarOptions::default());
    assert_eq!(similar.len(), 2);

    // test_finding_similar_reviews
    let filters = [FindFilter::Tag("div")];
    let reviews = page.find_all(&filters, &[("class", "review")]).unwrap();
    let review = reviews.into_iter().next().expect("the first review");
    let high_rated = review
        .find_similar(SimilarOptions::default())
        .into_iter()
        .filter(|item| {
            let rating = item.attribute("data-rating").unwrap_or("0");
            rating.parse::<i64>().unwrap_or(0) >= 4
        })
        .count();
    assert_eq!(high_rated, 1);
}

// ------------------------------------------------------------- markdown

fn repository_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn fixture_path(name: &str) -> std::path::PathBuf {
    repository_root().join("fixtures").join(name)
}

fn fixture_json(name: &str) -> Value {
    let path = fixture_path(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn without_control_characters(text: &str) -> String {
    text.chars()
        .filter(|&c| !matches!(c as u32, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f))
        .collect()
}

#[test]
fn markdown_matches_the_recorded_upstream_convertor() {
    // `Response.markdown(css, main_content_only=True)` is the same pipeline as
    // `Convertor._extract_content(markdown, css, True)`, whose chunks were
    // recorded from the pinned upstream (`oracle/convertor_oracle.py`).
    let root = repository_root();
    let expected = fixture_json("oracle/convertor/expected.json");
    let mut failures = Vec::new();
    let mut checked = 0;
    for case in expected["cases"].as_array().unwrap() {
        if case["format"].as_str() != Some("markdown") || case["main"].as_bool() != Some(true) {
            continue;
        }
        let html = std::fs::read_to_string(root.join(case["fixture"].as_str().unwrap()));
        let html = html.unwrap();
        let init = ResponseInit::new("https://example.test/page", html.as_bytes(), 200, "OK");
        let response = Response::new(init).unwrap();
        let selector = case["selector"].as_str();
        let chunks: Vec<&str> = case["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|chunk| chunk.as_str().unwrap())
            .collect();
        let want = without_control_characters(&chunks.join("\n\n"));
        let got = without_control_characters(&response.markdown(selector, true).unwrap());
        checked += 1;
        if got != want {
            failures.push(format!(
                "{} sel={selector:?}\n  upstream: {want:?}\n  rust:     {got:?}",
                case["fixture"]
            ));
        }
    }
    assert!(checked > 20, "only {checked} cases");
    assert!(
        failures.is_empty(),
        "{} of {checked} cases differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn markdown_strips_noise_and_hidden_content_in_both_modes() {
    let page = page();
    let full = page.markdown(None, false).unwrap();
    // Script and style content never reaches the Markdown: upstream always runs
    // `_strip_noise_tags` and `_sanitize_for_ai`.
    assert!(!full.contains("totalProducts"), "{full}");
    assert!(!full.contains("display: none"), "{full}");
    assert!(full.contains("Product 1"), "{full}");
    assert!(full.contains("Great product!"), "{full}");

    // `main_content_only` starts from `<body>`, so the title is gone.
    let main = page.markdown(None, true).unwrap();
    assert!(main.contains("Product 2"), "{main}");
    assert!(!main.contains("Complex Web Page"), "{main}");

    // A selector converts every match and joins the chunks with a blank line.
    let prices = page.markdown(Some(".price"), true).unwrap();
    assert_eq!(prices.split("\n\n").count(), 3, "{prices}");
    assert!(prices.contains("10.99"), "{prices}");
}

// ------------------------------------------------- save / retrieve / relocate

fn relational(items: &[Response]) -> Vec<String> {
    items
        .iter()
        .map(|item| item.dom().element_path(item.root_id()))
        .collect()
}

#[test]
fn adaptive_storage_reads_and_writes_the_upstream_database() {
    let data = fixture_json("stage2_adaptive.json");
    // Work on a copy: SQLite creates WAL sidecars next to the file.
    let name = format!("rs_response_db_{}.db", std::process::id());
    let copy = std::env::temp_dir().join(name);
    std::fs::copy(fixture_path("oracle_storage.db"), &copy).unwrap();

    let mut config = ParserConfig::default();
    config.configure("adaptive", json!(true)).unwrap();
    let storage = json!({ "storage_file": copy.to_str().unwrap() });
    config.configure("storage_args", storage).unwrap();
    let html = data["page_b"].as_str().unwrap();
    let mut init = ResponseInit::new("https://example.com/shop", html.as_bytes(), 200, "OK");
    init.config = config;
    let page = Response::new(init).unwrap();

    // The fingerprint upstream wrote is readable and identical.
    let dict = page.retrieve("prod-2").unwrap();
    let dict = dict.expect("a stored fingerprint");
    assert_eq!(dict.to_json(), data["raw_json"].as_str().unwrap());

    let expected = |key: &str| -> Vec<String> {
        data[key]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_owned())
            .collect()
    };
    let relocated = page.relocate(RelocateTarget::Dict(&dict), 40);
    assert_eq!(relational(&relocated), expected("relocated_40"));
    let loose = page.relocate(RelocateTarget::Dict(&dict), 0);
    assert_eq!(relational(&loose), expected("relocated_0"));

    // `save` writes the same JSON that `retrieve` returns.
    let articles = page.css("article[data-id='2']").unwrap();
    let article = element(&articles, 0);
    page.save(article, "saved-2").unwrap();
    let saved = page.retrieve("saved-2").unwrap();
    let saved = saved.expect("a saved fingerprint");
    let fingerprint = element_to_dict(page.dom(), article.root_id());
    assert_eq!(saved.to_json(), fingerprint.to_json());

    // A `Selector`/element is accepted as the relocate() target, as upstream.
    let from_element = page.relocate(RelocateTarget::Element(article), 40);
    assert_eq!(relational(&from_element), expected("relocated_40"));

    let _ = std::fs::remove_file(&copy);
}

#[test]
fn adaptive_calls_need_the_adaptive_configuration() {
    let page = page();
    let products = page.css(".product").unwrap();
    let product = element(&products, 0);
    // Without `adaptive=True` upstream raises RuntimeError.
    let saved = page.save(product, "product");
    assert!(matches!(saved, Err(ResponseError::Adaptive(_))));
    let retrieved = page.retrieve("product");
    assert!(matches!(retrieved, Err(ResponseError::Adaptive(_))));

    // Adaptive on, but no `storage_file`: a typed unsupported error instead of
    // writing the default database into the crate directory.
    let mut config = ParserConfig::default();
    config.configure("adaptive", json!(true)).unwrap();
    let mut init = ResponseInit::new("https://example.com", PAGE.as_bytes(), 200, "OK");
    init.config = config;
    let enabled = Response::new(init).unwrap();
    let retrieved = enabled.retrieve("product");
    assert!(matches!(retrieved, Err(ResponseError::Unsupported(_))));
}
