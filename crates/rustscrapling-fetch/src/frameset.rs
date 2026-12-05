//! Same-origin `<frameset>` / `<frame>` / `<iframe>` extraction (#126).
//!
//! Legacy sites built around `<frameset>` carry their readable text inside
//! child `<frame src="...">` documents (often in legacy charsets such as
//! Shift_JIS). When a page consists solely of a `<frameset>` with no usable
//! body text, this module fetches same-origin frames up to bounded count and
//! depth, decodes each frame according to its own declared charset, and merges
//! them into one UTF-8 HTML document while recording per-frame attribution.

use std::collections::{HashSet, VecDeque};

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::NodeKind;
use rustscrapling_extract::{extract, ExtractOptions};
use rustscrapling_http::{HttpClient, HttpRequest};
use serde::{Deserialize, Serialize};
use url::Url;

/// Maximum number of child frames fetched for a single frameset document.
pub const MAX_FRAMES: usize = 8;

/// Maximum nesting depth of `<frameset>` documents followed.
pub const MAX_FRAME_DEPTH: usize = 2;

/// Summary of one frame fetched and merged into a frameset extraction.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct FrameSummary {
    pub url: String,
    pub chars: usize,
}

/// Combined HTML and per-frame accounting produced by [`fetch_frameset_html`].
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct FramesetResult {
    pub combined_html: String,
    pub frames: Vec<FrameSummary>,
}

/// Inspect `html` and, if it is a `<frameset>`-only page, return its resolved
/// same-origin `<frame>` / `<iframe>` URLs in document order.
///
/// Cross-origin URLs and non-HTTP(S) URLs are rejected.
pub fn extract_same_origin_frame_urls(html: &str, base_url: &str) -> Option<Vec<String>> {
    if !html.to_ascii_lowercase().contains("<frameset") {
        return None;
    }
    let base = Url::parse(base_url).ok()?;
    if !matches!(base.scheme(), "http" | "https") {
        return None;
    }
    let base_origin = base.origin();
    let dom = parse_html(html, &Html5Options::default()).ok()?;

    let mut has_frameset = false;
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut title_text = String::new();

    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if node.kind != NodeKind::Element {
            continue;
        }
        match node.tag.as_ref() {
            "frameset" => has_frameset = true,
            "title" if title_text.is_empty() => {
                title_text = dom.text_content(id);
            }
            "frame" | "iframe" => {
                if let Some(raw_src) = dom.attr(id, "src").map(str::trim).filter(|s| !s.is_empty())
                {
                    if let Ok(resolved) = base.join(raw_src) {
                        if matches!(resolved.scheme(), "http" | "https")
                            && resolved.origin() == base_origin
                            && resolved.username().is_empty()
                            && resolved.password().is_none()
                        {
                            let canonical = resolved.to_string();
                            if seen.insert(canonical.clone()) {
                                urls.push(canonical);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if !has_frameset {
        return None;
    }
    Some(urls)
}

/// Fetch and merge same-origin frames for a `<frameset>`-only page using
/// `http` (which enforces D-042 private/internal address blocking when
/// configured).
///
/// Returns `None` when `root_html` is not a `<frameset>`-only page or when no
/// same-origin frames with usable content could be fetched.
pub async fn fetch_frameset_html(
    http: &HttpClient,
    root_html: &str,
    root_url: &str,
) -> Option<FramesetResult> {
    let initial_urls = extract_same_origin_frame_urls(root_html, root_url)?;
    if initial_urls.is_empty() {
        return None;
    }

    let root_title = extract_title(root_html);
    let mut visited: HashSet<String> = HashSet::new();
    if let Ok(parsed) = Url::parse(root_url) {
        visited.insert(parsed.to_string());
    }

    let mut queue: VecDeque<(String, usize)> = VecDeque::new();
    for url in initial_urls {
        if visited.insert(url.clone()) {
            queue.push_back((url, 1));
        }
    }

    let mut fetched_count = 0usize;
    let mut sections: Vec<String> = Vec::new();
    let mut frames: Vec<FrameSummary> = Vec::new();

    while let Some((frame_url, depth)) = queue.pop_front() {
        if fetched_count >= MAX_FRAMES {
            break;
        }
        fetched_count += 1;

        let Ok(resp) = http.request(HttpRequest::get(&frame_url)).await else {
            continue;
        };
        if !(200..300).contains(&resp.status) {
            continue;
        }
        // Verify post-redirect origin still matches the root origin.
        if !same_origin(root_url, &resp.final_url) {
            continue;
        }
        let input = crate::ContentInput::from(&resp);
        let Ok(decoded) = input.decode_source() else {
            continue;
        };

        // Nested frameset: expand child frames if within depth budget.
        if let Some(nested_urls) = extract_same_origin_frame_urls(&decoded, &resp.final_url) {
            if depth < MAX_FRAME_DEPTH {
                for nested in nested_urls {
                    if visited.insert(nested.clone()) {
                        queue.push_back((nested, depth + 1));
                    }
                }
            }
            continue;
        }

        let Ok(page) = extract(
            &decoded,
            ExtractOptions {
                page_url: Some(&resp.final_url),
                query: None,
                content_language: input.header("content-language"),
            },
        ) else {
            continue;
        };

        let chars = page.stats.extracted_chars;
        frames.push(FrameSummary {
            url: resp.final_url.clone(),
            chars,
        });
        if chars > 0 && !page.html.trim().is_empty() {
            sections.push(format!("<section>{}</section>", page.html));
        }
    }

    if sections.is_empty() {
        return None;
    }

    let mut combined = String::from("<!doctype html><html><head><meta charset=\"utf-8\">");
    if let Some(title) = root_title {
        combined.push_str("<title>");
        push_escaped(&title, &mut combined);
        combined.push_str("</title>");
    }
    combined.push_str("</head><body><main>");
    for section in sections {
        combined.push_str(&section);
    }
    combined.push_str("</main></body></html>");

    Some(FramesetResult {
        combined_html: combined,
        frames,
    })
}

fn same_origin(a: &str, b: &str) -> bool {
    match (Url::parse(a), Url::parse(b)) {
        (Ok(ua), Ok(ub)) => ua.origin() == ub.origin(),
        _ => false,
    }
}

fn extract_title(html: &str) -> Option<String> {
    let dom = parse_html(html, &Html5Options::default()).ok()?;
    for id in dom.descendants_or_self(dom.root) {
        if dom.node(id).kind == NodeKind::Element && dom.node(id).tag == "title" {
            let text = dom.text_content(id);
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn push_escaped(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
}
