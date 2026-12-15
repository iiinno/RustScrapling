//! Per-URL fetch execution, plugin fetch-handler dispatch, and provider error formatting.

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rustscrapling_daemon::{
    DaemonClient, FetchRequest as DaemonFetchRequest, FetchTier as DaemonTier,
};
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_extract::{
    classify_source, extract_dom, extract_pdf_page, extract_primary_links_from_dom,
    extract_with_provenance, is_pdf, provenance_from_extracted_page, sha256_digest, ExtractOptions,
    PdfExtractOptions, PrimaryLinkCandidate, ProvenanceDocument, ProvenanceMeta,
    SourceClassificationInput, SourceSignal, WarcRecord, WarcWriter,
};
use rustscrapling_fetch::{ContentInput, FetchResponse, FetchTier, Fetcher};
use rustscrapling_http::HttpRequest;
use serde_json::json;

/// One fetched page that yielded citable blocks.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FetchOneTimings {
    pub(super) fetch_ms: u64,
    pub(super) extract_ms: u64,
}

pub(super) struct Fetched {
    pub(super) order: usize,
    pub(super) lang: Option<String>,
    pub(super) digest: String,
    pub(super) doc: ProvenanceDocument,
    pub(super) signal: SourceSignal,
    pub(super) primary_links: Vec<PrimaryLinkCandidate>,
    pub(super) timings: FetchOneTimings,
}

/// Why a candidate URL produced no document.
pub(crate) struct Skipped {
    pub(crate) url: String,
    pub(crate) kind: String,
    pub(crate) message: String,
}

pub(crate) fn skipped(url: &str, kind: &str, message: impl Into<String>) -> Skipped {
    Skipped {
        url: url.to_string(),
        kind: kind.to_string(),
        message: message.into(),
    }
}

pub(crate) enum ResearchBackend {
    Daemon(DaemonClient),
    Direct(Box<Fetcher>),
}

pub(super) fn discover_research_fetch_handlers() -> Option<Arc<rustscrapling_fetch::PluginRegistry>>
{
    let registry = rustscrapling_fetch::PluginRegistry::discover_default().ok()?;
    if registry.plugins_with_capability("fetch_handler").is_empty() {
        None
    } else {
        Some(Arc::new(registry))
    }
}

fn push_html_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
}

pub(super) fn handler_output_to_fetch_response(
    plugin_id: &str,
    output: rustscrapling_fetch::FetchHandlerOutput,
    tier: FetchTier,
) -> FetchResponse {
    let mut html = String::with_capacity(output.markdown.len() + 192);
    html.push_str("<!DOCTYPE html><html><head><meta charset=\"utf-8\">");
    if let Some(title) = output.title.as_deref().filter(|t| !t.trim().is_empty()) {
        html.push_str("<title>");
        push_html_escaped(&mut html, title);
        html.push_str("</title>");
    }
    html.push_str("</head><body><article>");
    let mut paragraph_buf: Vec<&str> = Vec::new();
    let flush_para = |html: &mut String, buf: &mut Vec<&str>| {
        if !buf.is_empty() {
            html.push_str("<p>");
            for (i, line) in buf.iter().enumerate() {
                if i > 0 {
                    html.push(' ');
                }
                push_html_escaped(html, line);
            }
            html.push_str("</p>");
            buf.clear();
        }
    };
    for line in output.markdown.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_para(&mut html, &mut paragraph_buf);
            continue;
        }
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let rest = &trimmed[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                flush_para(&mut html, &mut paragraph_buf);
                let heading = rest.trim().trim_end_matches('#').trim();
                if !heading.is_empty() {
                    let level = (b'0' + hashes as u8) as char;
                    html.push_str("<h");
                    html.push(level);
                    html.push('>');
                    push_html_escaped(&mut html, heading);
                    html.push_str("</h");
                    html.push(level);
                    html.push('>');
                }
                continue;
            }
        }
        paragraph_buf.push(trimmed);
    }
    flush_para(&mut html, &mut paragraph_buf);
    html.push_str("</article></body></html>");
    FetchResponse::new(
        output.status,
        output.url,
        vec![(
            "content-type".to_owned(),
            "text/html; charset=utf-8".to_owned(),
        )],
        html.into_bytes(),
        tier,
    )
    .with_optional_protocol(Some(format!("handler:{plugin_id}")))
}

async fn invoke_research_fetch_handler(
    registry: Arc<rustscrapling_fetch::PluginRegistry>,
    plugin_id: String,
    url: String,
    tier: FetchTier,
    timeout: std::time::Duration,
) -> Result<FetchResponse, Skipped> {
    let tier_name = match tier {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    };
    let url_bg = url.clone();
    let plugin_id_bg = plugin_id.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let Some(plugin) = registry.find_plugin(&plugin_id_bg) else {
            return Err(format!("fetch_handler plugin '{plugin_id_bg}' not found"));
        };
        let output = registry
            .invoke_fetch_handler(plugin, &url_bg, tier_name, Some(timeout))
            .map_err(|e| e.to_string())?;
        Ok(handler_output_to_fetch_response(
            &plugin_id_bg,
            output,
            tier,
        ))
    })
    .await
    .map_err(|e| skipped(&url, "plugin", format!("fetch_handler join error: {e}")))?;
    joined.map_err(|msg| skipped(&url, "plugin", msg))
}

pub(super) async fn fetch_direct_with_handlers(
    fetcher: &Fetcher,
    url: &str,
    tier: FetchTier,
    timeout: std::time::Duration,
    plugins: Option<Arc<rustscrapling_fetch::PluginRegistry>>,
) -> Result<FetchResponse, Skipped> {
    if let Some(registry) = plugins {
        match registry.match_fetch_handler(url) {
            Err(err) => return Err(skipped(url, "plugin", err.to_string())),
            Ok(Some(plugin)) => {
                let plugin_id = plugin.id.clone();
                let when = plugin.effective_when();
                match when {
                    rustscrapling_fetch::FetchHandlerWhen::Always => {
                        return invoke_research_fetch_handler(
                            registry,
                            plugin_id,
                            url.to_owned(),
                            tier,
                            timeout,
                        )
                        .await;
                    }
                    rustscrapling_fetch::FetchHandlerWhen::Prefer => {
                        if let Ok(resp) = invoke_research_fetch_handler(
                            Arc::clone(&registry),
                            plugin_id,
                            url.to_owned(),
                            tier,
                            timeout,
                        )
                        .await
                        {
                            return Ok(resp);
                        }
                        return fetcher
                            .fetch(HttpRequest::get(url.to_owned()), tier)
                            .await
                            .map_err(|e| skipped(url, e.kind.as_str(), e.message));
                    }
                    rustscrapling_fetch::FetchHandlerWhen::Fallback => {
                        return match fetcher.fetch(HttpRequest::get(url.to_owned()), tier).await {
                            Ok(resp) => Ok(resp),
                            Err(_) => {
                                invoke_research_fetch_handler(
                                    registry,
                                    plugin_id,
                                    url.to_owned(),
                                    tier,
                                    timeout,
                                )
                                .await
                            }
                        };
                    }
                }
            }
            Ok(None) => {}
        }
    }
    fetcher
        .fetch(HttpRequest::get(url.to_owned()), tier)
        .await
        .map_err(|e| skipped(url, e.kind.as_str(), e.message))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_one_timed(
    backend: &ResearchBackend,
    url: String,
    tier: FetchTier,
    timeout: std::time::Duration,
    query: &str,
    warc: Option<&WarcWriter>,
    filters: &crate::research_filters::ResolvedResearchFilters,
    plugins: Option<Arc<rustscrapling_fetch::PluginRegistry>>,
) -> Result<
    (
        String,
        ProvenanceDocument,
        SourceSignal,
        Vec<PrimaryLinkCandidate>,
        FetchOneTimings,
    ),
    Skipped,
> {
    let fetch_started = Instant::now();
    let resp = match backend {
        ResearchBackend::Daemon(client) => {
            let mut req = DaemonFetchRequest::get(url.clone());
            req.tier = match tier {
                FetchTier::Auto => DaemonTier::Auto,
                FetchTier::Http => DaemonTier::Http,
                FetchTier::Browser => DaemonTier::Browser,
                FetchTier::Headed => DaemonTier::Headed,
            };
            let result = tokio::time::timeout(timeout, client.fetch(req))
                .await
                .map_err(|_| skipped(&url, "timeout", "daemon fetch timed out"))?
                .map_err(|e| skipped(&url, &e.kind, e.message))?;
            FetchResponse::new(
                result.status,
                result.final_url,
                result.headers,
                result.body,
                match result.tier {
                    DaemonTier::Auto => FetchTier::Auto,
                    DaemonTier::Http => FetchTier::Http,
                    DaemonTier::Browser => FetchTier::Browser,
                    DaemonTier::Headed => FetchTier::Headed,
                },
            )
            .with_optional_protocol(result.protocol)
        }
        ResearchBackend::Direct(fetcher) => {
            fetch_direct_with_handlers(fetcher, &url, tier, timeout, plugins).await?
        }
    };
    let fetch_ms = fetch_started.elapsed().as_millis() as u64;
    let extract_started = Instant::now();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if let Some(writer) = warc {
        let rec = WarcRecord::new(
            resp.final_url.clone(),
            now_ms,
            resp.status,
            resp.headers.clone(),
            resp.body.clone(),
        );
        writer
            .append(&rec)
            .map_err(|e| skipped(&url, "warc_write_failed", e))?;
    }
    if !(200..300).contains(&resp.status) {
        return Err(skipped(
            &url,
            "http_status",
            format!("status {}", resp.status),
        ));
    }

    // Reject HTTP 200 browser-check / reCAPTCHA interstitials (e.g. NCBI/PMC
    // "Checking your browser - reCAPTCHA") before they pollute cited research output.
    if let Some(challenge) =
        rustscrapling_fetch::classify_challenge(resp.status, &resp.headers, &resp.body)
    {
        return Err(skipped(
            &url,
            "source_refused",
            format!("challenge interstitial ({})", challenge.kind.as_str()),
        ));
    }

    if let Err(reason) = filters.check_site(&resp.final_url) {
        return Err(skipped(&url, "filtered_site", reason));
    }

    let content_type = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str());
    let last_modified = crate::research_filters::last_modified_header(&resp.headers);
    let pdf_body = is_pdf(content_type, &resp.body);
    if let Err(reason) = filters.check_filetype(&resp.final_url, content_type, pdf_body) {
        return Err(skipped(&url, "filtered_filetype", reason));
    }
    let prov_meta = ProvenanceMeta {
        source_url: resp.final_url.clone(),
        fetched_at_unix_ms: now_ms,
        status: resp.status,
    };

    if pdf_body {
        let page = extract_pdf_page(
            &resp.body,
            PdfExtractOptions::default(),
            ExtractOptions {
                page_url: Some(&resp.final_url),
                query: Some(query),
                content_language: None,
            },
        )
        .map_err(|e| skipped(&url, "pdf_extract_failed", e.to_string()))?;
        if let Err(reason) = filters.check_date(
            page.metadata.published_at.as_deref(),
            page.metadata.modified_at.as_deref(),
            last_modified,
        ) {
            return Err(skipped(&url, "filtered_date", reason));
        }
        let digest = sha256_digest(&resp.body);
        let mut doc = provenance_from_extracted_page(&page, &resp.body, &prov_meta, "/pdf");
        if doc.blocks.is_empty() {
            return Err(skipped(&url, "empty_extraction", "no citable text blocks"));
        }
        let signal = classify_source(&SourceClassificationInput {
            url: &doc.source_url,
            title: page.metadata.title.as_deref(),
            author: page.metadata.author.as_deref(),
            published_at: page.metadata.published_at.as_deref(),
            modified_at: page.metadata.modified_at.as_deref(),
            text: &page.text,
            headings: &page.headings,
            outbound_link_count: 0,
            primary_link_count: 0,
            is_pdf: true,
        });
        doc.apply_source_signal(&signal);
        let canonical_ids =
            super::citations::extract_canonical_identifiers(&doc.source_url, &page.text);
        let _ = super::citations::enrich_provenance_citations(&mut doc, &[], &[], &canonical_ids);
        let extract_ms = extract_started.elapsed().as_millis() as u64;
        return Ok((
            digest,
            doc,
            signal,
            Vec::new(),
            FetchOneTimings {
                fetch_ms,
                extract_ms,
            },
        ));
    }

    // The same charset resolution as `get`/`auto`: header, <meta>, BOM, UTF-8.
    let html = ContentInput::from(&resp)
        .decode_source()
        .map_err(|e| skipped(&url, e.kind.as_str(), e.message))?;
    let digest = sha256_digest(html.as_bytes());
    let mut doc = extract_with_provenance(&html, &prov_meta, Some(query))
        .map_err(|e| skipped(&url, "extract_failed", e))?;
    if doc.blocks.is_empty() {
        return Err(skipped(&url, "empty_extraction", "no citable text blocks"));
    }
    let full_text_cap: usize = doc.blocks.iter().map(|b| b.text.len() + 1).sum();
    let mut full_text = String::with_capacity(full_text_cap);
    for (i, b) in doc.blocks.iter().enumerate() {
        if i > 0 {
            full_text.push('\n');
        }
        full_text.push_str(&b.text);
    }
    if let Some(reason) = rustscrapling_extract::detect_truncated_login_wall(&full_text) {
        return Err(skipped(
            &url,
            "login_wall",
            format!("truncated by login wall ({reason})"),
        ));
    }

    let (
        outbound_link_count,
        primary_links,
        inline_links,
        author,
        published_at,
        modified_at,
        headings,
    ) = match parse_html5(&html, &Html5Options::default()) {
        Ok(dom) => {
            let (outbound, cands) = extract_primary_links_from_dom(&dom, &doc.source_url);
            let inline = super::citations::extract_inline_links_from_dom(&dom, &doc.source_url);
            match extract_dom(
                &dom,
                ExtractOptions {
                    page_url: Some(&doc.source_url),
                    query: Some(query),
                    content_language: None,
                },
            ) {
                Ok(page) => (
                    outbound,
                    cands,
                    inline,
                    page.metadata.author,
                    page.metadata.published_at,
                    page.metadata.modified_at,
                    page.headings,
                ),
                Err(_) => (outbound, cands, inline, None, None, None, Vec::new()),
            }
        }
        Err(_) => (0, Vec::new(), Vec::new(), None, None, None, Vec::new()),
    };

    if let Err(reason) = filters.check_date(
        published_at.as_deref(),
        modified_at.as_deref(),
        last_modified,
    ) {
        return Err(skipped(&url, "filtered_date", reason));
    }

    let signal = classify_source(&SourceClassificationInput {
        url: &doc.source_url,
        title: doc.title.as_deref(),
        author: author.as_deref(),
        published_at: published_at.as_deref(),
        modified_at: modified_at.as_deref(),
        text: &full_text,
        headings: &headings,
        outbound_link_count,
        primary_link_count: primary_links.len(),
        is_pdf: false,
    });
    doc.apply_source_signal(&signal);
    let canonical_ids = super::citations::extract_canonical_identifiers(&doc.source_url, &html);
    let _ = super::citations::enrich_provenance_citations(
        &mut doc,
        &inline_links,
        &primary_links,
        &canonical_ids,
    );
    let extract_ms = extract_started.elapsed().as_millis() as u64;
    Ok((
        digest,
        doc,
        signal,
        primary_links,
        FetchOneTimings {
            fetch_ms,
            extract_ms,
        },
    ))
}

pub(crate) fn format_provider_http_error(err: &rustscrapling_http::HttpError) -> String {
    use rustscrapling_http::ErrorKind;

    let (kind, hint) = match err.kind {
        ErrorKind::ConnectionRefused | ErrorKind::Transport => (
            "transport",
            "Search provider connection failed; verify RUSTXNG_ENDPOINT / --provider-url is running and reachable, then retry",
        ),
        ErrorKind::Timeout => (
            "timeout",
            "Search provider timed out; check provider status or increase --timeout and retry",
        ),
        ErrorKind::Dns => (
            "dns",
            "Could not resolve search provider host; check RUSTXNG_ENDPOINT / --provider-url and DNS",
        ),
        ErrorKind::ConnectionReset => ("connection_reset", err.hint()),
        ErrorKind::UnexpectedEof => ("unexpected_eof", err.hint()),
        ErrorKind::Proxy => (
            "proxy",
            "Proxy error contacting search provider; verify proxy settings or retry with --direct",
        ),
        ErrorKind::Blocked => (
            "blocked_by_policy",
            "Search provider URL was blocked by network policy",
        ),
        ErrorKind::InvalidRequest => ("invalid_request", err.hint()),
        other => (other.as_str(), err.hint()),
    };
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": format!("querying search provider URL: {err}"),
            "hint": hint,
        }
    })
    .to_string()
}

pub(crate) fn format_provider_status_error(status: u16) -> String {
    let (kind, hint) = match status {
        429 => (
            "rate_limited",
            "Search provider rate limited the request; wait and retry",
        ),
        500..=599 => (
            "transport",
            "Search provider returned a server error; check provider health and retry",
        ),
        401 | 403 => (
            "blocked",
            "Search provider refused access; check provider authentication or permissions",
        ),
        _ => (
            "http_status",
            "Check search provider endpoint and ensure JSON output format is enabled",
        ),
    };
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": format!(
                "search provider answered HTTP {status} (is the JSON format enabled?)"
            ),
            "hint": hint,
            "status": status,
        }
    })
    .to_string()
}
