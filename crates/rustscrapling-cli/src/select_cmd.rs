//! Local DOM loading, selection, similarity, relocation, selector generation, and output rendering.

use rustscrapling_adaptive::{
    append_audit_log, find_similar, relocate, relocate_with_report, RelocateAuditEntry,
    RelocateDecision, SqliteStorage,
};
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::libxml_backend::{parse_html as parse_libxml, CompatOptions};
use rustscrapling_dom::serialize::outer_html;
use rustscrapling_dom::{Dom, NodeId, NodeKind};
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

use crate::cli_args::{OutputFormat, OutputOptions, SelectAction, SelectCommand};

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

#[cfg(test)]
fn normalize_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
#[inline]
fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 || s.len() <= max_chars {
        return (s.to_owned(), false);
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (s[..byte_idx].to_owned(), true),
        None => (s.to_owned(), false),
    }
}

#[inline]
fn truncate_chars_owned(mut s: String, max_chars: usize) -> (String, bool) {
    if max_chars == 0 || s.len() <= max_chars {
        return (s, false);
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => {
            s.truncate(byte_idx);
            (s, true)
        }
        None => (s, false),
    }
}

/// Walk a DOM subtree and collect whitespace-normalized text directly into a single
/// buffer, stopping immediately once `max_chars` characters (+1 overflow) are reached.
fn collect_normalized_text_bounded(dom: &Dom, id: NodeId, max_chars: usize) -> (String, bool) {
    let cap = if max_chars == 0 {
        128
    } else {
        max_chars.min(256)
    };
    let mut out = String::with_capacity(cap);
    let mut count = 0usize;
    let mut pending_space = false;
    let mut truncated = false;

    fn walk(
        dom: &Dom,
        id: NodeId,
        max_chars: usize,
        out: &mut String,
        count: &mut usize,
        pending_space: &mut bool,
        truncated: &mut bool,
    ) {
        if *truncated {
            return;
        }
        let node = dom.node(id);
        if node.kind == NodeKind::Text {
            for ch in node.data.chars() {
                if ch.is_whitespace() {
                    if *count > 0 {
                        *pending_space = true;
                    }
                } else {
                    if *pending_space {
                        if max_chars > 0 && *count >= max_chars {
                            *truncated = true;
                            return;
                        }
                        out.push(' ');
                        *count += 1;
                        *pending_space = false;
                    }
                    if max_chars > 0 && *count >= max_chars {
                        *truncated = true;
                        return;
                    }
                    out.push(ch);
                    *count += 1;
                }
            }
            return;
        }
        for &child in dom.children(id) {
            walk(dom, child, max_chars, out, count, pending_space, truncated);
            if *truncated {
                return;
            }
        }
    }

    walk(
        dom,
        id,
        max_chars,
        &mut out,
        &mut count,
        &mut pending_space,
        &mut truncated,
    );
    (out, truncated)
}

fn build_select_element(dom: &Dom, id: NodeId, opts: SelectRenderOptions) -> SelectElementMatch {
    let path = dom.element_path(id);
    let (text, text_truncated) = collect_normalized_text_bounded(dom, id, opts.text_max_chars);
    let (html, html_truncated) = if opts.include_html {
        let raw_html = outer_html(dom, id);
        let (h, trunc) = truncate_chars_owned(raw_html, opts.html_max_chars);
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

fn push_json_str(out: &mut String, s: &str) {
    out.push('"');
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            0x0c => "\\f",
            b'\n' => "\\n",
            b'\r' => "\\r",
            b'\t' => "\\t",
            0x00..=0x1f => {
                if start < i {
                    out.push_str(&s[start..i]);
                }
                const HEX: &[u8; 16] = b"0123456789abcdef";
                out.push_str("\\u00");
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        if start < i {
            out.push_str(&s[start..i]);
        }
        out.push_str(esc);
        start = i + 1;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
    out.push('"');
}

fn push_select_element_json(
    out: &mut String,
    m: &SelectElementMatch,
    include_schema_version: bool,
) {
    if include_schema_version {
        out.push_str("{\"schema_version\":1,\"kind\":\"element\",\"path\":");
    } else {
        out.push_str("{\"kind\":\"element\",\"path\":");
    }
    push_json_str(out, &m.path);
    out.push_str(",\"text\":");
    push_json_str(out, &m.text);
    out.push_str(",\"truncated\":");
    out.push_str(if m.text_truncated || m.html_truncated {
        "true"
    } else {
        "false"
    });
    if let Some(html) = &m.html {
        out.push_str(",\"html\":");
        push_json_str(out, html);
    }
    out.push('}');
}

fn push_escaped_html(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => continue,
        };
        if start < i {
            out.push_str(&s[start..i]);
        }
        out.push_str(esc);
        start = i + 1;
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_escaped_html(&mut out, s);
    out
}

fn push_md_backtick_escaped(out: &mut String, s: &str) {
    if !s.as_bytes().contains(&b'`') {
        out.push_str(s);
        return;
    }
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'`' {
            if start < i {
                out.push_str(&s[start..i]);
            }
            out.push_str("\\`");
            start = i + 1;
        }
    }
    if start < bytes.len() {
        out.push_str(&s[start..]);
    }
}

fn estimate_render_capacity(items: &[ResultItem], format: OutputFormat) -> usize {
    let mut total = 128usize;
    let overhead = match format {
        OutputFormat::Json | OutputFormat::Ndjson => 72,
        OutputFormat::Html => 36,
        OutputFormat::Text | OutputFormat::Md => 24,
    };
    for item in items {
        total += overhead;
        match item {
            ResultItem::Element(p) | ResultItem::Text(p) => total += p.len(),
            ResultItem::SelectElement(m) => {
                total += m.path.len() + m.text.len();
                if let Some(h) = &m.html {
                    if matches!(format, OutputFormat::Json | OutputFormat::Ndjson) {
                        total += h.len() + 16;
                    }
                }
            }
        }
    }
    total
}

fn render_items(
    command: &str,
    parser: &str,
    items: &[ResultItem],
    truncated: bool,
    format: OutputFormat,
) -> String {
    let mut out = String::with_capacity(estimate_render_capacity(items, format));
    match format {
        OutputFormat::Json => {
            out.push_str("{\"schema_version\":1,\"command\":");
            push_json_str(&mut out, command);
            out.push_str(",\"parser\":");
            push_json_str(&mut out, parser);
            out.push_str(",\"truncated\":");
            out.push_str(if truncated { "true" } else { "false" });
            out.push_str(",\"results\":[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                match item {
                    ResultItem::Element(path) => {
                        out.push_str("{\"kind\":\"element\",\"path\":");
                        push_json_str(&mut out, path);
                        out.push('}');
                    }
                    ResultItem::SelectElement(m) => push_select_element_json(&mut out, m, false),
                    ResultItem::Text(value) => {
                        out.push_str("{\"kind\":\"text\",\"value\":");
                        push_json_str(&mut out, value);
                        out.push('}');
                    }
                }
            }
            out.push_str("]}\n");
        }
        OutputFormat::Ndjson => {
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                match item {
                    ResultItem::Element(path) => {
                        out.push_str("{\"schema_version\":1,\"kind\":\"element\",\"path\":");
                        push_json_str(&mut out, path);
                        out.push('}');
                    }
                    ResultItem::SelectElement(m) => push_select_element_json(&mut out, m, true),
                    ResultItem::Text(value) => {
                        out.push_str("{\"schema_version\":1,\"kind\":\"text\",\"value\":");
                        push_json_str(&mut out, value);
                        out.push('}');
                    }
                }
            }
            out.push('\n');
        }
        OutputFormat::Text => {
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                match item {
                    ResultItem::Element(path) | ResultItem::Text(path) => out.push_str(path),
                    ResultItem::SelectElement(m) => {
                        out.push_str(&m.path);
                        if !m.text.is_empty() {
                            out.push('\t');
                            out.push_str(&m.text);
                            if m.text_truncated {
                                out.push_str("... [truncated]");
                            }
                        }
                    }
                }
            }
            out.push('\n');
        }
        OutputFormat::Md => {
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push('\n');
                }
                match item {
                    ResultItem::Element(path) => {
                        out.push_str("- `");
                        push_md_backtick_escaped(&mut out, path);
                        out.push('`');
                    }
                    ResultItem::SelectElement(m) => {
                        out.push_str("- `");
                        push_md_backtick_escaped(&mut out, &m.path);
                        out.push('`');
                        if !m.text.is_empty() {
                            out.push_str(": ");
                            out.push_str(&m.text);
                            if m.text_truncated {
                                out.push_str("... [truncated]");
                            }
                        }
                    }
                    ResultItem::Text(value) => {
                        out.push_str("- ");
                        out.push_str(value);
                    }
                }
            }
            out.push('\n');
        }
        OutputFormat::Html => {
            out.push_str("<ul>");
            for item in items {
                match item {
                    ResultItem::Element(value) | ResultItem::Text(value) => {
                        out.push_str("<li>");
                        push_escaped_html(&mut out, value);
                        out.push_str("</li>");
                    }
                    ResultItem::SelectElement(m) => {
                        out.push_str("<li><code>");
                        push_escaped_html(&mut out, &m.path);
                        out.push_str("</code>");
                        if !m.text.is_empty() {
                            out.push_str(": ");
                            push_escaped_html(&mut out, &m.text);
                            if m.text_truncated {
                                out.push_str("... [truncated]");
                            }
                        }
                        out.push_str("</li>");
                    }
                }
            }
            out.push_str("</ul>\n");
        }
    }
    out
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
        Some(limit) if full.len() <= limit || full.chars().count() <= limit => full,
        Some(limit) => {
            // Keep JSON/NDJSON records intact. Find the longest prefix of
            // results that fits; never slice in the middle of UTF-8 or JSON.
            let mut low = 0;
            let mut high = items.len();
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                let candidate = render_items(command, parser, &items[..mid], true, opts.format);
                if candidate.len() <= limit || candidate.chars().count() <= limit {
                    low = mid;
                } else {
                    high = mid - 1;
                }
            }
            let shortened = render_items(command, parser, &items[..low], true, opts.format);
            if shortened.len() > limit && shortened.chars().count() > limit {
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

pub(crate) fn run_dom_command(cmd: SelectCommand) -> Result<(), String> {
    match cmd.action {
        Some(SelectAction::SelectorGen {
            target,
            css: css_expr,
            xpath_expr,
            full,
            compat,
            output,
        }) => {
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
        None => {
            let target = cmd.target.ok_or_else(|| {
                "select requires an HTML file path (or '-') or subcommand (`similar`, `relocate`, `selector-gen`)"
                    .to_string()
            })?;
            let css_expr = cmd.css;
            let xpath_expr = cmd.xpath_expr;
            let text = cmd.text;
            let regex = cmd.regex;
            let partial = cmd.partial;
            let all = cmd.all;
            let case_sensitive = cmd.case_sensitive;
            let no_clean = cmd.no_clean;
            let parser = cmd.parser;
            let compat = cmd.compat;
            let output = cmd.output;
            let id = cmd.id;
            let auto_save = cmd.auto_save;
            let adaptive = cmd.adaptive;
            let percentage = cmd.percentage;
            let storage_file = cmd.storage_file;
            let url = cmd.url;
            let min_confidence = cmd.min_confidence;
            let audit_log = cmd.audit_log;
            let no_html = cmd.no_html;
            let text_max_chars = cmd.text_max_chars;
            let html_max_chars = cmd.html_max_chars;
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
        Some(SelectAction::Similar {
            target,
            css: css_expr,
            xpath_expr,
            threshold,
            ignore,
            match_text,
            parser,
            compat,
            output,
        }) => {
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
        Some(SelectAction::Relocate {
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
        }) => {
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

    #[test]
    #[ignore]
    fn map_crawler_bench_c_select_300kb() {
        use std::time::Instant;

        let mut html = String::with_capacity(320 * 1024);
        html.push_str("<!doctype html><html><head><title>Bench</title></head><body><header><nav>");
        for i in 0..20usize {
            html.push_str(&format!("<a href=\"/nav/{i}\">Nav {i}</a>"));
        }
        html.push_str("</nav></header><main>");
        for i in 0..1_200usize {
            let tier = if i % 5 == 0 { "pro" } else { "std" };
            html.push_str(&format!(
                "<article class=\"card\" data-id=\"{i}\" data-tier=\"{tier}\">\
                 <h2>  Article Title   #{i}\n\t  with   extra   whitespace  </h2>\
                 <p class=\"summary\">Summary paragraph for item {i} with &amp; entities &lt;demo&gt; and \"quotes\" repeated for realistic sizing in DOM selection.</p>\
                 <div class=\"meta\"><time>2026-12-01</time><span class=\"tag\">rust</span></div>\
                 <a class=\"cta\" href=\"/item/{i}\">Read more {i}</a>\
                 </article>\n"
            ));
        }
        html.push_str("</main><footer><a href=\"/about\">About</a><a href=\"/privacy\">Privacy</a></footer></body></html>");
        assert!(html.len() >= 300_000, "html len = {}", html.len());

        let selectors = [
            "article.card h2",
            "article.card p.summary",
            "article.card a.cta",
            "article.card span.tag",
            "article.card[data-tier=\"pro\"]",
            "div.meta time",
            "header nav a",
            "footer a",
        ];
        let select_opts = SelectRenderOptions {
            include_html: true,
            text_max_chars: DEFAULT_SELECT_TEXT_MAX_CHARS,
            html_max_chars: DEFAULT_SELECT_HTML_MAX_CHARS,
        };

        let t0 = Instant::now();
        let dom = parse_html5(&html, &Html5Options::default()).unwrap();
        let root = dom.document_element().unwrap();
        let t_parse = t0.elapsed();

        let t1 = Instant::now();
        let mut all_items: Vec<ResultItem> = Vec::new();
        for sel in selectors {
            let matches = css(&dom, root, sel).unwrap();
            for m in matches {
                match m {
                    Selection::Element(id) => {
                        all_items.push(ResultItem::SelectElement(build_select_element(
                            &dom,
                            id,
                            select_opts,
                        )));
                    }
                    Selection::Text(t) => all_items.push(ResultItem::Text(t)),
                }
            }
        }
        let t_select_build = t1.elapsed();

        let t2 = Instant::now();
        let mut rendered_bytes = 0usize;
        for fmt in [
            OutputFormat::Json,
            OutputFormat::Ndjson,
            OutputFormat::Text,
            OutputFormat::Md,
            OutputFormat::Html,
        ] {
            rendered_bytes += render_items("select", "html5", &all_items, false, fmt).len();
        }
        let t_render = t2.elapsed();

        let total = t_parse + t_select_build + t_render;
        println!(
            "[BENCH-C select 300KB x8 selectors] html_bytes={} matched_items={} rendered_bytes={} | parse={:.2}ms select+build={:.2}ms render_5fmts={:.2}ms TOTAL={:.2}ms",
            html.len(),
            all_items.len(),
            rendered_bytes,
            t_parse.as_secs_f64() * 1000.0,
            t_select_build.as_secs_f64() * 1000.0,
            t_render.as_secs_f64() * 1000.0,
            total.as_secs_f64() * 1000.0,
        );
        assert_eq!(all_items.len(), 6_262);
    }
}
