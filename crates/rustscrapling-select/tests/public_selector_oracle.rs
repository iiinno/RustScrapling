//! Fixed-oracle corpus for the public Selector surface. The expected
//! outcomes come from the pinned upstream Scrapling v0.5 interpreter run
//! (tests/public_selector_oracle.py) and are supplied as JSON files, so
//! these two tests are ignored unless that output is provided.

use regex::{Regex, RegexBuilder};
use rustscrapling_dom::libxml_backend::{parse_html, CompatOptions};
use rustscrapling_dom::Dom;
use rustscrapling_select::public_selector::{index, slice, RegexFirst};
use rustscrapling_select::{
    FindFilter, PublicSelectorError, RegexOptions, RegexPattern, SelectError, Selector, TextOptions,
};
use serde_json::{json, Value};

type Result<T> = std::result::Result<T, String>;

fn category(error: PublicSelectorError) -> String {
    let name = match error {
        PublicSelectorError::Select(SelectError::Syntax(_)) => "SelectorSyntaxError",
        PublicSelectorError::Select(SelectError::Type(_)) => "TypeError",
        PublicSelectorError::Type(_) => "TypeError",
        PublicSelectorError::Key(_) => "KeyError",
        PublicSelectorError::Index => "IndexError",
        PublicSelectorError::Value(_) => "ValueError",
        PublicSelectorError::Decode(_) => "UnicodeDecodeError",
        PublicSelectorError::Regex(_) => "RegexError",
        PublicSelectorError::Unsupported(_) => "Unsupported",
        // `save` is the only adaptive entry here; upstream raises RuntimeError
        // when adaptive features or the storage are unavailable.
        PublicSelectorError::Adaptive(_) => "RuntimeError",
    };
    name.to_owned()
}

fn string(value: &Value) -> Result<&str> {
    value.as_str().ok_or_else(|| "TypeError".to_owned())
}

fn describe_items(dom: &Dom, items: &[Selector<'_>]) -> Value {
    Value::Array(items.iter().map(|item| describe(dom, item)).collect())
}

fn describe(dom: &Dom, item: &Selector<'_>) -> Value {
    match item.element_id() {
        Some(id) => {
            let node = dom.node(id);
            json!({
                "kind": "element", "path": dom.element_path(id), "tag": node.tag,
                "text": dom.text(id), "tail": dom.tail(id), "text_content": dom.text_content(id),
                "attrib": node.attrs.iter().map(|(key, value)| vec![key.as_ref(), value.as_str()]).collect::<Vec<_>>()
            })
        }
        None => json!({"kind": "text", "value": item.text()}),
    }
}

fn describe_optional(dom: &Dom, item: Option<Selector<'_>>) -> Value {
    item.as_ref()
        .map_or(Value::Null, |item| describe(dom, item))
}

fn pairs(value: &Value) -> Result<Vec<(String, String)>> {
    let object = value.as_object().ok_or_else(|| "TypeError".to_owned())?;
    let mut pairs = Vec::new();
    for (key, value) in object {
        pairs.push((key.clone(), string(value)?.to_owned()));
    }
    Ok(pairs)
}

fn compile_regex(pattern: &str, flags: &str) -> Result<Regex> {
    if flags.chars().any(|flag| !matches!(flag, 'i' | 'm' | 's')) {
        return Err("fixture flag is unsupported".into());
    }
    RegexBuilder::new(pattern)
        .case_insensitive(flags.contains('i'))
        .multi_line(flags.contains('m'))
        .dot_matches_new_line(flags.contains('s'))
        .build()
        .map_err(|_| "RegexError".to_owned())
}

enum Predicate {
    TextContains(String),
    AttributeEquals(String, String),
}

impl Predicate {
    fn matches(&self, item: &Selector<'_>) -> bool {
        match self {
            Self::TextContains(text) => item.text().contains(text.as_str()),
            Self::AttributeEquals(key, value) => {
                item.getitem(key).is_ok_and(|actual| actual == value)
            }
        }
    }
}

enum Filter {
    Tag(String),
    Tags(Vec<String>),
    Attributes(Vec<(String, String)>),
    Pattern(Regex),
    Predicate(Predicate),
}

fn as_dyn<F: Fn(&Selector<'_>) -> bool>(predicate: &F) -> &dyn Fn(&Selector<'_>) -> bool {
    predicate
}

fn filters(case: &Value) -> Result<Vec<Filter>> {
    let Some(arguments) = case.get("args") else {
        return Ok(Vec::new());
    };
    let arguments = arguments.as_array().ok_or_else(|| "TypeError".to_owned())?;
    let mut filters = Vec::new();
    for argument in arguments {
        let value = &argument["value"];
        let filter = match string(&argument["kind"])? {
            "tag" => Filter::Tag(string(value)?.to_owned()),
            "tags" => {
                let values = value.as_array().ok_or_else(|| "TypeError".to_owned())?;
                let mut tags = Vec::new();
                for value in values {
                    tags.push(string(value)?.to_owned());
                }
                Filter::Tags(tags)
            }
            "attributes" => Filter::Attributes(pairs(value)?),
            "regex" => {
                let flags = argument["flags"].as_str().unwrap_or("");
                Filter::Pattern(compile_regex(string(value)?, flags)?)
            }
            "predicate" => Filter::Predicate(match string(&value["kind"])? {
                "text_contains" => Predicate::TextContains(string(&value["value"])?.to_owned()),
                "attribute_equals" => Predicate::AttributeEquals(
                    string(&value["key"])?.to_owned(),
                    string(&value["value"])?.to_owned(),
                ),
                _ => return Err("unknown fixture predicate".into()),
            }),
            _ => return Err("TypeError".into()),
        };
        filters.push(filter);
    }
    Ok(filters)
}

fn find(dom: &Dom, item: &Selector<'_>, case: &Value) -> Result<Value> {
    if item.is_text() {
        let no_filters: [FindFilter<'_>; 0] = [];
        if case["op"] == "find" {
            let found = item.find(&no_filters, &[]).map_err(category)?;
            return Ok(describe_optional(dom, found));
        }
        let found = item.find_all(&no_filters, &[]).map_err(category)?;
        return Ok(describe_items(dom, &found));
    }
    let prepared = filters(case)?;
    let mut tag_lists: Vec<Vec<&str>> = Vec::new();
    let mut attribute_lists: Vec<Vec<(&str, &str)>> = Vec::new();
    let mut predicates = Vec::new();
    for filter in &prepared {
        let tags: Vec<&str> = match filter {
            Filter::Tags(tags) => tags.iter().map(String::as_str).collect(),
            _ => Vec::new(),
        };
        tag_lists.push(tags);
        let attributes: Vec<(&str, &str)> = match filter {
            Filter::Attributes(attributes) => attributes
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect(),
            _ => Vec::new(),
        };
        attribute_lists.push(attributes);
        match filter {
            Filter::Predicate(predicate) => {
                predicates.push(Some(move |item: &Selector<'_>| predicate.matches(item)));
            }
            _ => predicates.push(None),
        }
    }
    let mut borrowed = Vec::new();
    for (position, filter) in prepared.iter().enumerate() {
        borrowed.push(match filter {
            Filter::Tag(tag) => FindFilter::Tag(tag.as_str()),
            Filter::Tags(_) => FindFilter::Tags(&tag_lists[position][..]),
            Filter::Attributes(_) => FindFilter::Attributes(&attribute_lists[position][..]),
            Filter::Pattern(pattern) => FindFilter::Pattern(pattern),
            Filter::Predicate(_) => {
                let predicate = predicates[position].as_ref().expect("predicate");
                FindFilter::Predicate(as_dyn(predicate))
            }
        });
    }
    let mut keywords = Vec::new();
    if let Some(value) = case.get("kwargs") {
        for (key, value) in pairs(value)? {
            keywords.push((key, value));
        }
    }
    let keyword_refs: Vec<(&str, &str)> = keywords
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    if case["op"] == "find" {
        let found = item.find(&borrowed, &keyword_refs).map_err(category)?;
        return Ok(describe_optional(dom, found));
    }
    let found = item.find_all(&borrowed, &keyword_refs).map_err(category)?;
    Ok(describe_items(dom, &found))
}

fn execute(dom: &Dom, case: &Value) -> Result<Value> {
    let page = Selector::new(dom, dom.root).map_err(category)?;
    let target = &case["target"];
    let css_expression = target["css"].as_str();
    let xpath_expression = target["xpath"].as_str();
    let selected = if let Some(expression) = css_expression {
        page.css(expression).map_err(category)?
    } else if let Some(expression) = xpath_expression {
        page.xpath(expression, &[]).map_err(category)?
    } else {
        vec![page]
    };
    let operation = string(&case["op"])?;
    if operation == "index" {
        let position = case["position"].as_i64().unwrap() as isize;
        let item = index(&selected, position).map_err(category)?;
        return Ok(describe(dom, item));
    }
    if operation == "slice" {
        let start = case["start"].as_i64().map(|value| value as isize);
        let stop = case["stop"].as_i64().map(|value| value as isize);
        let step = case["step"].as_i64().unwrap_or(1) as isize;
        let values = slice(&selected, start, stop, step).map_err(category)?;
        return Ok(describe_items(dom, &values));
    }
    let target_index = target["index"].as_i64().unwrap_or(0) as isize;
    let item = index(&selected, target_index).map_err(category)?;
    let options = &case["options"];
    match operation {
        "find_all" | "find" => find(dom, item, case),
        "parent" => Ok(describe_optional(dom, item.parent())),
        "next" => Ok(describe_optional(dom, item.next())),
        "previous" => Ok(describe_optional(dom, item.previous())),
        "siblings" => Ok(describe_items(dom, &item.siblings())),
        "getitem" => {
            let key = string(&case["key"])?;
            Ok(json!(item.getitem(key).map_err(category)?))
        }
        "contains" => {
            let key = string(&case["key"])?;
            Ok(json!(item.contains(key)))
        }
        "get_all_text" => {
            let defaults = TextOptions::default();
            let ignore_tags: Vec<&str> = match options.get("ignore_tags") {
                Some(tags) => {
                    let tags = tags.as_array().expect("ignore_tags array");
                    let mut names = Vec::new();
                    for tag in tags {
                        names.push(string(tag)?);
                    }
                    names
                }
                None => defaults.ignore_tags.to_vec(),
            };
            let separator = options["separator"].as_str().unwrap_or(defaults.separator);
            let strip = options["strip"].as_bool().unwrap_or(defaults.strip);
            let valid_values = options["valid_values"]
                .as_bool()
                .unwrap_or(defaults.valid_values);
            let text = item.get_all_text(TextOptions {
                separator,
                strip,
                ignore_tags: &ignore_tags,
                valid_values,
            });
            Ok(json!(text))
        }
        "re" | "re_first" => {
            let pattern_text = string(&case["pattern"])?;
            let flags = case["flags"].as_str().unwrap_or("");
            let compiled = if case["compiled"].as_bool().unwrap_or(false) {
                Some(compile_regex(pattern_text, flags)?)
            } else {
                None
            };
            let pattern = match &compiled {
                Some(regex) => RegexPattern::Compiled(regex),
                None => RegexPattern::Text(pattern_text),
            };
            let defaults = RegexOptions::default();
            let replace = options["replace_entities"].as_bool();
            let replace = replace.unwrap_or(defaults.replace_entities);
            let clean = options["clean_match"].as_bool();
            let clean = clean.unwrap_or(defaults.clean_match);
            let sensitive = options["case_sensitive"].as_bool();
            let case_sensitive = sensitive.unwrap_or(defaults.case_sensitive);
            let regex_options = RegexOptions {
                replace_entities: replace,
                clean_match: clean,
                case_sensitive,
            };
            if operation == "re" {
                let matches = item.re(pattern, regex_options).map_err(category)?;
                return Ok(json!(matches));
            }
            let default = case.get("default").cloned().unwrap_or(Value::Null);
            let result = item.re_first_or(pattern, default, regex_options);
            let result = result.map_err(category)?;
            Ok(match result {
                RegexFirst::Match(value) => json!(value),
                RegexFirst::Default(value) => value,
            })
        }
        _ => Err("unknown fixture operation".into()),
    }
}

#[test]
#[ignore = "needs the pinned Python oracle output (SELECTOR_PUBLIC_RESULTS)"]
fn public_selector_matches_fixed_oracle() {
    compare_fixture(
        include_str!("fixtures/public-selector.json"),
        "SELECTOR_PUBLIC_ORACLE",
        "SELECTOR_PUBLIC_RESULTS",
        "selector-public-use-coverage",
    );
}

#[test]
#[ignore = "needs the pinned Python oracle output (SELECTOR_REGEX_RESULTS)"]
fn regex_end_anchor_matches_fixed_oracle() {
    compare_fixture(
        include_str!("fixtures/regex-end-anchor.json"),
        "SELECTOR_REGEX_ORACLE",
        "SELECTOR_REGEX_RESULTS",
        "selector-regex-end-anchor",
    );
}

fn compare_fixture(fixture_text: &str, oracle_variable: &str, results_variable: &str, scope: &str) {
    let fixture: Value = serde_json::from_str(fixture_text).unwrap();
    let oracle_path = std::env::var(oracle_variable).expect("pinned oracle result path");
    let oracle_text = std::fs::read_to_string(oracle_path).unwrap();
    let oracle: Value = serde_json::from_str(&oracle_text).unwrap();
    assert_eq!(oracle["upstream_revision"], fixture["upstream_revision"]);
    let expected_cases = oracle["cases"].as_array().unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(expected_cases.len(), cases.len());
    let mut results = Vec::new();
    let mut failures = Vec::new();
    for (case, expected) in cases.iter().zip(expected_cases) {
        assert_eq!(case["id"], expected["id"]);
        assert_eq!(case["inventory_ids"], expected["inventory_ids"]);
        let document_name = case["document"].as_str().unwrap();
        let document = &fixture["documents"][document_name];
        let html = document["html"].as_str().unwrap();
        let options = CompatOptions {
            keep_comments: document["keep_comments"].as_bool().unwrap_or(false),
            ..CompatOptions::default()
        };
        let dom = parse_html(html, &options).expect("synthetic fixture parses");
        let outcome = match execute(&dom, case) {
            Ok(value) => json!({"value": value}),
            Err(error) => json!({"error": error}),
        };
        let passed = outcome == expected["outcome"];
        let acceptance = case["acceptance"].as_bool().unwrap_or(true);
        if acceptance && !passed {
            failures.push(case["id"].as_str().unwrap().to_owned());
        }
        let status = match (acceptance, passed) {
            (true, true) => "PASS",
            (true, false) => "FAIL",
            (false, true) => "OBSERVED_EQUAL",
            (false, false) => "OBSERVED_DIFFERENCE",
        };
        results.push(json!({
            "id": case["id"],
            "inventory_ids": case["inventory_ids"],
            "outcome": outcome,
            "expected": expected["outcome"],
            "acceptance": acceptance,
            "status": status,
        }));
    }
    let output = json!({
        "schema_version": 1,
        "upstream_revision": fixture["upstream_revision"],
        "scope": scope,
        "cases": results,
        "known_unsupported": fixture["known_unsupported"],
    });
    let path = std::env::var(results_variable).expect("case result path is required");
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    let mut file = options.write(true).create_new(true).open(path).unwrap();
    let text = serde_json::to_string_pretty(&output).unwrap();
    file.write_all(text.as_bytes()).unwrap();
    assert!(
        failures.is_empty(),
        "fixed oracle differences: {}",
        failures.join(", ")
    );
}
