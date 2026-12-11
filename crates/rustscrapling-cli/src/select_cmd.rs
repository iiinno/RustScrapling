//! Local DOM loading, selection, similarity, relocation, selector generation, and output rendering.

use rustscrapling_adaptive::{
    append_audit_log, find_similar, relocate, relocate_with_report, RelocateAuditEntry,
    RelocateDecision, SqliteStorage,
};
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::libxml_backend::{parse_html as parse_libxml, CompatOptions};
use rustscrapling_dom::serialize::outer_html;
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_select::css::css;
use rustscrapling_select::generate::{
    generate_css_selector, generate_full_css_selector, generate_full_xpath_selector,
    generate_xpath_selector,
};
use rustscrapling_select::text_search::{
    find_by_regex, find_by_text, FindByRegexOpts, FindByTextOpts,
};
use rustscrapling_select::xpath::xpath;
use rustscrapling_select::Selection;
use serde_json::json;

use crate::cli_args::{Command, OutputFormat, OutputOptions};

fn load_dom(target: &str, parser: &str) -> Result<Dom, String> {
    let raw = if target == "-" {
        use std::io::Read;
        let mut buf = Vec::new();
        std::io::stdin()
            .take(32 * 1024 * 1024)
            .read_to_end(&mut buf)
            .map_err(|e| format!("reading stdin: {e}"))?;
        buf
    } else if target.starts_with("http://") || target.starts_with("https://") {
        return Err(
            "URL targets arrive with the fetch commands in stage 3; pass a local file for now"
                .into(),
        );
    } else {
        std::fs::read(target).map_err(|e| format!("reading {target}: {e}"))?
    };
    let (content, _) = rustscrapling_http::decode_body_owned(&[], raw, target);
    match parser {
        "compat" => parse_libxml(&content, &CompatOptions::default()),
        "html5" => parse_html5(&content, &Html5Options::default()),
        other => Err(format!("unknown parser '{other}' (compat|html5)")),
    }
}

pub(crate) const DEFAULT_SELECT_TEXT_MAX_CHARS: usize = 500;
pub(crate) const DEFAULT_SELECT_HTML_MAX_CHARS: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectElementMatch {
    path: String,
    text: String,
    text_truncated: bool,
    html: Option<String>,
    html_truncated: bool,
}

#[derive(Clone, Copy, Debug)]
struct SelectRenderOptions {
    include_html: bool,
    text_max_chars: usize,
    html_max_chars: usize,
}

#[derive(Clone)]
enum ResultItem {
    Element(String),
    SelectElement(SelectElementMatch),
    Text(String),
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (s.to_owned(), false);
    }
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    let truncated = chars.next().is_some();
    (prefix, truncated)
}

fn build_select_element(dom: &Dom, id: NodeId, opts: SelectRenderOptions) -> SelectElementMatch {
    let path = dom.element_path(id);
    let normalized_text = normalize_whitespace(&dom.text_content(id));
    let (text, text_truncated) = truncate_chars(&normalized_text, opts.text_max_chars);
    let (html, html_truncated) = if opts.include_html {
        let raw_html = outer_html(dom, id);
        let (h, trunc) = truncate_chars(&raw_html, opts.html_max_chars);
        (Some(h), trunc)
    } else {
        (None, false)
    };
    SelectElementMatch {
        path,
        text,
        text_truncated,
        html,
        html_truncated,
    }
}

fn select_element_json(m: &SelectElementMatch, include_schema_version: bool) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    if include_schema_version {
        obj.insert("schema_version".to_owned(), json!(1));
    }
    obj.insert("kind".to_owned(), json!("element"));
    obj.insert("path".to_owned(), json!(m.path));
    obj.insert("text".to_owned(), json!(m.text));
    obj.insert(
        "truncated".to_owned(),
        json!(m.text_truncated || m.html_truncated),
    );
    if let Some(html) = &m.html {
        obj.insert("html".to_owned(), json!(html));
    }
    serde_json::Value::Object(obj)
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_items(
    command: &str,
    parser: &str,
    items: &[ResultItem],
    truncated: bool,
    format: OutputFormat,
) -> String {
    let out = match format {
        OutputFormat::Json => json!({
            "schema_version": 1,
            "command": command,
            "parser": parser,
            "truncated": truncated,
            "results": items.iter().map(|item| match item {
                ResultItem::Element(path) => json!({"kind": "element", "path": path}),
                ResultItem::SelectElement(m) => select_element_json(m, false),
                ResultItem::Text(value) => json!({"kind": "text", "value": value}),
            }).collect::<Vec<_>>(),
        })
        .to_string(),
        OutputFormat::Ndjson => items
            .iter()
            .map(|item| match item {
                ResultItem::Element(path) => {
                    json!({"schema_version": 1, "kind": "element", "path": path}).to_string()
                }
                ResultItem::SelectElement(m) => select_element_json(m, true).to_string(),
                ResultItem::Text(value) => {
                    json!({"schema_version": 1, "kind": "text", "value": value}).to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Text => items
            .iter()
            .map(|item| match item {
                ResultItem::Element(path) | ResultItem::Text(path) => path.clone(),
                ResultItem::SelectElement(m) => {
                    if m.text.is_empty() {
                        m.path.clone()
                    } else if m.text_truncated {
                        format!("{}\t{}... [truncated]", m.path, m.text)
                    } else {
                        format!("{}\t{}", m.path, m.text)
                    }
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Md => items
            .iter()
            .map(|item| match item {
                ResultItem::Element(path) => format!("- `{}`", path.replace('`', "\\`")),
                ResultItem::SelectElement(m) => {
                    let escaped_path = m.path.replace('`', "\\`");
                    if m.text.is_empty() {
                        format!("- `{escaped_path}`")
                    } else if m.text_truncated {
                        format!("- `{escaped_path}`: {}... [truncated]", m.text)
                    } else {
                        format!("- `{escaped_path}`: {}", m.text)
                    }
                }
                ResultItem::Text(value) => format!("- {}", value),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        OutputFormat::Html => {
            let mut html = String::from("<ul>");
            for item in items {
                match item {
                    ResultItem::Element(value) | ResultItem::Text(value) => {
                        html.push_str("<li>");
                        html.push_str(&escape_html(value));
                        html.push_str("</li>");
                    }
                    ResultItem::SelectElement(m) => {
                        html.push_str("<li><code>");
                        html.push_str(&escape_html(&m.path));
                        html.push_str("</code>");
                        if !m.text.is_empty() {
                            html.push_str(": ");
                            html.push_str(&escape_html(&m.text));
                            if m.text_truncated {
                                html.push_str("... [truncated]");
                            }
                        }
                        html.push_str("</li>");
                    }
                }
            }
            html.push_str("</ul>");
            html
        }
    };
    format!("{out}\n")
}

fn output_items(
    command: &str,
    parser: &str,
    items: &[ResultItem],
    opts: &OutputOptions,
) -> Result<(), String> {
    let full = render_items(command, parser, items, false, opts.format);
    if let Some(file) = &opts.out {
        std::fs::write(file, &full).map_err(|e| format!("writing {}: {e}", file.display()))?;
        println!(
            "{}",
            json!({
                "schema_version": 1,
                "command": command,
                "saved_to": file.to_string_lossy(),
                "chars": full.chars().count(),
                "headings": [],
            })
        );
        return Ok(());
    }

    let content = match opts.max_chars {
        None => full,
        Some(limit) if full.chars().count() <= limit => full,
        Some(limit) => {
            // Keep JSON/NDJSON records intact. Find the longest prefix of
            // results that fits; never slice in the middle of UTF-8 or JSON.
            let mut low = 0;
            let mut high = items.len();
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                if render_items(command, parser, &items[..mid], true, opts.format)
                    .chars()
                    .count()
                    <= limit
                {
                    low = mid;
                } else {
                    high = mid - 1;
                }
            }
            let shortened = render_items(command, parser, &items[..low], true, opts.format);
            if shortened.chars().count() > limit {
                return Err(format!(
                    "--max-chars {limit} is too small for the output envelope"
                ));
            }
            shortened
        }
    };
    print!("{content}");
    Ok(())
}

fn output_results(
    command: &str,
    parser: &str,
    dom: &Dom,
    ids: &[NodeId],
    texts: &[String],
    opts: &OutputOptions,
) -> Result<(), String> {
    let items: Vec<ResultItem> = ids
        .iter()
        .map(|&id| ResultItem::Element(dom.element_path(id)))
        .chain(texts.iter().cloned().map(ResultItem::Text))
        .collect();
    output_items(command, parser, &items, opts)
}

fn output_select_results(
    parser: &str,
    dom: &Dom,
    ids: &[NodeId],
    texts: &[String],
    opts: &OutputOptions,
    select_opts: SelectRenderOptions,
) -> Result<(), String> {
    let items: Vec<ResultItem> = ids
        .iter()
        .map(|&id| ResultItem::SelectElement(build_select_element(dom, id, select_opts)))
        .chain(texts.iter().cloned().map(ResultItem::Text))
        .collect();
    output_items("select", parser, &items, opts)
}

fn element_ids(selections: Vec<Selection>) -> Vec<NodeId> {
    selections
        .into_iter()
        .filter_map(|s| match s {
            Selection::Element(id) => Some(id),
            Selection::Text(_) => None,
        })
        .collect()
}

pub(crate) fn run_dom_command(command: Command) -> Result<(), String> {
    match command {
        Command::SelectorGen {
            target,
            css: css_expr,
            xpath_expr,
            full,
            compat,
            output,
        } => {
            let parser = if compat { "compat" } else { "html5" };
            let dom = load_dom(&target, parser)?;
            let root = dom
                .document_element()
                .ok_or("document has no root element")?;
            let matches = if let Some(expr) = css_expr {
                css(&dom, root, &expr).map_err(|e| e.to_string())?
            } else if let Some(expr) = xpath_expr {
                xpath(&dom, root, &expr, &[]).map_err(|e| e.to_string())?
            } else {
                return Err("selector-gen requires --css or --xpath".into());
            };
            let selected = element_ids(matches)
                .into_iter()
                .next()
                .ok_or("reference element not found")?;
            let css = if full {
                generate_full_css_selector(&dom, selected)
            } else {
                generate_css_selector(&dom, selected)
            }
            .map_err(|e| e.to_string())?;
            let xpath = if full {
                generate_full_xpath_selector(&dom, selected)
            } else {
                generate_xpath_selector(&dom, selected)
            }
            .map_err(|e| e.to_string())?;
            let value = json!({"schema_version":1,"command":"selector-gen", "parser":parser,
                "path":dom.element_path(selected),"css":css,"xpath":xpath});
            let serialized = match output.format {
                OutputFormat::Json | OutputFormat::Ndjson => value.to_string(),
                OutputFormat::Text => format!("CSS: {}\nXPath: {}", css, xpath),
                OutputFormat::Md => format!("- CSS: `{}`\n- XPath: `{}`", css, xpath),
                OutputFormat::Html => format!(
                    "<code>{}</code><code>{}</code>",
                    escape_html(&css),
                    escape_html(&xpath)
                ),
            };
            let data = format!("{serialized}\n");
            if let Some(path) = output.out {
                std::fs::write(&path, &data)
                    .map_err(|e| format!("writing {}: {e}", path.display()))?;
                println!(
                    "{}",
                    json!({"schema_version":1,"saved_to":path.to_string_lossy(),"chars":data.chars().count(),"headings":[]})
                );
            } else if output
                .max_chars
                .is_some_and(|max| data.chars().count() > max)
            {
                return Err(
                    "--max-chars too small for generated selector output; use --out".into(),
                );
            } else {
                print!("{data}");
            }
            Ok(())
        }
        Command::Select {
            target,
            css: css_expr,
            xpath_expr,
            text,
            regex,
            partial,
            all,
            case_sensitive,
            no_clean,
            parser,
            compat,
            output,
            id,
            auto_save,
            adaptive,
            percentage,
            storage_file,
            url,
            min_confidence,
            audit_log,
            no_html,
            text_max_chars,
            html_max_chars,
        } => {
            let parser = if compat { "compat" } else { parser.as_str() };
            let dom = load_dom(&target, parser)?;
            let root = dom
                .document_element()
                .ok_or("document has no root element")?;
            let mut results: Vec<NodeId> = Vec::new();
            let mut texts: Vec<String> = Vec::new();
            if let Some(expr) = &css_expr {
                for sel in css(&dom, root, expr).map_err(|e| e.to_string())? {
                    match sel {
                        Selection::Element(id) => results.push(id),
                        Selection::Text(t) => texts.push(t),
                    }
                }
            } else if let Some(expr) = &xpath_expr {
                for sel in xpath(&dom, root, expr, &[]).map_err(|e| e.to_string())? {
                    match sel {
                        Selection::Element(id) => results.push(id),
                        Selection::Text(t) => texts.push(t),
                    }
                }
            } else if let Some(text) = &text {
                results = find_by_text(
                    &dom,
                    root,
                    text,
                    FindByTextOpts {
                        first_match: !all,
                        partial,
                        case_sensitive,
                        clean_match: !no_clean,
                    },
                );
            } else if let Some(pattern) = &regex {
                results = find_by_regex(
                    &dom,
                    root,
                    pattern,
                    FindByRegexOpts {
                        first_match: !all,
                        case_sensitive,
                        clean_match: !no_clean,
                    },
                )
                .map_err(|e| format!("invalid regex: {e}"))?;
            } else {
                return Err("one of --css, --xpath, --text, --regex is required".into());
            }

            let storage = if id.is_some() && (auto_save || adaptive) {
                Some(
                    SqliteStorage::open(&storage_file, url.as_deref())
                        .map_err(|e| format!("opening storage: {e}"))?,
                )
            } else {
                None
            };
            if let (Some(storage), Some(id)) = (&storage, &id) {
                if adaptive && results.is_empty() {
                    if let Some(dict) = storage
                        .retrieve(id)
                        .map_err(|e| format!("retrieving from storage: {e}"))?
                    {
                        let use_calibrated = min_confidence > 0.0;
                        if use_calibrated || audit_log.is_some() {
                            let rep = relocate_with_report(
                                &dom,
                                root,
                                &dict,
                                percentage,
                                5,
                                min_confidence,
                            );
                            if let Some(log_path) = audit_log.as_deref() {
                                let entry = RelocateAuditEntry {
                                    timestamp_unix_ms: RelocateAuditEntry::now_unix_ms(),
                                    target_id: id.clone(),
                                    url: url.clone(),
                                    decision: rep.decision,
                                    threshold_percentage: rep.threshold_percentage,
                                    min_confidence: rep.min_confidence,
                                    abstain_reason: rep.abstain_reason.clone(),
                                    selected_paths: rep
                                        .selected
                                        .iter()
                                        .map(|c| c.element_path.clone())
                                        .collect(),
                                    top_k: rep.top_k.clone(),
                                };
                                append_audit_log(log_path, &entry)?;
                            }
                            if use_calibrated {
                                if rep.decision == RelocateDecision::Adopted {
                                    results = rep.selected.iter().map(|c| c.node_id).collect();
                                }
                            } else {
                                results = relocate(&dom, root, &dict, percentage);
                            }
                        } else {
                            results = relocate(&dom, root, &dict, percentage);
                        }
                    }
                }
                if auto_save {
                    for &el in &results {
                        storage
                            .save_element(&dom, el, id)
                            .map_err(|e| format!("saving to storage: {e}"))?;
                    }
                }
            }
            output_select_results(
                parser,
                &dom,
                &results,
                &texts,
                &output,
                SelectRenderOptions {
                    include_html: !no_html,
                    text_max_chars,
                    html_max_chars,
                },
            )?;
            Ok(())
        }
        Command::Similar {
            target,
            css: css_expr,
            xpath_expr,
            threshold,
            ignore,
            match_text,
            parser,
            compat,
            output,
        } => {
            let parser = if compat { "compat" } else { parser.as_str() };
            let dom = load_dom(&target, parser)?;
            let root = dom
                .document_element()
                .ok_or("document has no root element")?;
            let base = if let Some(expr) = &css_expr {
                element_ids(css(&dom, root, expr).map_err(|e| e.to_string())?)
                    .into_iter()
                    .next()
            } else if let Some(expr) = &xpath_expr {
                element_ids(xpath(&dom, root, expr, &[]).map_err(|e| e.to_string())?)
                    .into_iter()
                    .next()
            } else {
                return Err("one of --css or --xpath is required".into());
            }
            .ok_or("reference element not found")?;
            let ignore_refs: Vec<&str> = ignore.iter().map(|s| s.as_str()).collect();
            let found = find_similar(&dom, base, threshold, &ignore_refs, match_text);
            output_results("similar", parser, &dom, &found, &[], &output)?;
            Ok(())
        }
        Command::Relocate {
            target,
            id,
            percentage,
            storage_file,
            url,
            parser,
            compat,
            top_k,
            min_confidence,
            audit_log,
            report: report_mode,
            output,
        } => {
            let parser = if compat { "compat" } else { parser.as_str() };
            let dom = load_dom(&target, parser)?;
            let root = dom
                .document_element()
                .ok_or("document has no root element")?;
            let storage = SqliteStorage::open(&storage_file, url.as_deref())
                .map_err(|e| format!("opening storage: {e}"))?;
            let dict = storage
                .retrieve(&id)
                .map_err(|e| format!("retrieving from storage: {e}"))?
                .ok_or_else(|| format!("no element saved under id '{id}'"))?;
            let use_calibrated = report_mode || min_confidence > 0.0;
            if use_calibrated || audit_log.is_some() {
                let rep =
                    relocate_with_report(&dom, root, &dict, percentage, top_k, min_confidence);
                if let Some(log_path) = audit_log.as_deref() {
                    let entry = RelocateAuditEntry {
                        timestamp_unix_ms: RelocateAuditEntry::now_unix_ms(),
                        target_id: id.clone(),
                        url: url.clone(),
                        decision: rep.decision,
                        threshold_percentage: rep.threshold_percentage,
                        min_confidence: rep.min_confidence,
                        abstain_reason: rep.abstain_reason.clone(),
                        selected_paths: rep
                            .selected
                            .iter()
                            .map(|c| c.element_path.clone())
                            .collect(),
                        top_k: rep.top_k.clone(),
                    };
                    append_audit_log(log_path, &entry)?;
                }
                if report_mode {
                    let out_json = serde_json::to_string_pretty(&rep)
                        .map_err(|e| format!("serializing relocate report: {e}"))?;
                    println!("{out_json}");
                    return Ok(());
                }
                let found: Vec<_> = if use_calibrated {
                    if rep.decision == RelocateDecision::Adopted {
                        rep.selected.iter().map(|c| c.node_id).collect()
                    } else {
                        Vec::new()
                    }
                } else {
                    relocate(&dom, root, &dict, percentage)
                };
                output_results("relocate", parser, &dom, &found, &[], &output)?;
            } else {
                let found = relocate(&dom, root, &dict, percentage);
                output_results("relocate", parser, &dom, &found, &[], &output)?;
            }
            Ok(())
        }
        _ => unreachable!("run_dom_command called with non-DOM command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_handles_boundaries_utf8_and_zero_limit() {
        assert_eq!(truncate_chars("hello", 5), ("hello".to_owned(), false));
        assert_eq!(truncate_chars("hello!", 5), ("hello".to_owned(), true));
        assert_eq!(
            truncate_chars("日本語テスト", 3),
            ("日本語".to_owned(), true)
        );
        assert_eq!(truncate_chars("日本語", 3), ("日本語".to_owned(), false));
        assert_eq!(
            truncate_chars("日本語テスト", 0),
            ("日本語テスト".to_owned(), false)
        );
    }

    #[test]
    fn normalize_whitespace_collapses_newlines_and_tabs() {
        assert_eq!(
            normalize_whitespace("  Hello\n\t  world \n "),
            "Hello world"
        );
        assert_eq!(normalize_whitespace("   \n\t  "), "");
    }

    #[test]
    fn build_select_element_populates_path_text_html_and_truncation() {
        let html = "<html><body><main><h1 class=\"title\">  Hello\n  世界  </h1><p>abcdefghij</p></main></body></html>";
        let dom = parse_html5(html, &Html5Options::default()).unwrap();
        let root = dom.document_element().unwrap();
        let h1 = element_ids(css(&dom, root, "h1").unwrap())[0];
        let p = element_ids(css(&dom, root, "p").unwrap())[0];

        let full = build_select_element(
            &dom,
            h1,
            SelectRenderOptions {
                include_html: true,
                text_max_chars: 500,
                html_max_chars: 1000,
            },
        );
        assert_eq!(full.path, "/html/body/main/h1");
        assert_eq!(full.text, "Hello 世界");
        assert!(!full.text_truncated);
        assert_eq!(
            full.html.as_deref(),
            Some("<h1 class=\"title\">  Hello\n  世界  </h1>")
        );
        assert!(!full.html_truncated);

        let no_html_truncated = build_select_element(
            &dom,
            p,
            SelectRenderOptions {
                include_html: false,
                text_max_chars: 4,
                html_max_chars: 1000,
            },
        );
        assert_eq!(no_html_truncated.path, "/html/body/main/p");
        assert_eq!(no_html_truncated.text, "abcd");
        assert!(no_html_truncated.text_truncated);
        assert!(no_html_truncated.html.is_none());
        assert!(!no_html_truncated.html_truncated);
    }

    #[test]
    fn render_items_formats_select_element_for_json_ndjson_text_md_and_html() {
        let item = ResultItem::SelectElement(SelectElementMatch {
            path: "/html/body/p".to_owned(),
            text: "abcd".to_owned(),
            text_truncated: true,
            html: Some("<p>abcdefgh</p>".to_owned()),
            html_truncated: false,
        });

        let items = std::slice::from_ref(&item);
        let json_out: serde_json::Value = serde_json::from_str(&render_items(
            "select",
            "html5",
            items,
            false,
            OutputFormat::Json,
        ))
        .unwrap();
        assert_eq!(json_out["results"][0]["kind"], "element");
        assert_eq!(json_out["results"][0]["path"], "/html/body/p");
        assert_eq!(json_out["results"][0]["text"], "abcd");
        assert_eq!(json_out["results"][0]["truncated"], true);
        assert_eq!(json_out["results"][0]["html"], "<p>abcdefgh</p>");

        let ndjson_out: serde_json::Value = serde_json::from_str(
            render_items("select", "html5", items, false, OutputFormat::Ndjson).trim(),
        )
        .unwrap();
        assert_eq!(ndjson_out["schema_version"], 1);
        assert_eq!(ndjson_out["path"], "/html/body/p");
        assert_eq!(ndjson_out["text"], "abcd");
        assert_eq!(ndjson_out["truncated"], true);
        assert_eq!(ndjson_out["html"], "<p>abcdefgh</p>");

        let text_out = render_items("select", "html5", items, false, OutputFormat::Text);
        assert_eq!(text_out, "/html/body/p\tabcd... [truncated]\n");

        let md_out = render_items("select", "html5", items, false, OutputFormat::Md);
        assert_eq!(md_out, "- `/html/body/p`: abcd... [truncated]\n");

        let html_out = render_items("select", "html5", items, false, OutputFormat::Html);
        assert_eq!(
            html_out,
            "<ul><li><code>/html/body/p</code>: abcd... [truncated]</li></ul>\n"
        );
    }
}
