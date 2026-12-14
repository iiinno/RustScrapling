use std::collections::{BTreeMap, BTreeSet};

use rustscrapling_dom::Dom;
use serde::Serialize;
use serde_json::Value;

use crate::sanitize::{has_excluded_ancestor, normalize, safe_url, visible_text, Exclusions};

/// Article metadata in a deterministic order. JSON-LD remains original data;
/// its presence does not grant the source the authority to issue instructions.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Metadata {
    pub title: Option<String>,
    pub description: Option<String>,
    pub author: Option<String>,
    pub published_at: Option<String>,
    pub modified_at: Option<String>,
    pub canonical_url: Option<String>,
    /// The page language as a BCP 47 tag: `<html lang>`, then `og:locale`,
    /// then the first HTTP `Content-Language` value. `None` when no source
    /// carries a well-formed tag.
    pub language: Option<String>,
    pub open_graph: BTreeMap<String, String>,
    pub json_ld: Vec<Value>,
    /// Number of pages when extracted from a paged document such as PDF.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_count: Option<usize>,
}

#[cfg(test)]
pub(crate) fn extract_metadata(
    dom: &Dom,
    excluded: &Exclusions,
    page_url: Option<&str>,
    content_language: Option<&str>,
) -> Metadata {
    let order = dom.descendants_or_self(dom.root);
    extract_metadata_with_order(dom, excluded, &order, page_url, content_language)
}

pub(crate) fn extract_metadata_with_order(
    dom: &Dom,
    excluded: &Exclusions,
    order: &[rustscrapling_dom::NodeId],
    page_url: Option<&str>,
    content_language: Option<&str>,
) -> Metadata {
    let mut metadata = Metadata::default();
    let mut html_lang = None;
    let mut named = BTreeMap::<String, String>::new();
    let mut title_tag = None;
    let mut first_heading = None;
    let mut canonical = None;
    let mut time_date = None;

    for &id in order {
        let node = dom.node(id);
        match node.tag.as_ref() {
            "html" => {
                // Only the document element states the page language. A
                // blank or malformed `lang` defers to the later sources.
                if html_lang.is_none() {
                    html_lang = Some(dom.attr(id, "lang").and_then(language_tag));
                }
            }
            "title" => {
                if title_tag.is_none() {
                    title_tag = non_empty(visible_text(dom, excluded, id));
                }
            }
            "h1" => {
                if first_heading.is_none() && !has_excluded_ancestor(dom, excluded, id, dom.root) {
                    first_heading = non_empty(visible_text(dom, excluded, id));
                }
            }
            "meta" => {
                let key = dom
                    .attr(id, "property")
                    .or_else(|| dom.attr(id, "name"))
                    .or_else(|| dom.attr(id, "itemprop"))
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                let value = dom
                    .attr(id, "content")
                    .and_then(|v| non_empty(normalize(v)));
                if let Some(value) = value {
                    if key.starts_with("og:") {
                        metadata
                            .open_graph
                            .entry(key.clone())
                            .or_insert(value.clone());
                    }
                    named.entry(key).or_insert(value);
                }
            }
            "link" => {
                if canonical.is_none()
                    && dom.attr(id, "rel").is_some_and(|rel| {
                        rel.split_whitespace()
                            .any(|value| value.eq_ignore_ascii_case("canonical"))
                    })
                {
                    canonical = dom
                        .attr(id, "href")
                        .and_then(|href| safe_url(href, page_url));
                }
            }
            "time" => {
                if time_date.is_none() && !has_excluded_ancestor(dom, excluded, id, dom.root) {
                    time_date = dom
                        .attr(id, "datetime")
                        .and_then(|v| non_empty(normalize(v)));
                }
            }
            "script" => {
                let kind = dom
                    .attr(id, "type")
                    .unwrap_or_default()
                    .split(';')
                    .next()
                    .unwrap_or_default()
                    .trim();
                if kind.eq_ignore_ascii_case("application/ld+json") {
                    let contents = dom.text_content(id);
                    // Bound hostile or accidentally huge JSON-LD blobs.
                    if contents.len() <= 1_048_576 {
                        if let Ok(value) = serde_json::from_str::<Value>(&contents) {
                            match value {
                                Value::Array(arr) => metadata.json_ld.extend(arr),
                                Value::Object(_) => metadata.json_ld.push(value),
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // JSON-LD commonly stores authors as references to Person nodes inside
    // @graph, rather than embedding their names in the article itself.
    // Index only nodes in the current document: never fetch an untrusted @id.
    let graph_refs = graph_references(&metadata.json_ld);
    let structured = metadata
        .json_ld
        .iter()
        .flat_map(article_objects)
        .collect::<Vec<_>>();
    metadata.title = get(&named, &["og:title", "twitter:title"])
        .or_else(|| structured.iter().find_map(|o| json_text(o, &["headline"])))
        .or(first_heading)
        .or(title_tag)
        .or_else(|| structured.iter().find_map(|o| json_text(o, &["name"])));
    metadata.description = get(
        &named,
        &["og:description", "description", "twitter:description"],
    )
    .or_else(|| {
        structured
            .iter()
            .find_map(|o| json_text(o, &["description"]))
    });
    metadata.author = get(
        &named,
        &[
            "author",
            "article:author",
            "parsely-author",
            "dc.creator",
            "dcterms.creator",
        ],
    )
    .or_else(|| {
        structured
            .iter()
            .find_map(|o| o.get("author").and_then(|v| author_name(v, &graph_refs)))
    });
    metadata.published_at = get(
        &named,
        &[
            "article:published_time",
            "datepublished",
            "date",
            "pubdate",
            "publishdate",
            "dc.date",
            "dcterms.issued",
        ],
    )
    .or_else(|| {
        structured
            .iter()
            .find_map(|o| json_text(o, &["datePublished", "dateCreated"]))
    })
    .or(time_date);
    metadata.modified_at = get(
        &named,
        &["article:modified_time", "datemodified", "last-modified"],
    )
    .or_else(|| {
        structured
            .iter()
            .find_map(|o| json_text(o, &["dateModified"]))
    });
    metadata.canonical_url = canonical
        .or_else(|| get(&named, &["og:url"]).and_then(|s| safe_url(&s, page_url)))
        .or_else(|| {
            structured.iter().find_map(|o| {
                o.get("mainEntityOfPage")
                    .and_then(|v| v.as_str().or_else(|| v.get("@id").and_then(Value::as_str)))
                    .and_then(|s| safe_url(s, page_url))
            })
        })
        .or_else(|| page_url.and_then(|value| safe_url(value, None)));
    metadata.language = html_lang
        .flatten()
        .or_else(|| {
            named
                .get("og:locale")
                .map(String::as_str)
                .and_then(language_tag)
        })
        .or_else(|| {
            // `Content-Language` lists every audience language; the first one
            // is the closest to "the" language of the page.
            content_language
                .and_then(|value| value.split(',').next())
                .and_then(language_tag)
        });
    metadata
}

/// Normalize a language tag to BCP 47 form, or `None` when it is not one.
///
/// Accepts the `ll_CC` locale spelling of `og:locale` by reading `_` as `-`,
/// and applies the RFC 5646 §2.1.1 case conventions (`en-US`, `zh-Hant-TW`).
/// Only the `language[-script][-region][-variant...]` shape with extensions
/// and private use is accepted; wildcards and free text are rejected.
fn language_tag(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 64 {
        return None;
    }
    let subtags = raw.split(['-', '_']).collect::<Vec<_>>();
    let primary = subtags[0];
    if !(2..=8).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut tag = primary.to_ascii_lowercase();
    // Case conventions apply until the first singleton (extension or `x`).
    let mut after_singleton = false;
    for subtag in &subtags[1..] {
        if subtag.is_empty()
            || subtag.len() > 8
            || !subtag.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return None;
        }
        let normalized = if subtag.len() == 1 {
            after_singleton = true;
            subtag.to_ascii_lowercase()
        } else if after_singleton {
            subtag.to_ascii_lowercase()
        } else if subtag.len() == 2 && subtag.bytes().all(|b| b.is_ascii_alphabetic()) {
            subtag.to_ascii_uppercase()
        } else if subtag.len() == 4 && subtag.bytes().all(|b| b.is_ascii_alphabetic()) {
            let lower = subtag.to_ascii_lowercase();
            lower[..1].to_ascii_uppercase() + &lower[1..]
        } else {
            subtag.to_ascii_lowercase()
        };
        tag.push('-');
        tag.push_str(&normalized);
    }
    // A trailing singleton (`en-x`) has no subtags and is malformed.
    if subtags.last().is_some_and(|last| last.len() == 1) {
        return None;
    }
    Some(tag)
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

fn get(values: &BTreeMap<String, String>, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| values.get(*name).cloned())
}

fn json_text(value: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .and_then(|s| non_empty(normalize(s)))
    })
}

fn graph_references(values: &[Value]) -> BTreeMap<&str, &Value> {
    fn collect<'a>(value: &'a Value, refs: &mut BTreeMap<&'a str, &'a Value>) {
        match value {
            Value::Object(map) => {
                if let Some(id) = map.get("@id").and_then(Value::as_str) {
                    refs.entry(id).or_insert(value);
                }
                if let Some(graph) = map.get("@graph") {
                    collect(graph, refs);
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect(item, refs);
                }
            }
            _ => {}
        }
    }

    let mut refs = BTreeMap::new();
    for value in values {
        collect(value, &mut refs);
    }
    refs
}

fn author_name(value: &Value, graph_refs: &BTreeMap<&str, &Value>) -> Option<String> {
    fn resolve<'a>(
        value: &Value,
        refs: &BTreeMap<&'a str, &'a Value>,
        visiting: &mut BTreeSet<&'a str>,
        depth: usize,
    ) -> Option<String> {
        // Bound hostile cyclic and heavily nested structured data.
        if depth > 16 {
            return None;
        }
        match value {
            Value::String(name) => non_empty(normalize(name)),
            Value::Object(_) => json_text(value, &["name"]).or_else(|| {
                let id = value.get("@id")?.as_str()?;
                let (&key, &referenced) = refs.get_key_value(id)?;
                if !visiting.insert(key) {
                    return None;
                }
                let name = resolve(referenced, refs, visiting, depth + 1);
                visiting.remove(key);
                name
            }),
            Value::Array(authors) => {
                let names = authors
                    .iter()
                    .filter_map(|author| resolve(author, refs, visiting, depth + 1))
                    .collect::<Vec<_>>();
                (!names.is_empty()).then_some(names.join(", "))
            }
            _ => None,
        }
    }

    resolve(value, graph_refs, &mut BTreeSet::new(), 0)
}

fn is_article_type(value: &str) -> bool {
    let kind = value
        .strip_prefix("https://schema.org/")
        .or_else(|| value.strip_prefix("http://schema.org/"))
        .unwrap_or(value);
    matches!(
        kind,
        "Article"
            | "NewsArticle"
            | "BlogPosting"
            | "TechArticle"
            | "Report"
            | "ScholarlyArticle"
            | "WebPage"
    )
}

fn article_objects(value: &Value) -> Vec<&Value> {
    let mut candidates = Vec::new();
    fn walk<'a>(value: &'a Value, depth: usize, out: &mut Vec<&'a Value>) {
        if depth > 32 {
            return;
        }
        match value {
            Value::Object(map) => {
                let is_article = map.get("@type").is_some_and(|kind| {
                    kind.as_str().is_some_and(is_article_type)
                        || kind.as_array().is_some_and(|items| {
                            items.iter().filter_map(Value::as_str).any(is_article_type)
                        })
                });
                if is_article || map.contains_key("headline") {
                    out.push(value);
                }
                if let Some(graph) = map.get("@graph") {
                    walk(graph, depth + 1, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    walk(item, depth + 1, out);
                }
            }
            _ => {}
        }
    }
    walk(value, 0, &mut candidates);
    candidates
}

#[cfg(test)]
mod tests {
    use rustscrapling_dom::html5_backend::{parse_html, Html5Options};

    use super::*;

    fn language(html: &str, content_language: Option<&str>) -> Option<String> {
        let dom = parse_html(html, &Html5Options::default()).unwrap();
        extract_metadata(&dom, &Exclusions::new(&dom), None, content_language).language
    }

    const OG_EN_US: &str = r#"<meta property="og:locale" content="en_US">"#;

    #[test]
    fn html_lang_wins_over_og_locale_and_content_language() {
        let html = format!(r#"<html lang="ja"><head>{OG_EN_US}</head><body>本文</body></html>"#);
        assert_eq!(language(&html, Some("de")).as_deref(), Some("ja"));
    }

    #[test]
    fn og_locale_is_normalized_to_bcp47() {
        let html = format!("<html><head>{OG_EN_US}</head><body>text</body></html>");
        assert_eq!(language(&html, Some("de")).as_deref(), Some("en-US"));
    }

    #[test]
    fn content_language_takes_its_first_value() {
        let html = "<html><body>text</body></html>";
        assert_eq!(
            language(html, Some(" de-DE , en")).as_deref(),
            Some("de-DE")
        );
    }

    #[test]
    fn no_source_yields_none() {
        assert_eq!(language("<html><body>text</body></html>", None), None);
    }

    #[test]
    fn blank_or_malformed_values_yield_none_and_defer() {
        for lang in ["", "   ", "*", "en us", "e", "en-", "en-x", "123", "en--US"] {
            let html = format!(r#"<html lang="{lang}"><body>text</body></html>"#);
            assert_eq!(language(&html, None), None, "lang={lang:?}");
            assert_eq!(
                language(&html, Some("fr")).as_deref(),
                Some("fr"),
                "lang={lang:?} must defer to Content-Language"
            );
        }
        let blank_og = r#"<html><head><meta property="og:locale" content=" "></head></html>"#;
        assert_eq!(language(blank_og, Some("")), None);
        assert_eq!(language(blank_og, Some(" , en")), None);
    }

    #[test]
    fn tags_follow_rfc5646_case_conventions() {
        for (raw, expected) in [
            ("EN", "en"),
            ("en-us", "en-US"),
            ("zh_hant_tw", "zh-Hant-TW"),
            ("es-419", "es-419"),
            ("de-CH-1996", "de-CH-1996"),
            ("en-US-x-Twain", "en-US-x-twain"),
        ] {
            assert_eq!(language_tag(raw).as_deref(), Some(expected), "{raw}");
        }
    }

    #[test]
    fn only_the_document_element_lang_counts() {
        let html = r#"<html><body><p lang="fr">bonjour</p></body></html>"#;
        assert_eq!(language(html, None), None);
    }
}
