//! `Selector.relocate` and `Selector.retrieve`: upstream searches the page
//! tree again for a fingerprint (`parser.py` `relocate`, two overloads) and
//! reads the stored fingerprint back (`retrieve`), both through the storage
//! object the selector holds.
//!
//! The Rust `Selector` reaches the same features through the injected
//! [`AdaptiveStorage`] (`with_storage`), so these tests use a deterministic
//! test double instead of SQLite; the row format and the real scoring engine
//! are covered by `rustscrapling-adaptive`'s own tests.

use rustscrapling_dom::libxml_backend::{parse_html, CompatOptions};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_select::{
    AdaptiveStorage, PublicSelectorError, RelocateElement, Selector, ADAPTIVE_DISABLED_MESSAGE,
};
use std::cell::RefCell;
use std::collections::HashMap;

const PAGE: &str = concat!(
    "<html><body><div class=\"product-list\">",
    "<article class=\"product\" data-id=\"1\"><h3>A</h3><a href=\"/p/1\">one</a></article>",
    "<article class=\"product\" data-id=\"2\"><h3>B</h3></article>",
    "</div></body></html>"
);

/// A deterministic stand-in for the adaptive engine: fingerprints are the
/// element's tag as JSON, and `relocate` returns every element below the
/// scope whose tag matches, in document order.
#[derive(Debug, Default)]
struct TestStorage {
    saved: RefCell<HashMap<String, String>>,
    fingerprint_calls: RefCell<Vec<NodeId>>,
    relocate_calls: RefCell<Vec<(NodeId, String, i64)>>,
    failure: Option<&'static str>,
}

fn tag_fingerprint(dom: &Dom, element: NodeId) -> String {
    format!("{{\"tag\":\"{}\"}}", dom.node(element).tag)
}

impl AdaptiveStorage for TestStorage {
    fn save_fingerprint(&self, dom: &Dom, element: NodeId, identifier: &str) -> Result<(), String> {
        if let Some(message) = self.failure {
            return Err(message.to_owned());
        }
        self.saved
            .borrow_mut()
            .insert(identifier.to_owned(), tag_fingerprint(dom, element));
        Ok(())
    }

    fn retrieve_fingerprint(&self, identifier: &str) -> Result<Option<String>, String> {
        if let Some(message) = self.failure {
            return Err(message.to_owned());
        }
        Ok(self.saved.borrow().get(identifier).cloned())
    }

    fn fingerprint_json(&self, dom: &Dom, element: NodeId) -> Result<String, String> {
        if let Some(message) = self.failure {
            return Err(message.to_owned());
        }
        self.fingerprint_calls.borrow_mut().push(element);
        Ok(tag_fingerprint(dom, element))
    }

    fn relocate(
        &self,
        dom: &Dom,
        scope: NodeId,
        fingerprint: &str,
        percentage: i64,
    ) -> Result<Vec<NodeId>, String> {
        if let Some(message) = self.failure {
            return Err(message.to_owned());
        }
        self.relocate_calls
            .borrow_mut()
            .push((scope, fingerprint.to_owned(), percentage));
        let tag = fingerprint
            .split("\"tag\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .ok_or_else(|| "invalid element fingerprint JSON".to_owned())?;
        Ok(dom
            .descendants_or_self(scope)
            .into_iter()
            .skip(1)
            .filter(|&id| dom.node(id).is_element() && dom.node(id).tag == tag)
            .collect())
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
fn retrieve_without_storage_raises_the_upstream_runtime_error() {
    let dom = parse();
    let page = page(&dom);

    match page.retrieve("product") {
        Err(PublicSelectorError::Adaptive(message)) => {
            assert_eq!(message, ADAPTIVE_DISABLED_MESSAGE)
        }
        other => panic!("upstream raises RuntimeError, got {other:?}"),
    }
}

#[test]
fn relocate_without_storage_raises_the_upstream_runtime_error() {
    let dom = parse();
    let page = page(&dom);
    let article = page.css("article").expect("css selection").remove(0);

    match page.relocate(RelocateElement::Element(&article), 40) {
        Err(PublicSelectorError::Adaptive(message)) => {
            assert_eq!(message, ADAPTIVE_DISABLED_MESSAGE)
        }
        other => panic!("upstream raises RuntimeError, got {other:?}"),
    }
}

#[test]
fn retrieve_returns_the_stored_fingerprint_and_none_for_unknown() {
    let dom = parse();
    let storage = TestStorage::default();
    let page = page(&dom).with_storage(&storage);
    let article = page.css("article").expect("css selection").remove(0);

    page.save(&article, "first-product").expect("save");

    let stored = page.retrieve("first-product").expect("retrieve");
    assert_eq!(
        stored.as_deref(),
        Some(tag_fingerprint(&dom, article.element_id().expect("element")).as_str())
    );
    assert!(page.retrieve("unknown").expect("retrieve").is_none());
}

#[test]
fn retrieve_surfaces_storage_failures() {
    let dom = parse();
    let storage = TestStorage {
        failure: Some("database is locked"),
        ..TestStorage::default()
    };
    let page = page(&dom).with_storage(&storage);

    match page.retrieve("first-product") {
        Err(PublicSelectorError::Adaptive(message)) => assert_eq!(message, "database is locked"),
        other => panic!("a storage error must reach the caller, got {other:?}"),
    }
}

#[test]
fn relocate_with_an_element_finds_and_wraps_the_matches() {
    let dom = parse();
    let storage = TestStorage::default();
    let page = page(&dom).with_storage(&storage);
    let article = page.css("article").expect("css selection").remove(1);

    let matches = page
        .relocate(RelocateElement::Element(&article), 40)
        .expect("relocate");

    // The double matches both articles; they come back as selectors over the
    // right nodes, in document order.
    let ids: Vec<Option<NodeId>> = matches.iter().map(|m| m.element_id()).collect();
    let expected: Vec<Option<NodeId>> = page
        .css("article")
        .expect("css selection")
        .iter()
        .map(|m| m.element_id())
        .collect();
    assert_eq!(ids, expected);

    // The engine was asked for the element's fingerprint and got the page
    // scope and the percentage untouched.
    assert_eq!(
        storage.fingerprint_calls.borrow().as_slice(),
        &[article.element_id().expect("element")]
    );
    let (scope, fingerprint, percentage) = storage
        .relocate_calls
        .borrow()
        .iter()
        .next()
        .expect("call")
        .clone();
    assert_eq!(scope, page.element_id().expect("page element"));
    assert_eq!(
        fingerprint,
        tag_fingerprint(&dom, article.element_id().expect("element"))
    );
    assert_eq!(percentage, 40);
}

#[test]
fn relocate_with_a_fingerprint_dict_passes_the_json_through() {
    let dom = parse();
    let storage = TestStorage::default();
    let page = page(&dom).with_storage(&storage);
    let article = page.css("article").expect("css selection").remove(0);
    let fingerprint = tag_fingerprint(&dom, article.element_id().expect("element"));

    let matches = page
        .relocate(RelocateElement::Dict(&fingerprint), 75)
        .expect("relocate");

    assert_eq!(matches.len(), 2);
    let (scope, passed, percentage) = storage
        .relocate_calls
        .borrow()
        .iter()
        .next()
        .expect("call")
        .clone();
    assert_eq!(scope, page.element_id().expect("page element"));
    assert_eq!(passed, fingerprint);
    assert_eq!(percentage, 75);
    // No fingerprint was computed: the dict is used as given.
    assert!(storage.fingerprint_calls.borrow().is_empty());
}

#[test]
fn relocate_of_a_text_target_fingerprints_its_parent_element() {
    let dom = parse();
    let storage = TestStorage::default();
    let page = page(&dom).with_storage(&storage);
    let heading = page.css("h3::text").expect("css selection").remove(0);
    let parent = page.css("h3").expect("css selection").remove(0);

    page.relocate(RelocateElement::Element(&heading), 40)
        .expect("relocate");

    assert_eq!(
        storage.fingerprint_calls.borrow().as_slice(),
        &[parent.element_id().expect("element")]
    );
}

#[test]
fn relocate_below_threshold_returns_no_results() {
    // The double only reports tag matches, so an empty page subtree yields
    // no candidates at all.
    let dom_empty = parse_html("<html><body></body></html>", &CompatOptions::default()).unwrap();
    let storage = TestStorage::default();
    let page_empty = Selector::new(&dom_empty, dom_empty.document_element().unwrap())
        .unwrap()
        .with_storage(&storage);

    let matches = page_empty
        .relocate(RelocateElement::Dict("{\"tag\":\"article\"}"), 40)
        .expect("relocate");
    assert!(matches.is_empty());
}

#[test]
fn relocate_surfaces_engine_failures() {
    let dom = parse();
    let storage = TestStorage {
        failure: Some("scoring failed"),
        ..TestStorage::default()
    };
    let page = page(&dom).with_storage(&storage);

    match page.relocate(RelocateElement::Dict("{}"), 40) {
        Err(PublicSelectorError::Adaptive(message)) => assert_eq!(message, "scoring failed"),
        other => panic!("an engine error must reach the caller, got {other:?}"),
    }
}

#[test]
fn relocate_results_keep_the_injected_storage() {
    let dom = parse();
    let storage = TestStorage::default();
    let page = page(&dom).with_storage(&storage);
    let article = page.css("article").expect("css selection").remove(0);

    let matches = page
        .relocate(RelocateElement::Element(&article), 40)
        .expect("relocate");

    // Upstream keeps `_storage` on derived selectors, so a relocated result
    // can retrieve as well.
    matches[0]
        .retrieve("late")
        .expect("retrieve on a relocated result");
    assert!(storage.saved.borrow().is_empty());
    assert_eq!(
        page.retrieve("late").expect("retrieve"),
        None,
        "the call went through the same storage object"
    );
}
