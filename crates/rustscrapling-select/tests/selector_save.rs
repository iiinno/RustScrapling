//! `Selector.save`: upstream stores the element's unique properties through
//! the adaptive storage object the selector holds (`scrapling/parser.py`).
//!
//! The Rust `Selector` gets that storage injected with `with_storage`, so
//! these tests use a recording implementation instead of SQLite; the row the
//! SQLite backend writes is covered by `rustscrapling-adaptive`'s own test.

use rustscrapling_dom::libxml_backend::{parse_html, CompatOptions};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_select::{
    AdaptiveStorage, PublicSelectorError, Selector, ADAPTIVE_DISABLED_MESSAGE,
};
use std::cell::RefCell;

const PAGE: &str = concat!(
    "<html><body><div class=\"product-list\">",
    "<article class=\"product\" data-id=\"1\"><h3>A</h3><a href=\"/p/1\">one</a></article>",
    "<article class=\"product\" data-id=\"2\"><h3>B</h3></article>",
    "</div></body></html>"
);

#[derive(Debug, Default)]
struct Recording {
    calls: RefCell<Vec<(NodeId, String)>>,
    failure: Option<&'static str>,
}

impl AdaptiveStorage for Recording {
    fn save_fingerprint(
        &self,
        _dom: &Dom,
        element: NodeId,
        identifier: &str,
    ) -> Result<(), String> {
        if let Some(message) = self.failure {
            return Err(message.to_owned());
        }
        self.calls
            .borrow_mut()
            .push((element, identifier.to_owned()));
        Ok(())
    }

    // The save tests never call the retrieve/relocate half of the trait.
    fn retrieve_fingerprint(&self, _identifier: &str) -> Result<Option<String>, String> {
        Err("not used in the save tests".to_owned())
    }

    fn fingerprint_json(&self, _dom: &Dom, _element: NodeId) -> Result<String, String> {
        Err("not used in the save tests".to_owned())
    }

    fn relocate(
        &self,
        _dom: &Dom,
        _scope: NodeId,
        _fingerprint: &str,
        _percentage: i64,
    ) -> Result<Vec<NodeId>, String> {
        Err("not used in the save tests".to_owned())
    }
}

fn parse() -> Dom {
    parse_html(PAGE, &CompatOptions::default()).expect("parse HTML")
}

fn page(dom: &Dom) -> Selector<'_> {
    let id = dom.document_element().expect("document element");
    Selector::new(dom, id).expect("page selector")
}

#[test]
fn save_forwards_the_element_and_identifier() {
    let dom = parse();
    let storage = Recording::default();
    let page = page(&dom).with_storage(&storage);
    let products = page.css("article").expect("css selection");
    let article = &products[1];

    page.save(article, "second-product").expect("save");

    let calls = storage.calls.borrow();
    assert_eq!(
        calls.as_slice(),
        &[(
            article.element_id().expect("element"),
            "second-product".to_owned()
        )]
    );
}

#[test]
fn save_surfaces_storage_failures() {
    let dom = parse();
    let storage = Recording {
        failure: Some("database is locked"),
        ..Recording::default()
    };
    let page = page(&dom).with_storage(&storage);
    let article = page.css("article").expect("css selection").remove(0);

    match page.save(&article, "first") {
        Err(PublicSelectorError::Adaptive(message)) => assert_eq!(message, "database is locked"),
        other => panic!("a storage error must reach the caller, got {other:?}"),
    }
}

#[test]
fn save_without_storage_raises_the_upstream_runtime_error() {
    let dom = parse();
    let page = page(&dom);
    let article = page.css("article").expect("css selection").remove(0);

    match page.save(&article, "first") {
        Err(PublicSelectorError::Adaptive(message)) => {
            assert_eq!(message, ADAPTIVE_DISABLED_MESSAGE)
        }
        other => panic!("upstream raises RuntimeError, got {other:?}"),
    }
}

#[test]
fn save_of_a_text_result_uses_its_parent_element() {
    let dom = parse();
    let storage = Recording::default();
    let page = page(&dom).with_storage(&storage);
    let heading = page.css("h3::text").expect("css selection").remove(0);
    assert!(heading.is_text());
    let parent = page.css("h3").expect("css selection").remove(0);

    page.save(&heading, "heading").expect("save");

    assert_eq!(
        storage.calls.borrow().as_slice(),
        &[(parent.element_id().expect("element"), "heading".to_owned())]
    );
}

#[test]
fn save_of_an_attribute_result_uses_the_owner_element() {
    let dom = parse();
    let storage = Recording::default();
    let page = page(&dom).with_storage(&storage);
    let link = page.css("a").expect("css selection").remove(0);
    let href = page.css("a::attr(href)").expect("css selection").remove(0);
    assert!(href.is_text());

    page.save(&href, "link").expect("save");

    assert_eq!(
        storage.calls.borrow().as_slice(),
        &[(link.element_id().expect("element"), "link".to_owned())]
    );
}

#[test]
fn selectors_returned_by_css_keep_the_injected_storage() {
    let dom = parse();
    let storage = Recording::default();
    let page = page(&dom).with_storage(&storage);
    let products = page.css(".product").expect("css selection");
    let heading = products[0].css("h3").expect("css selection").remove(0);

    // Upstream keeps `_storage` on every derived selector, so the child can
    // save as well.
    heading.save(&heading, "heading").expect("save");
    assert_eq!(storage.calls.borrow().len(), 1);
}
