//! Assertions ported from the pinned upstream Scrapling v0.5 tests
//! (`tests/parser/`), plus the operations those tests reach through
//! `Selector`, `Selectors`, `SelectorsGeneration` and the CSS to XPath
//! translator. Expected values are copied from the upstream tests, not
//! invented.

use rustscrapling_dom::libxml_backend::{parse_html, CompatOptions};
use rustscrapling_dom::Dom;
use rustscrapling_select::generate::{
    generate_css_selector, generate_full_css_selector, generate_full_xpath_selector,
    generate_xpath_selector,
};
use rustscrapling_select::public_selector::Selectors;
use rustscrapling_select::text_handler::JsonValue;
use rustscrapling_select::text_search::{
    find_by_regex, find_by_text, FindByRegexOpts, FindByTextOpts,
};
use rustscrapling_select::{
    css_to_xpath, FindFilter, PublicSelectorError, RawBody, RegexOptions, RegexPattern, Selector,
    TextOptions,
};

fn parse(html: &str) -> Dom {
    parse_html(html, &CompatOptions::default()).expect("parse HTML")
}

fn parse_with_comments(html: &str) -> Dom {
    parse_html(
        html,
        &CompatOptions {
            keep_comments: true,
            ..CompatOptions::default()
        },
    )
    .expect("parse HTML")
}

fn page(dom: &Dom) -> Selector<'_> {
    let id = dom.document_element().expect("document element");
    Selector::new(dom, id).expect("page selector")
}

fn first<'a>(dom: &'a Dom, selector: &str) -> Selector<'a> {
    let mut items = page(dom).css(selector).expect("css selection");
    assert!(!items.is_empty(), "no match for {selector}");
    items.remove(0)
}

fn texts(items: &[Selector<'_>]) -> Vec<String> {
    items.iter().map(|item| item.text().to_owned()).collect()
}

const PRODUCTS: &str = concat!(
    "<html><body><main>",
    "<section id=\"products\">",
    "<div class=\"product-list\">",
    "<article class=\"product\" data-id=\"1\"><h3>A</h3>",
    "<div class=\"hidden stock\">In stock: 5</div></article>",
    "<article class=\"product\" data-id=\"2\"><h3>B</h3>",
    "<div class=\"hidden stock\">In stock: 3</div></article>",
    "<article class=\"product\" data-id=\"3\"><h3>C</h3>",
    "<div class=\"hidden stock\">Out of stock</div></article>",
    "</div></section>",
    "<section id=\"reviews\"><div class=\"review\" data-rating=\"5\">Good</div></section>",
    "</main></body></html>"
);

const NESTED: &str = concat!(
    "<html><body>",
    "<div id=\"level1\">",
    "<section id=\"level2\" class=\"wrapper\">",
    "<article id=\"level3\" class=\"card\">",
    "<p id=\"level4\"><span id=\"target\">deep text</span></p>",
    "</article></section></div>",
    "</body></html>"
);

// ---------------------------------------------------------------- __init__

#[test]
fn initialization_parses_content_and_keeps_comments() {
    let html = "<div><p>First</p><!-- Comment --><p>Second</p></div>";
    let kept = parse_with_comments(html);
    assert!(page(&kept).html_content().contains("Comment"));

    let dropped = parse(html);
    assert!(!page(&dropped).html_content().contains("Comment"));

    // `root=` accepts the document node and resolves to the document element.
    let document = Selector::new(&dropped, dropped.root).expect("document root");
    assert_eq!(document.tag(), "html");
}

// ------------------------------------------- __getitem__ / __contains__

#[test]
fn getitem_and_contains_read_attributes() {
    let dom = parse(PRODUCTS);
    let product = first(&dom, "article[data-id=\"1\"]");
    assert_eq!(product.getitem("data-id").unwrap(), "1");
    assert!(product.contains("data-id"));
    assert!(!product.contains("id"));

    let text_node = first(&dom, "h3::text");
    let missing = text_node.getitem("data-id");
    assert!(matches!(missing, Err(PublicSelectorError::Type(_))));
    assert!(!text_node.contains("data-id"));
}

// ------------------------------------------------------------ tag / text

#[test]
fn tag_and_text_follow_lxml() {
    let dom = parse("<div id=\"x\">Hello<span>!</span></div>");
    let div = first(&dom, "#x");
    assert_eq!(div.tag(), "div");
    assert_eq!(div.text(), "Hello");
    assert_eq!(first(&dom, "span").text(), "!");

    let text_node = first(&dom, "#x::text");
    assert_eq!(text_node.tag(), "#text");
    assert_eq!(text_node.text(), "Hello");

    let attribute = first(&dom, "#x::attr(id)");
    assert_eq!(attribute.tag(), "#text");
    assert_eq!(attribute.text(), "x");
}

// --------------------------------------------------------- get_all_text

#[test]
fn get_all_text_keeps_interleaved_text_nodes() {
    let html = concat!(
        "<html><body><main>",
        "string1",
        "<b>string2</b>",
        "string3",
        "<div><span>string4</span></div>",
        "string5",
        "<script>ignored</script>",
        "string6",
        "<style>ignored</style>",
        "string7",
        "</main></body></html>"
    );
    let dom = parse(html);
    let main = first(&dom, "main");
    let options = TextOptions {
        strip: true,
        ..Default::default()
    };
    let expected = "string1\nstring2\nstring3\nstring4\nstring5\nstring6\nstring7";
    assert_eq!(main.get_all_text(options), expected);
}

#[test]
fn get_all_text_keeps_text_after_comment() {
    let dom = parse_with_comments("<div>before<!-- c -->after<p>x</p></div>");
    let div = first(&dom, "div");
    assert_eq!(div.get_all_text(TextOptions::default()), "before\nafter\nx");
}

#[test]
fn get_all_text_honours_separator_ignore_tags_and_valid_values() {
    let dom = parse("<div><p>a</p><table><tr><td>Cell</td></tr></table></div>");
    let div = first(&dom, "div");
    let separator_options = TextOptions {
        separator: " | ",
        strip: true,
        ..Default::default()
    };
    let joined = div.get_all_text(separator_options);
    assert_eq!(joined, "a | Cell");

    let stripped = TextOptions {
        ignore_tags: &["table"],
        strip: true,
        ..Default::default()
    };
    let without_table = div.get_all_text(stripped);
    assert!(!without_table.contains("Cell"));
}

// -------------------------------------------------------------- urljoin

#[test]
fn urljoin_resolves_relative_urls() {
    let dom = parse("<html></html>");
    let page = page(&dom).with_url("https://example.com/page");
    assert_eq!(page.urljoin("../other"), "https://example.com/other");
    assert_eq!(page.urljoin("/absolute"), "https://example.com/absolute");
    assert_eq!(page.urljoin("relative"), "https://example.com/relative");
}

/// `Selector.urljoin` is `urllib.parse.urljoin(self.url, relative_url)`; the
/// expected values below are that Python function's output (CPython 3.14
/// `urllib.parse`, no third-party packages).
#[test]
fn urljoin_matches_python_urllib_urljoin() {
    let dom = parse("<html></html>");
    for (base, relative, expected) in [
        ("https://example.com/a/b", "c", "https://example.com/a/c"),
        ("https://example.com/a/b", "/x", "https://example.com/x"),
        (
            "https://example.com/a/b",
            "//cdn.example.com/y",
            "https://cdn.example.com/y",
        ),
        (
            "https://example.com/a/b?q=1",
            "",
            "https://example.com/a/b?q=1",
        ),
        (
            "https://example.com/a/b?q=1",
            "#frag",
            "https://example.com/a/b?q=1#frag",
        ),
        (
            "https://example.com/a/b?q=1",
            "?next=2",
            "https://example.com/a/b?next=2",
        ),
        (
            "https://example.com/a/b",
            "../up/./here",
            "https://example.com/up/here",
        ),
        (
            "https://example.com/a/b/",
            "../../x/../y",
            "https://example.com/y",
        ),
        ("https://example.com", "rel", "https://example.com/rel"),
        (
            "https://example.com/a/b",
            "c?x=1#f",
            "https://example.com/a/c?x=1#f",
        ),
        (
            "https://example.com/a/b",
            "https://other.test/z",
            "https://other.test/z",
        ),
        ("https://example.com/a/b", "mailto:a@b", "mailto:a@b"),
        (
            "https://example.com/a/b",
            "http://EXAMPLE.com/Up",
            "http://EXAMPLE.com/Up",
        ),
        (
            "https://example.com/a/b",
            "//other.test",
            "https://other.test",
        ),
        ("https://example.com/a/b", ".", "https://example.com/a/"),
        ("https://example.com/a/b", "..", "https://example.com/"),
        ("https://example.com/a/b", "x/", "https://example.com/a/x/"),
        // urlsplit strips leading whitespace and removes tabs and newlines.
        (
            "https://example.com/a/b",
            "  spaced  ",
            "https://example.com/a/spaced  ",
        ),
        (
            "https://example.com/a/b",
            "\tspaced\n",
            "https://example.com/a/spaced",
        ),
    ] {
        let joined = page(&dom).with_url(base).urljoin(relative);
        assert_eq!(joined, expected, "{base} + {relative}");
    }
}

// --------------------------------------------------------------- attrib

#[test]
fn attrib_reads_attributes_in_document_order() {
    let dom = parse(PRODUCTS);
    let products = page(&dom).css("article.product").expect("products");
    let mut ids = Vec::new();
    for product in products.iter() {
        let attrib = product.attrib();
        ids.push(attrib.get("data-id").expect("data-id").as_str().to_owned());
    }
    assert_eq!(ids, ["1", "2", "3"]);

    let attrib = products[0].attrib();
    assert_eq!(attrib.len(), 2);
    assert!(attrib.contains_key("class"));
    let names: Vec<&str> = attrib.keys().collect();
    assert_eq!(names, ["class", "data-id"]);

    // Text results carry upstream's empty handler, whose JSON is `{}`.
    let text = first(&dom, "h3::text").attrib();
    assert!(text.is_empty());
    assert_eq!(text.json_string(), b"{}".to_vec());
}

#[test]
fn attrib_search_values_and_json_string_match_upstream() {
    // tests/parser/test_attributes_handler.py and
    // tests/parser/test_general.py::test_attribute_operations, run on the
    // pinned upstream (lxml 6.2.0, orjson 3.13.0).
    let html = concat!(
        "<html><body><div id=\"main\" class=\"container active\"",
        " data-config='{\"theme\": \"dark\", \"version\": 2.5}' data-empty=\"\"",
        " data-number=\"42\" title=\"Main Container\">",
        "<p>Content</p></div></body></html>"
    );
    let dom = parse(html);
    let element = first(&dom, "#main");
    let attrib = element.attrib();

    assert_eq!(attrib.get("id").expect("id").as_str(), "main");
    assert_eq!(attrib.get("data-empty").expect("data-empty").as_str(), "");
    assert!(attrib.get("nonexistent").is_none());
    assert_eq!(attrib.len(), 6);

    // `search_values` is an exact match by default, a substring match with
    // `partial=True`, and case-sensitive either way.
    let exact: Vec<Vec<String>> = attrib
        .search_values("42", false)
        .map(|found| found.keys().map(str::to_owned).collect())
        .collect();
    assert_eq!(exact, [vec!["data-number".to_owned()]]);
    assert!(attrib.search_values("4", false).next().is_none());
    assert!(attrib.search_values("MAIN", false).next().is_none());
    let partial: Vec<Vec<String>> = attrib
        .search_values("4", true)
        .map(|found| found.keys().map(str::to_owned).collect())
        .collect();
    assert_eq!(partial, [vec!["data-number".to_owned()]]);
    let classes: Vec<String> = attrib
        .search_values("container", true)
        .flat_map(|found| found.keys().map(str::to_owned).collect::<Vec<_>>())
        .collect();
    assert_eq!(classes, ["class"]);

    // `json_string` is the compact UTF-8 JSON of the attribute mapping, in
    // document order.
    let encoded = String::from_utf8(attrib.json_string()).expect("UTF-8 JSON");
    assert_eq!(
        encoded,
        concat!(
            r#"{"id":"main","class":"container active","#,
            r#""data-config":"{\"theme\": \"dark\", \"version\": 2.5}","#,
            r#""data-empty":"","data-number":"42","#,
            r#""title":"Main Container"}"#,
        )
    );

    // An attribute value is a `TextHandler`, so `attrib[key].json()` parses a
    // JSON-valued attribute.
    let config = attrib.get("data-config").expect("data-config");
    let parsed = config.json().expect("JSON attribute");
    assert_eq!(
        parsed.get("theme").and_then(JsonValue::as_str),
        Some("dark")
    );
    assert_eq!(parsed.get("version").and_then(JsonValue::as_f64), Some(2.5));
}

// --------------------------------------------------------- html_content

#[test]
fn html_content_serialises_like_lxml() {
    let dom = parse("<div class=\"x\">a &amp; b<br>c</div>");
    let div = first(&dom, ".x");
    assert_eq!(div.html_content(), "<div class=\"x\">a &amp; b<br>c</div>");
    assert_eq!(first(&dom, ".x::text").html_content(), "a & b");

    let dom = parse("<div><span>inner</span>tail</div>");
    let div = first(&dom, "div");
    assert_eq!(div.html_content(), "<div><span>inner</span>tail</div>");
}

// ----------------------------------------------------------------- body

#[test]
fn body_returns_the_attached_raw_body() {
    let dom = parse("<html><body><p>x</p></body></html>");
    let page = page(&dom).with_body("<html><body><p>x</p></body></html>");
    assert_eq!(
        page.body(),
        RawBody::Text("<html><body><p>x</p></body></html>")
    );
    assert_eq!(first(&dom, "p").body(), RawBody::Text(""));
    assert_eq!(first(&dom, "p::text").body(), RawBody::Text(""));
}

#[test]
fn body_keeps_byte_content_as_bytes() {
    // `parser.py` stores the exact `content` argument on `_raw_body`, so a
    // `bytes` body stays bytes, including one that is not UTF-8.
    let dom = parse("<html><body><p>x</p></body></html>");
    let binary: &[u8] = b"\x80\x81\xff";
    let view = page(&dom).with_body(binary);
    assert_eq!(view.body(), RawBody::Bytes(binary));
    assert!(view.body().has_content());
    assert_eq!(page(&dom).body(), RawBody::Text(""));
    assert_eq!(
        first(&dom, "p::text").with_body(binary).body(),
        RawBody::Text("")
    );

    // `json()` decodes a bytes body as UTF-8, as upstream's `handler.decode()`
    // call does, and refuses one that is not UTF-8 where upstream raises
    // `UnicodeDecodeError`.
    let json_bytes: &[u8] = br#"{"a": [1, 2]}"#;
    let view = page(&dom).with_body(json_bytes);
    assert_eq!(view.json().expect("JSON body")["a"][1].as_u64(), Some(2));
    let invalid = page(&dom).with_body(binary);
    assert!(matches!(
        invalid.json(),
        Err(PublicSelectorError::Decode(_))
    ));
}

#[test]
fn body_prefers_the_attached_body_over_the_element_text() {
    // `json()` reads the raw body first, then the element text, then the
    // collected text (`parser.py`).
    let dom = parse("<html><body><p>{&quot;a&quot;: 1}</p></body></html>");
    let view = page(&dom).with_body("{\"a\": 2}");
    assert_eq!(view.json().expect("body JSON")["a"].as_u64(), Some(2));
    let text = first(&dom, "p");
    assert_eq!(text.json().expect("element JSON")["a"].as_u64(), Some(1));
}

// -------------------------------------------------------------- prettify

#[test]
fn prettify_returns_the_lxml_html_dump() {
    // Expected value from the pinned upstream call
    // (`tostring(root, encoding="utf-8", pretty_print=True, method="html",
    // with_tail=False).strip()`, lxml 6.2.0 / libxml2 2.14.6).
    let dom = parse("<div><p>x</p></div>");
    assert_eq!(
        first(&dom, "div").prettify().unwrap(),
        "<div><p>x</p></div>"
    );
    assert_eq!(first(&dom, "p::text").prettify().unwrap(), "x");

    // Blocks with several element children get libxml2's formatting newlines
    // (and none of lxml's indentation: the HTML printer only breaks lines).
    let dom = parse("<div><p>a</p><p>b</p></div>");
    assert_eq!(
        first(&dom, "div").prettify().unwrap(),
        "<div>\n<p>a</p>\n<p>b</p>\n</div>"
    );
}

// ------------------------------------------------------------- has_class

#[test]
fn has_class_checks_class_tokens() {
    let dom = parse(PRODUCTS);
    let stock = first(&dom, "div.stock");
    assert!(stock.has_class("stock"));
    assert!(stock.has_class("hidden"));
    assert!(!stock.has_class("hid"));
    assert!(!first(&dom, "h3::text").has_class("hidden"));
}

// -------------------------------------------- parent / children / siblings

#[test]
fn parent_children_and_siblings_navigation() {
    let dom = parse(PRODUCTS);
    let list = first(&dom, ".product-list");
    let parent = list.parent().expect("parent");
    assert_eq!(parent.getitem("id").unwrap(), "products");
    assert_eq!(parent.children().len(), 1);
    assert_eq!(parent.siblings().len(), 1);

    assert_eq!(list.children().len(), 3);
    assert!(first(&dom, "h3::text").parent().is_some());
}

// -------------------------------------------------------- below_elements

#[test]
fn below_elements_lists_descendants() {
    let dom = parse("<html><body><div id=\"a\"><p>x</p><span>y</span></div></body></html>");
    let body = first(&dom, "body");
    let below = body.below_elements();
    let tags: Vec<&str> = below.iter().map(Selector::tag).collect();
    assert_eq!(tags, ["div", "p", "span"]);
    assert!(below.iter().all(|element| element.tag() != "body"));
}

// --------------------------------------------------------- iterancestors

#[test]
fn iterancestors_matches_upstream_cases() {
    let dom = parse(NESTED);
    let target = first(&dom, "#target");
    let tags: Vec<&str> = target.iterancestors().map(|item| item.tag()).collect();
    assert_eq!(tags[..4], ["p", "article", "section", "div"]);
    assert!(tags.contains(&"body"));
    assert!(tags.contains(&"html"));

    let immediate = target.iterancestors().next().expect("parent");
    assert_eq!(immediate.getitem("id").unwrap(), "level4");

    let text_node = first(&dom, "#target::text");
    assert_eq!(text_node.iterancestors().count(), 0);

    let html = first(&dom, "html");
    assert_eq!(html.iterancestors().count(), 0);
}

// ---------------------------------------------------------- find_ancestor

#[test]
fn find_ancestor_matches_upstream_cases() {
    let dom = parse(NESTED);
    let target = first(&dom, "#target");
    let card = target.find_ancestor(|element| element.has_class("card"));
    assert_eq!(
        card.expect("card ancestor").getitem("id").unwrap(),
        "level3"
    );

    let missing = target.find_ancestor(|element| element.has_class("nonexistent-class"));
    assert!(missing.is_none());

    let html = first(&dom, "html");
    assert!(html.find_ancestor(|_| true).is_none());
}

// ----------------------------------------------------------------- path

#[test]
fn path_lists_ancestors_nearest_first() {
    let dom = parse(NESTED);
    let target = first(&dom, "#target");
    let path = target.path();
    assert_eq!(path.length(), target.iterancestors().count());
    assert_eq!(path.first().expect("nearest").tag(), "p");
    assert_eq!(path.last().expect("farthest").tag(), "html");
}

// -------------------------------------------------------- next / previous

#[test]
fn next_and_previous_walk_element_siblings() {
    let dom = parse(PRODUCTS);
    let first_product = first(&dom, "article[data-id=\"1\"]");
    let next = first_product.next().expect("next product");
    assert_eq!(next.getitem("data-id").unwrap(), "2");
    let previous = next.previous().expect("previous product");
    assert_eq!(previous.tag(), first_product.tag());

    assert!(first(&dom, "article[data-id=\"3\"]").next().is_none());
    assert!(first(&dom, "h3::text").next().is_none());
    assert!(first(&dom, "h3::text").previous().is_none());
}

// ---------------------------------------------------------- get / getall

#[test]
fn get_and_getall_serialise_the_node() {
    let dom = parse("<div class=\"x\">text</div>");
    let div = first(&dom, "div");
    assert_eq!(div.get(), "<div class=\"x\">text</div>");
    assert_eq!(div.getall(), vec!["<div class=\"x\">text</div>".to_owned()]);
    assert_eq!(first(&dom, "div::text").get(), "text");
    assert_eq!(first(&dom, "div::text").getall(), vec!["text".to_owned()]);
}

// ------------------------------------------------------------------ json

#[test]
fn json_parses_text_and_body() {
    let html = concat!(
        "<html><body><script id=\"page-data\" type=\"application/json\">",
        "{\"lastUpdated\": \"2024-09-22T10:30:00Z\", \"totalProducts\": 3}",
        "</script></body></html>"
    );
    let dom = parse(html);
    let script = first(&dom, "#page-data::text");
    let data = script.json().expect("json body");
    assert_eq!(data["totalProducts"], 3);
    assert!(data.get("lastUpdated").is_some());

    let dom = parse("<html><body><p>tail</p></body></html>");
    let page = page(&dom).with_body("{\"a\": [1, 2]}");
    assert_eq!(page.json().expect("raw body json")["a"][1], 2);

    let invalid = first(&dom, "p::text").json();
    assert!(matches!(invalid, Err(PublicSelectorError::Value(_))));
}

// ------------------------------------------------------ find_all / find

#[test]
fn find_all_matches_class_tokens() {
    let dom = parse(PRODUCTS);
    let page = page(&dom);
    let stock = page.find_all(&[FindFilter::Tag("div")], &[("class", "stock")]);
    assert_eq!(stock.unwrap().len(), 3);
    let hidden = page.find_all(&[FindFilter::Tag("div")], &[("class", "hidden")]);
    assert_eq!(hidden.unwrap().len(), 3);
    let both = page.find_all(&[FindFilter::Tag("div")], &[("class", "hidden stock")]);
    assert_eq!(both.unwrap().len(), 3);
    let reversed = page.find_all(&[FindFilter::Tag("div")], &[("class", "stock hidden")]);
    assert_eq!(reversed.unwrap().len(), 3);
    let missing = page.find_all(
        &[FindFilter::Tag("div")],
        &[("class", "hidden nonexistent")],
    );
    assert!(missing.unwrap().is_empty());
    let found = page.find(&[FindFilter::Tag("div")], &[("class", "stock")]);
    assert!(found.unwrap().is_some());
}

#[test]
fn find_all_keeps_filtering_on_a_blank_class() {
    let dom = parse("<div class=\"\">empty</div><div class=\"a\">a</div><div>none</div>");
    let page = page(&dom);
    let blank = page.find_all(&[FindFilter::Tag("div")], &[("class", "")]);
    assert_eq!(texts(&blank.unwrap()), ["empty"]);
    let spaces = page.find_all(&[FindFilter::Tag("div")], &[("class", "   ")]);
    assert!(spaces.unwrap().is_empty());
}

#[test]
fn find_all_matches_values_needing_css_escapes() {
    let dom = parse("<a title='say \"hi\"'>quoted</a><a title=\"one\ntwo\">broken</a>");
    let page = page(&dom);
    let quoted = page
        .find(&[FindFilter::Tag("a")], &[("title", "say \"hi\"")])
        .unwrap()
        .expect("quoted link");
    assert_eq!(quoted.get_all_text(TextOptions::default()), "quoted");
    let broken = page
        .find(&[FindFilter::Tag("a")], &[("title", "one\ntwo")])
        .unwrap()
        .expect("broken link");
    assert_eq!(broken.get_all_text(TextOptions::default()), "broken");
}

#[test]
fn find_all_without_arguments_is_a_type_error() {
    let dom = parse("<p>x</p>");
    let failed = page(&dom).find_all(&[], &[]);
    assert!(matches!(failed, Err(PublicSelectorError::Type(_))));
}

// -------------------------------------------------------- re / re_first

#[test]
fn re_and_re_first_match_upstream_examples() {
    let dom = parse(PRODUCTS);
    let price = first(&dom, "article[data-id=\"1\"] .stock");
    let found = price.re_first(RegexPattern::Text("[\\d]+"), RegexOptions::default());
    assert_eq!(found.unwrap().as_deref(), Some("5"));

    let raw_options = RegexOptions {
        replace_entities: false,
        ..Default::default()
    };
    let matches = price.re(RegexPattern::Text("(\\d+)"), raw_options);
    assert_eq!(matches.unwrap().len(), 1);

    let pattern = RegexPattern::Text("[a-z]{9}");
    let missing = price.re_first_or(pattern, "N/A", RegexOptions::default());
    let expected = rustscrapling_select::public_selector::RegexFirst::Default("N/A");
    assert_eq!(missing.unwrap(), expected);
}

// ------------------------------------------------- find_by_text / regex

#[test]
fn find_by_text_first_and_all() {
    let dom = parse(PRODUCTS);
    let root = dom.document_element().expect("document element");

    let all_opts = FindByTextOpts {
        partial: true,
        first_match: false,
        ..Default::default()
    };
    let partial = find_by_text(&dom, root, "In stock:", all_opts);
    assert_eq!(partial.len(), 2);

    let first_opts = FindByTextOpts {
        partial: true,
        ..Default::default()
    };
    let one = find_by_text(&dom, root, "In stock:", first_opts);
    assert_eq!(one.len(), 1);
    assert_eq!(Selector::new(&dom, one[0]).unwrap().text(), "In stock: 5");

    let exact_opts = FindByTextOpts {
        partial: false,
        first_match: false,
        ..Default::default()
    };
    let exact = find_by_text(&dom, root, "Out of stock", exact_opts);
    assert_eq!(exact.len(), 1);
}

#[test]
fn find_by_regex_first_and_all() {
    let dom = parse(PRODUCTS);
    let root = dom.document_element().expect("document element");

    let all_opts = FindByRegexOpts {
        first_match: false,
        ..Default::default()
    };
    let all = find_by_regex(&dom, root, "In stock: [0-9]+", all_opts).unwrap();
    assert_eq!(all.len(), 2);

    let first_opts = FindByRegexOpts {
        first_match: true,
        case_sensitive: true,
        ..Default::default()
    };
    let one = find_by_regex(&dom, root, "In stock: [0-9]+", first_opts).unwrap();
    assert_eq!(one.len(), 1);
    assert_eq!(Selector::new(&dom, one[0]).unwrap().text(), "In stock: 5");
}

// -------------------------------------------------------- Selectors list

#[test]
fn selectors_index_slice_and_properties() {
    let dom = parse("<div><p>1</p><p>2</p><p>3</p></div>");
    let page = page(&dom);
    let paragraphs = Selectors::new(page.css("p").expect("paragraphs"));

    assert_eq!(paragraphs.length(), 3);
    assert_eq!(paragraphs.len(), 3);
    assert!(!paragraphs.is_empty());
    assert_eq!(paragraphs.first().expect("first").text(), "1");
    assert_eq!(paragraphs.last().expect("last").text(), "3");
    assert_eq!(paragraphs.getitem(0).expect("index 0").text(), "1");
    assert_eq!(paragraphs.getitem(-1).expect("index -1").text(), "3");
    assert!(paragraphs.getitem(3).is_err());

    let head = paragraphs
        .getitem_slice(Some(0), Some(2), 1)
        .expect("slice");
    assert_eq!(head.len(), 2);
    assert_eq!(head.last().expect("last of slice").text(), "2");

    let reversed = paragraphs.getitem_slice(None, None, -1).expect("reverse");
    assert_eq!(reversed.len(), 3);
    assert_eq!(reversed.first().expect("first of reverse").text(), "3");
}

#[test]
fn selectors_css_and_xpath_flatten() {
    let dom = parse("<div><p>A</p><span>B</span></div><section><p>C</p></section>");
    let page = page(&dom);
    let blocks = Selectors::new(page.css("div").expect("divs"));
    assert_eq!(blocks.css("p").expect("css flatten").len(), 1);
    assert_eq!(
        blocks.xpath(".//span", &[]).expect("xpath flatten").len(),
        1
    );
    assert_eq!(blocks.xpath(".//missing", &[]).expect("empty").len(), 0);
}

#[test]
fn selectors_re_and_re_first_flatten() {
    let dom = parse("<div><p>a1 b2</p><p>c3 d4</p></div>");
    let page = page(&dom);
    let paragraphs = Selectors::new(page.css("p").expect("paragraphs"));
    let matches = paragraphs
        .re(RegexPattern::Text("[a-z][0-9]"), RegexOptions::default())
        .expect("re");
    assert_eq!(matches, ["a1", "b2", "c3", "d4"]);

    let first_match = paragraphs
        .re_first(RegexPattern::Text("[a-z][0-9]"), RegexOptions::default())
        .expect("re_first");
    assert_eq!(first_match.as_deref(), Some("a1"));

    let empty = Selectors::new(Vec::new());
    assert!(empty
        .re_first(RegexPattern::Text("[a-z][0-9]"), RegexOptions::default())
        .expect("empty re_first")
        .is_none());
}

#[test]
fn selectors_search_and_filter() {
    let dom = parse(concat!(
        "<div>",
        "<p class=\"highlight\">Important</p>",
        "<p>Regular</p>",
        "<p class=\"highlight\">Also important</p>",
        "</div>"
    ));
    let page = page(&dom);
    let paragraphs = Selectors::new(page.css("p").expect("paragraphs"));

    let highlighted = paragraphs.filter(|item| item.has_class("highlight"));
    assert_eq!(highlighted.len(), 2);

    let regular = paragraphs.search(|item| item.text() == "Regular");
    assert_eq!(regular.expect("regular").text(), "Regular");
    assert!(paragraphs.search(|item| item.text() == "missing").is_none());

    let all = paragraphs.filter(|_| true);
    assert_eq!(all.len(), paragraphs.len());
    assert_eq!(Selectors::new(Vec::new()).filter(|_| true).len(), 0);

    let chained = paragraphs
        .filter(|item| !item.text().is_empty())
        .filter(|item| !item.has_class("missing"));
    assert_eq!(chained.len(), 3);
}

#[test]
fn selectors_get_and_getall() {
    let dom = parse("<div><p>1</p><p>2</p></div>");
    let page = page(&dom);
    let paragraphs = Selectors::new(page.css("p").expect("paragraphs"));
    assert_eq!(paragraphs.get().as_deref(), Some("<p>1</p>"));
    assert_eq!(paragraphs.get_or("default"), "<p>1</p>");
    assert_eq!(paragraphs.getall(), vec!["<p>1</p>", "<p>2</p>"]);

    let empty = Selectors::new(Vec::new());
    assert!(empty.get().is_none());
    assert_eq!(empty.get_or("default"), "default");
    assert!(empty.getall().is_empty());
}

// ------------------------------------------- selector generation (mixins)

#[test]
fn generated_selectors_keep_id_shortcuts() {
    let html = concat!(
        "<html><body>",
        "<section id=\"target\"><p>A</p><p>B</p></section>",
        "<section>C</section>",
        "</body></html>"
    );
    let dom = parse(html);
    let page = page(&dom);
    let section = first(&dom, "#target");
    assert_eq!(
        generate_css_selector(&dom, section.element_id().unwrap()).unwrap(),
        "#target"
    );
    assert_eq!(
        generate_full_css_selector(&dom, section.element_id().unwrap()).unwrap(),
        "body > #target"
    );
    assert_eq!(
        generate_xpath_selector(&dom, section.element_id().unwrap()).unwrap(),
        "//*[@id='target']"
    );
    assert_eq!(
        generate_full_xpath_selector(&dom, section.element_id().unwrap()).unwrap(),
        "//body/*[@id='target']"
    );

    let paragraph = first(&dom, "#target > p:first-of-type");
    let id = paragraph.element_id().unwrap();
    assert_eq!(
        generate_css_selector(&dom, id).unwrap(),
        "#target > p:nth-of-type(1)"
    );
    assert_eq!(
        generate_full_css_selector(&dom, id).unwrap(),
        "body > #target > p:nth-of-type(1)"
    );
    assert_eq!(
        generate_xpath_selector(&dom, id).unwrap(),
        "//*[@id='target']/p[1]"
    );
    let full_xpath = generate_full_xpath_selector(&dom, id).unwrap();
    assert_eq!(full_xpath, "//body/*[@id='target']/p[1]");

    for generated in [
        generate_css_selector(&dom, id).unwrap(),
        generate_full_css_selector(&dom, id).unwrap(),
    ] {
        let matches = page.css(&generated).expect("generated css");
        assert_eq!(matches.len(), 1, "generated css {generated}");
    }
    for generated in [
        generate_xpath_selector(&dom, id).unwrap(),
        generate_full_xpath_selector(&dom, id).unwrap(),
    ] {
        let matches = page.xpath(&generated, &[]).expect("generated xpath");
        assert_eq!(matches.len(), 1, "generated xpath {generated}");
    }
}

// ------------------------------------------------------ css_to_xpath

#[test]
fn css_to_xpath_matches_cssselect_output() {
    let cases = [
        ("div", "descendant-or-self::div"),
        ("*", "descendant-or-self::*"),
        ("#main", "descendant-or-self::*[@id = 'main']"),
        (
            ".a",
            "descendant-or-self::*[@class and contains(concat(' ', normalize-space(@class), ' '), ' a ')]",
        ),
        ("div p", "descendant-or-self::div/descendant-or-self::*/p"),
        ("div > p", "descendant-or-self::div/p"),
        (
            "div + p",
            "descendant-or-self::div/following-sibling::*[(self::p) and (position() = 1)]",
        ),
        ("div ~ p", "descendant-or-self::div/following-sibling::p"),
        ("a[href]", "descendant-or-self::a[@href]"),
        ("a[href=\"/x\"]", "descendant-or-self::a[@href = '/x']"),
        (
            "a[href*=\"x\"]",
            "descendant-or-self::a[@href and contains(@href, 'x')]",
        ),
        ("p::text", "descendant-or-self::p/text()"),
        ("a::attr(href)", "descendant-or-self::a/@href"),
        ("h1, h2", "descendant-or-self::h1 | descendant-or-self::h2"),
    ];
    for (query, expected) in cases {
        assert_eq!(css_to_xpath(query).expect(query), expected, "css {query}");
    }

    for unsupported in [
        "",
        "p, )",
        "p:not(a b)",
        "p:visible",
        "::before",
        "*:first-of-type",
    ] {
        assert!(
            css_to_xpath(unsupported).is_err(),
            "{unsupported} should be reported as unsupported"
        );
    }
}
