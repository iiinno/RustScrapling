//! Content validation, document assembly, link/table/chart injection, output emission, and shrinking.

use rustscrapling_extract::{is_pdf, PdfExtractOptions};
use rustscrapling_extract::{BinaryInfo, ExtractedPage};
use rustscrapling_fetch::{
    is_interstitial, ContentInput, DecodedContent, FetchError, FetchErrorKind, FetchTier,
};
use serde_json::{json, Value};

use super::options::{archive_header_line, error, fetch_error, pdf_cli_error};
use super::{OutputFormat, RequestOptions};

/// Single shared content-defect and extraction gate used by all acquisition
/// commands (`get`, `fetch`, `auto`, `scrape`) BEFORE formatting output, so
/// exit codes and error kinds never diverge by `--format`.
pub(crate) fn validate_and_extract(
    input: ContentInput<'_>,
    query: Option<&str>,
) -> Result<DecodedContent, String> {
    input.extract(query).map_err(fetch_error)
}

/// Shared content-defect gate for `extract`, applied BEFORE writing the output
/// file regardless of extension (`.html`, `.md`, `.txt`).
pub(crate) fn validate_extracted_content(
    method: &str,
    status: u16,
    text: &str,
    format: &str,
    tier: FetchTier,
    url: &str,
    has_css_selector: bool,
) -> Result<(), String> {
    let content_type = if format == "html" {
        "text/html; charset=utf-8"
    } else {
        "text/plain; charset=utf-8"
    };
    let headers = vec![("Content-Type".to_owned(), content_type.to_owned())];
    let mut input =
        ContentInput::new(status, &headers, text.as_bytes(), tier, url).with_method(method);
    if has_css_selector && text.trim().is_empty() {
        input = input.allow_empty_body();
    }
    if let Some(err) = input.defect() {
        return Err(fetch_error(err));
    }
    if format != "html" && is_interstitial(text) {
        return Err(fetch_error(
            FetchError::new(
                FetchErrorKind::Blocked,
                "Source returned a bot check instead of the page",
                "Inspect the source response and its declared encoding",
            )
            .with_status(status),
        ));
    }
    Ok(())
}

pub(super) fn response_document(
    response: &rustscrapling_http::HttpResponse,
    decoded: &str,
    extracted: Option<&ExtractedPage>,
    binary: Option<&BinaryInfo>,
) -> Value {
    let content = if binary.is_some() {
        json!({ "text": "", "markdown": "", "html": "" })
    } else {
        extracted
            .map(|page| {
                json!({
                    "text": page.text, "markdown": page.markdown, "html": page.html,
                })
            })
            .unwrap_or_else(|| json!({ "text": decoded, "markdown": decoded, "html": decoded }))
    };
    let metadata = if let Some(info) = binary {
        json!({
            "content_type": info.content_type,
            "bytes": info.bytes,
        })
    } else {
        extracted
            .map(|page| json!(page.metadata))
            .unwrap_or_else(|| json!({}))
    };
    let extraction = extracted
        .map(|page| json!(page.stats))
        .unwrap_or_else(|| json!(null));
    let headings = extracted
        .map(|page| json!(page.headings))
        .unwrap_or_else(|| json!([]));
    let paragraphs = extracted
        .map(|page| json!(page.paragraphs))
        .unwrap_or_else(|| json!([]));
    json!({
        "schema_version": 1,
        "url": response.final_url,
        "status": response.status,
        "tier": "http",
        "protocol": response.http_version,
        "http3_attempted": response.http3_attempted,
        "attempts": response.attempts,
        "headers": response.headers,
        "metadata": metadata,
        "extraction": extraction,
        "headings": headings,
        "paragraphs": paragraphs,
        "content": content,
        "truncated": false,
    })
}

pub(super) fn try_format_search_json_as_markdown(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.contains("\"results\"") {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let results = val.get("results")?.as_array()?;
    if results.is_empty() {
        return None;
    }
    let has_search_shape = results.iter().take(3).any(|r| {
        r.get("url").and_then(Value::as_str).is_some()
            && r.get("title").and_then(Value::as_str).is_some()
    });
    if !has_search_shape {
        return None;
    }
    let query = val
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut out = String::new();
    if !query.is_empty() {
        out.push_str(&format!(
            "# Search: {query} ({} results)\n\n",
            results.len()
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut idx = 0usize;
    for item in results {
        let Some(url) = item.get("url").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if url.is_empty() || !seen.insert(url.to_owned()) {
            continue;
        }
        idx += 1;
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(|t| t.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| url.to_owned());
        let snippet = item
            .get("content")
            .or_else(|| item.get("snippet"))
            .and_then(Value::as_str)
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        if snippet.is_empty() {
            out.push_str(&format!("{idx}. [{title}]({url})\n"));
        } else {
            let mut chars = snippet.chars();
            let short: String = chars.by_ref().take(160).collect();
            let suffix = if chars.next().is_some() { "..." } else { "" };
            out.push_str(&format!("{idx}. [{title}]({url}) — {short}{suffix}\n"));
        }
        if idx >= 20 {
            break;
        }
    }
    if idx == 0 {
        return None;
    }
    Some(out.trim_end().to_owned())
}

pub(super) fn format_document(document: &Value, format: OutputFormat) -> Result<String, String> {
    let formatted = match format {
        OutputFormat::Json | OutputFormat::Ndjson => document.to_string(),
        OutputFormat::Md => {
            let raw = document
                .pointer("/content/markdown")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let body = try_format_search_json_as_markdown(raw).unwrap_or_else(|| raw.to_owned());
            match archive_header_line(document) {
                Some(header) if !body.is_empty() => format!("{header}\n\n{body}"),
                Some(header) => header,
                None => body,
            }
        }
        OutputFormat::Text => {
            let body = document
                .pointer("/content/text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match archive_header_line(document) {
                Some(header) if !body.is_empty() => format!("{header}\n\n{body}"),
                Some(header) => header,
                None => body,
            }
        }
        OutputFormat::Html => document
            .pointer("/content/html")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        OutputFormat::Csv => {
            if document.get("charts").is_some() {
                let charts: Vec<rustscrapling_extract::ExtractedChart> = document
                    .get("charts")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                rustscrapling_extract::render_charts_csv(&charts)
            } else {
                let tables: Vec<rustscrapling_extract::ExtractedTable> = document
                    .get("tables")
                    .cloned()
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                rustscrapling_extract::render_tables_csv(&tables)
            }
        }
    };
    Ok(format!("{formatted}\n"))
}

/// Extract deduplicated absolute `http(s)://` links from the full fetched HTML
/// (including `<nav>` sidebars / TOCs stripped by main-content extraction) when
/// a caller explicitly asks for `--fields links`.
pub(super) fn inject_page_links(document: &mut Value, raw_body: &[u8]) {
    let base_url = document
        .get("url")
        .and_then(Value::as_str)
        .and_then(|u| url::Url::parse(u).ok());
    let html = String::from_utf8_lossy(raw_body);
    let mut links: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rest = html.as_ref();
    while let Some(pos) = rest.find("href=") {
        rest = &rest[pos + 5..];
        let quote = match rest.bytes().next() {
            Some(b'"') => '"',
            Some(b'\'') => '\'',
            _ => continue,
        };
        rest = &rest[1..];
        let Some(end) = rest.find(quote) else {
            break;
        };
        let raw_href = rest[..end].trim();
        rest = &rest[end + 1..];
        if raw_href.is_empty()
            || raw_href.starts_with('#')
            || raw_href.starts_with("javascript:")
            || raw_href.starts_with("mailto:")
            || raw_href.starts_with("data:")
        {
            continue;
        }
        let resolved = match (&base_url, url::Url::parse(raw_href)) {
            (_, Ok(mut abs)) => {
                abs.set_fragment(None);
                abs
            }
            (Some(base), Err(_)) => match base.join(raw_href) {
                Ok(mut abs) => {
                    abs.set_fragment(None);
                    abs
                }
                Err(_) => continue,
            },
            (None, Err(_)) => continue,
        };
        if !matches!(resolved.scheme(), "http" | "https") {
            continue;
        }
        let path_lower = resolved.path().to_ascii_lowercase();
        if [
            ".css", ".js", ".mjs", ".png", ".jpg", ".jpeg", ".gif", ".svg", ".ico", ".webp",
            ".woff", ".woff2", ".ttf", ".eot", ".map",
        ]
        .iter()
        .any(|ext| path_lower.ends_with(ext))
        {
            continue;
        }
        let s = resolved.to_string();
        if seen.insert(s.clone()) {
            links.push(s);
            if links.len() >= 250 {
                break;
            }
        }
    }
    // Capture embedded TOC iframes (e.g. mdBook `<iframe src="../toc.html">`)
    let mut iframe_rest = html.as_ref();
    while let Some(pos) = iframe_rest.find("<iframe") {
        iframe_rest = &iframe_rest[pos + 7..];
        let Some(tag_end) = iframe_rest.find('>') else {
            break;
        };
        let tag_attrs = &iframe_rest[..tag_end];
        iframe_rest = &iframe_rest[tag_end + 1..];
        if let Some(src_pos) = tag_attrs.find("src=") {
            let after = &tag_attrs[src_pos + 4..];
            let quote = match after.bytes().next() {
                Some(b'"') => '"',
                Some(b'\'') => '\'',
                _ => continue,
            };
            let after = &after[1..];
            if let Some(end) = after.find(quote) {
                let raw_src = after[..end].trim();
                if let Some(resolved) = base_url
                    .as_ref()
                    .and_then(|b| b.join(raw_src).ok())
                    .or_else(|| url::Url::parse(raw_src).ok())
                {
                    if matches!(resolved.scheme(), "http" | "https") {
                        let s = resolved.to_string();
                        if seen.insert(s.clone()) && links.len() < 250 {
                            links.push(s);
                        }
                    }
                }
            }
        }
    }
    // Keep same-origin content/TOC links ahead of print/edit utility URLs so
    // `--max-chars` trimming preserves the most actionable navigation links.
    let mut primary = Vec::with_capacity(links.len());
    let mut utility = Vec::new();
    for link in links {
        let lower = link.to_ascii_lowercase();
        if lower.ends_with("/print.html") || lower.contains("/edit/") {
            utility.push(link);
        } else {
            primary.push(link);
        }
    }
    primary.extend(utility);
    document["links"] = json!(primary);
}

pub(super) fn inject_extracted_tables(
    document: &mut Value,
    raw_body: &[u8],
    content_type: Option<&str>,
    decoded_html: Option<&str>,
) -> Result<(), String> {
    let extracted = if is_pdf(content_type, raw_body) {
        rustscrapling_extract::extract_tables_from_pdf(raw_body, PdfExtractOptions::default())
            .map_err(pdf_cli_error)?
    } else if let Some(html) = decoded_html {
        rustscrapling_extract::extract_tables_from_html(html)
            .map_err(|msg| error("parse", &msg, "Inspect the input HTML"))?
    } else {
        let url_hint = document
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (html, _) = rustscrapling_http::decode_body_owned(&[], raw_body.to_vec(), url_hint);
        rustscrapling_extract::extract_tables_from_html(&html)
            .map_err(|msg| error("parse", &msg, "Inspect the input HTML"))?
    };
    document["table_count"] = json!(extracted.total_tables);
    document["total_rows"] = json!(extracted.total_rows);
    document["tables"] = serde_json::to_value(&extracted.tables).unwrap_or_else(|_| json!([]));
    Ok(())
}

pub(super) fn inject_extracted_charts(
    document: &mut Value,
    raw_body: &[u8],
    decoded_html: Option<&str>,
) -> Result<(), String> {
    let extracted = if let Some(html) = decoded_html {
        rustscrapling_extract::extract_charts_from_html(html)
            .map_err(|msg| error("parse", &msg, "Inspect the input HTML"))?
    } else {
        let url_hint = document
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (html, _) = rustscrapling_http::decode_body_owned(&[], raw_body.to_vec(), url_hint);
        rustscrapling_extract::extract_charts_from_html(&html)
            .map_err(|msg| error("parse", &msg, "Inspect the input HTML"))?
    };
    document["chart_count"] = json!(extracted.total_charts);
    document["total_series"] = json!(extracted.total_series);
    document["total_points"] = json!(extracted.total_points);
    document["charts"] = serde_json::to_value(&extracted.charts).unwrap_or_else(|_| json!([]));
    document["raster_fallback_count"] = json!(extracted.total_raster_fallbacks);
    document["raster_fallbacks"] =
        serde_json::to_value(&extracted.raster_fallbacks).unwrap_or_else(|_| json!([]));
    Ok(())
}

pub(crate) fn emit_output(
    mut document: Value,
    options: &RequestOptions,
    extracted: Option<&ExtractedPage>,
    binary: Option<(&BinaryInfo, &[u8])>,
) -> Result<(), String> {
    if let (Some(path), Some((info, raw_bytes))) = (&options.out, binary) {
        std::fs::write(path, raw_bytes)
            .map_err(|err| error("io", &err.to_string(), "Check --out permissions and path"))?;
        println!(
            "{}",
            json!({
                "schema_version": 1,
                "saved_to": path.to_string_lossy(),
                "content_type": info.content_type,
                "bytes": info.bytes,
                "chars": 0,
                "headings": []
            })
        );
        return Ok(());
    }
    let formatted_override = if options.output_controls.is_active() || options.query.is_some() {
        crate::output_controls::apply(
            &mut document,
            &options.output_controls,
            options.format,
            options.query.as_deref(),
        )?
    } else {
        None
    };
    let full = match formatted_override {
        Some(rendered) => rendered,
        None => format_document(&document, options.format)?,
    };
    if let Some(path) = &options.out {
        std::fs::write(path, &full)
            .map_err(|err| error("io", &err.to_string(), "Check --out permissions and path"))?;
        let line_count = full.lines().count();
        let preview = {
            let joined: String = full
                .lines()
                .filter(|line| !line.trim().is_empty())
                .take(6)
                .collect::<Vec<_>>()
                .join("\n");
            let mut chars = joined.chars();
            let snippet: String = chars.by_ref().take(320).collect();
            if chars.next().is_some() {
                format!("{snippet}...")
            } else {
                snippet
            }
        };
        let all_headings: Vec<String> = extracted
            .map(|page| {
                page.headings
                    .iter()
                    .map(|h| rustscrapling_extract::outline::strip_heading_links(h))
                    .collect()
            })
            .unwrap_or_else(|| {
                document
                    .get("headings")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(rustscrapling_extract::outline::strip_heading_links)
                            .collect()
                    })
                    .unwrap_or_default()
            });
        let headings_total = all_headings.len();
        let headings_capped: Vec<String> = all_headings.into_iter().take(15).collect();
        let mut receipt = json!({
            "schema_version": 1,
            "saved_to": path.to_string_lossy(),
            "chars": full.chars().count(),
            "lines": line_count,
            "headings": headings_capped,
            "preview": preview,
        });
        if headings_total > 15 {
            receipt["headings_total"] = json!(headings_total);
        }
        println!("{receipt}");
        return Ok(());
    }
    if let Some(limit) = options.max_chars {
        if full.chars().count() > limit {
            if matches!(options.format, OutputFormat::Json | OutputFormat::Ndjson) {
                // Preserve the JSON envelope and deterministic metadata. Trim the
                // three content representations equally to a Unicode-safe prefix.
                let originals: Vec<String> = ["text", "markdown", "html"]
                    .iter()
                    .map(|field| {
                        document
                            .pointer(&format!("/content/{field}"))
                            .or_else(|| document.get(*field))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    })
                    .collect();
                let fit_content = |doc: &mut Value| -> Result<String, String> {
                    let mut low = 0usize;
                    let mut high = originals
                        .iter()
                        .map(|s| s.chars().count())
                        .max()
                        .unwrap_or(0)
                        .max(
                            doc.get("outline")
                                .map(|v| v.to_string().chars().count())
                                .unwrap_or(0),
                        )
                        .max(
                            doc.get("links")
                                .map(|v| v.to_string().chars().count())
                                .unwrap_or(0),
                        )
                        .max(
                            doc.get("tables")
                                .map(|v| v.to_string().chars().count())
                                .unwrap_or(0),
                        )
                        .max(
                            doc.get("charts")
                                .map(|v| v.to_string().chars().count())
                                .unwrap_or(0),
                        );
                    while low < high {
                        let mid = low + (high - low).div_ceil(2);
                        let mut probe = doc.clone();
                        shrink_contents(&mut probe, &originals, mid);
                        if format_document(&probe, options.format)?.chars().count() <= limit {
                            low = mid;
                        } else {
                            high = mid - 1;
                        }
                    }
                    shrink_contents(doc, &originals, low);
                    format_document(doc, options.format)
                };
                let mut bounded = fit_content(&mut document)?;
                if bounded.chars().count() > limit {
                    // Compact secondary fields so small `--max-chars` values
                    // still return a valid truncated JSON envelope (down to 0-char body).
                    if let Some(obj) = document.as_object_mut() {
                        for key in [
                            "headers",
                            "paragraphs",
                            "headings",
                            "metadata",
                            "extraction",
                            "limitbreak",
                            "stages_ms",
                        ] {
                            obj.remove(key);
                        }
                    }
                    bounded = fit_content(&mut document)?;
                }
                let actual = bounded.chars().count();
                if actual > limit {
                    return Err(error(
                        "invalid_request",
                        &format!(
                            "--max-chars {limit} too small for minimal JSON envelope (minimum required: {actual} chars)"
                        ),
                        &format!("Set --max-chars to at least {actual} or use --out"),
                    ));
                }
                print!("{bounded}");
                return Ok(());
            }
            print!("{}", full.chars().take(limit).collect::<String>());
            return Ok(());
        }
    }
    print!("{full}");
    Ok(())
}

pub(super) fn shrink_contents(document: &mut Value, contents: &[String], limit: usize) {
    document["truncated"] = Value::Bool(true);
    if let Some(content_obj) = document.get_mut("content").and_then(Value::as_object_mut) {
        for (field, content) in ["text", "markdown", "html"].iter().zip(contents) {
            if content_obj.contains_key(*field) {
                content_obj.insert(
                    (*field).to_owned(),
                    Value::String(content.chars().take(limit).collect()),
                );
            }
        }
    } else if let Some(root_obj) = document.as_object_mut() {
        for (field, content) in ["text", "markdown", "html"].iter().zip(contents) {
            if root_obj.get(*field).is_some_and(Value::is_string) {
                root_obj.insert(
                    (*field).to_owned(),
                    Value::String(content.chars().take(limit).collect()),
                );
            }
        }
    }
    // `paragraphs`, `headings`, `outline`, and `links` can be far larger than
    // the content itself, so each gets the same budget: the leading records
    // whose serialized size adds up to at most `limit` chars.
    truncate_json_array(document, "paragraphs", limit);
    truncate_json_array(document, "headings", limit);
    truncate_json_array(document, "outline", limit);
    truncate_json_array(document, "links", limit);
    truncate_json_array(document, "tables", limit);
    truncate_json_array(document, "charts", limit);
    truncate_json_array(document, "raster_fallbacks", limit);
}

pub(super) fn truncate_json_array(document: &mut Value, key: &str, limit: usize) {
    if let Some(items) = document.get_mut(key).and_then(Value::as_array_mut) {
        let mut used = 0usize;
        let keep = items
            .iter()
            .take_while(|item| {
                used += item.to_string().chars().count() + 1;
                used <= limit
            })
            .count();
        items.truncate(keep);
    }
}
