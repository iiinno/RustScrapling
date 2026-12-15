use std::borrow::Cow;
use std::collections::HashMap;

use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::{Dom, NodeId};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde_json::Value;
use url::Url;

use super::http_and_health::contains_ascii_ci;
use super::render_and_cache::*;
use super::*;
use crate::sources_common::{
    decode_xml_entities, extract_xml_blocks, extract_xml_tag_attr as extract_xml_attr, strip_cdata,
    JsonScanner,
};

// ---------------------------------------------------------------------------
// XML (Atom / RSS 2.0) Parser — Single-Pass Streaming Scanner
// ---------------------------------------------------------------------------

/// Find the first ASCII case-insensitive occurrence of `needle` (must be ASCII) in `haystack`.
#[inline]
fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return Some(0);
    }
    if n.len() > h.len() {
        return None;
    }
    let first_l = n[0].to_ascii_lowercase();
    let first_u = n[0].to_ascii_uppercase();
    let mut i = 0usize;
    let end = h.len() - n.len();
    while i <= end {
        let b = h[i];
        if (b == first_l || b == first_u) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Zero-alloc iterator over `<tag ...>inner</tag>` blocks without pre-allocating a `Vec`.
struct XmlBlockIter<'a> {
    rest: &'a str,
    open_prefix: &'static str,
    close_tag: &'static str,
}

impl<'a> XmlBlockIter<'a> {
    fn new(xml: &'a str, open_prefix: &'static str, close_tag: &'static str) -> Self {
        Self {
            rest: xml,
            open_prefix,
            close_tag,
        }
    }
}

impl<'a> Iterator for XmlBlockIter<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let prefix_len = self.open_prefix.len();
        let close_len = self.close_tag.len();
        loop {
            let start = find_ascii_ci(self.rest, self.open_prefix)?;
            let after_name = start + prefix_len;
            let bytes = self.rest.as_bytes();
            let boundary_ok = bytes
                .get(after_name)
                .is_some_and(|&b| matches!(b, b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/'));
            if !boundary_ok {
                self.rest = &self.rest[after_name..];
                continue;
            }
            let gt_rel = self.rest[after_name..].find('>')?;
            let open_end = after_name + gt_rel;
            let tag_header = &self.rest[start..=open_end];
            if tag_header.ends_with("/>") {
                self.rest = &self.rest[open_end + 1..];
                continue;
            }
            let inner_start = open_end + 1;
            let close_rel = find_ascii_ci(&self.rest[inner_start..], self.close_tag)?;
            let inner = &self.rest[inner_start..inner_start + close_rel];
            self.rest = &self.rest[inner_start + close_rel + close_len..];
            return Some(inner);
        }
    }
}

/// Extract the first `<tag ...>inner</tag>` slice directly without allocating a `Vec`.
#[inline]
fn extract_first_xml_slice<'a>(
    xml: &'a str,
    open_prefix: &str,
    close_tag: &str,
) -> Option<&'a str> {
    let mut rest = xml;
    let prefix_len = open_prefix.len();
    loop {
        let start = find_ascii_ci(rest, open_prefix)?;
        let after_name = start + prefix_len;
        let bytes = rest.as_bytes();
        let boundary_ok = bytes
            .get(after_name)
            .is_some_and(|&b| matches!(b, b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/'));
        if !boundary_ok {
            rest = &rest[after_name..];
            continue;
        }
        let gt_rel = rest[after_name..].find('>')?;
        let open_end = after_name + gt_rel;
        if rest[start..=open_end].ends_with("/>") {
            rest = &rest[open_end + 1..];
            continue;
        }
        let inner_start = open_end + 1;
        let close_rel = find_ascii_ci(&rest[inner_start..], close_tag)?;
        return Some(strip_cdata(&rest[inner_start..inner_start + close_rel]).trim());
    }
}

/// Decode XML entities only when `&` is present (avoids extra scan on clean strings).
#[inline]
fn decode_xml_cow(s: &str) -> Cow<'_, str> {
    if s.as_bytes().contains(&b'&') {
        Cow::Owned(decode_xml_entities(s))
    } else {
        Cow::Borrowed(s)
    }
}

pub(super) fn parse_reddit_feed_posts(xml: &str) -> Result<Vec<RawPost>, ChannelFailure> {
    parse_reddit_feed_posts_limit(xml, usize::MAX)
}

pub(super) fn parse_reddit_feed_posts_limit(
    xml: &str,
    limit: usize,
) -> Result<Vec<RawPost>, ChannelFailure> {
    if !contains_ascii_ci(xml, "<feed") && !contains_ascii_ci(xml, "<rss") {
        return Err(ChannelFailure::new(
            FailureKind::ParseError,
            None,
            "response is neither Atom (<feed>) nor RSS (<rss>)",
        ));
    }

    let cap = limit.min(64);
    let mut posts = Vec::with_capacity(cap);
    if contains_ascii_ci(xml, "<entry") {
        for block in XmlBlockIter::new(xml, "<entry", "</entry>") {
            if posts.len() >= limit {
                break;
            }
            if let Some(post) = parse_atom_entry(block) {
                posts.push(post);
            }
        }
    } else if contains_ascii_ci(xml, "<item") {
        for block in XmlBlockIter::new(xml, "<item", "</item>") {
            if posts.len() >= limit {
                break;
            }
            if let Some(post) = parse_rss_item(block) {
                posts.push(post);
            }
        }
    }
    Ok(posts)
}

pub(super) fn parse_reddit_comments_feed(
    xml: &str,
    post_id: &str,
) -> Result<(Option<RawPost>, Vec<RawComment>), ChannelFailure> {
    if !contains_ascii_ci(xml, "<feed") && !contains_ascii_ci(xml, "<rss") {
        return Err(ChannelFailure::new(
            FailureKind::ParseError,
            None,
            "comments response is neither Atom (<feed>) nor RSS (<rss>)",
        ));
    }

    let entries = parse_reddit_feed_posts(xml)?;
    let mut post: Option<RawPost> = None;
    let mut comments = Vec::new();
    let post_id_seg = format!("/{post_id}/");

    for (idx, entry) in entries.into_iter().enumerate() {
        let is_submission = idx == 0
            && (entry.id.as_deref() == Some(post_id)
                || !entry.url.contains(&post_id_seg)
                || !url_has_comment_id(&entry.url, post_id));
        if is_submission && post.is_none() {
            post = Some(entry);
        } else {
            let cid = extract_comment_id_from_url(&entry.url).or(entry.id);
            let body = if entry.body.trim().is_empty() {
                entry.title
            } else {
                entry.body
            };
            comments.push(RawComment {
                id: cid,
                parent_id: Some(format!("t3_{post_id}")),
                author: entry.author,
                score: entry.score,
                created_utc: entry.created_utc,
                depth: 0,
                body,
                ..RawComment::default()
            });
        }
    }

    Ok((post, comments))
}

pub(super) fn parse_atom_entry(block: &str) -> Option<RawPost> {
    let title = extract_first_xml_slice(block, "<title", "</title>")
        .map(|s| decode_xml_cow(s).into_owned())
        .unwrap_or_default();
    let link = extract_xml_attr(block, "link", "href")
        .map(|s| decode_xml_cow(&s).into_owned())
        .or_else(|| {
            extract_first_xml_slice(block, "<link", "</link>")
                .map(|s| decode_xml_cow(s).into_owned())
        })
        .unwrap_or_default();
    if title.is_empty() && link.is_empty() {
        return None;
    }

    let raw_id = extract_first_xml_slice(block, "<id", "</id>");
    let id = extract_post_id_from_url(&link).or_else(|| {
        raw_id.map(|s| {
            let decoded = decode_xml_cow(s);
            decoded
                .strip_prefix("t3_")
                .or_else(|| decoded.strip_prefix("t1_"))
                .unwrap_or(decoded.as_ref())
                .to_owned()
        })
    });

    let author = extract_first_xml_slice(block, "<author", "</author>")
        .and_then(|a| extract_first_xml_slice(a, "<name", "</name>"))
        .map(|s| {
            let decoded = decode_xml_cow(s);
            decoded.trim_start_matches("/u/").to_owned()
        });

    let subreddit = extract_xml_attr(block, "category", "term")
        .map(|s| decode_xml_cow(&s).into_owned())
        .or_else(|| extract_subreddit_from_url(&link));

    let created_utc = extract_first_xml_slice(block, "<updated", "</updated>")
        .or_else(|| extract_first_xml_slice(block, "<published", "</published>"))
        .map(|s| {
            let decoded = decode_xml_cow(s);
            normalize_timestamp_str(&decoded)
        });

    let content_raw = extract_first_xml_slice(block, "<content", "</content>")
        .or_else(|| extract_first_xml_slice(block, "<summary", "</summary>"))
        .unwrap_or("");
    let body = if content_raw.is_empty() {
        String::new()
    } else {
        let decoded = decode_xml_cow(content_raw);
        html_to_plain_text(&decoded)
    };

    let permalink = extract_permalink_from_url(&link);

    Some(RawPost {
        id,
        title,
        author,
        subreddit,
        url: link,
        permalink,
        score: None,
        num_comments: None,
        created_utc,
        body,
        ..RawPost::default()
    })
}

pub(super) fn parse_rss_item(block: &str) -> Option<RawPost> {
    let title = extract_first_xml_slice(block, "<title", "</title>")
        .map(|s| decode_xml_cow(s).into_owned())
        .unwrap_or_default();
    let link = extract_first_xml_slice(block, "<link", "</link>")
        .map(|s| decode_xml_cow(s).into_owned())
        .unwrap_or_default();
    if title.is_empty() && link.is_empty() {
        return None;
    }

    let id = extract_post_id_from_url(&link).or_else(|| {
        extract_first_xml_slice(block, "<guid", "</guid>").map(|s| decode_xml_cow(s).into_owned())
    });
    let author = extract_first_xml_slice(block, "<author", "</author>")
        .or_else(|| extract_first_xml_slice(block, "<dc:creator", "</dc:creator>"))
        .map(|s| {
            let decoded = decode_xml_cow(s);
            decoded.trim_start_matches("/u/").to_owned()
        });
    let subreddit = extract_first_xml_slice(block, "<category", "</category>")
        .map(|s| decode_xml_cow(s).into_owned())
        .or_else(|| extract_subreddit_from_url(&link));
    let created_utc = extract_first_xml_slice(block, "<pubDate", "</pubDate>").map(|s| {
        let decoded = decode_xml_cow(s);
        normalize_timestamp_str(&decoded)
    });
    let desc = extract_first_xml_slice(block, "<description", "</description>").unwrap_or("");
    let body = if desc.is_empty() {
        String::new()
    } else {
        let decoded = decode_xml_cow(desc);
        html_to_plain_text(&decoded)
    };
    let permalink = extract_permalink_from_url(&link);

    Some(RawPost {
        id,
        title,
        author,
        subreddit,
        url: link,
        permalink,
        score: None,
        num_comments: None,
        created_utc,
        body,
        ..RawPost::default()
    })
}

#[allow(dead_code)]
pub(super) fn extract_xml_text(xml: &str, tag: &str) -> Option<String> {
    let raw = extract_xml_blocks(xml, tag).into_iter().next()?;
    Some(strip_cdata(raw).trim().to_owned())
}

/// Single-pass HTML-to-plain-text + entity decode + whitespace collapse.
pub(super) fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len().min(4096));
    let bytes = html.as_bytes();
    let mut in_tag = false;
    let mut prev_space = false;
    let mut i = 0usize;

    let push_collapsed = |out: &mut String, prev_space: &mut bool, ch: char| {
        if ch == '\n' {
            if out.ends_with(' ') {
                out.pop();
            }
            if !out.ends_with("\n\n") && !out.is_empty() {
                out.push('\n');
            }
            *prev_space = false;
        } else if ch.is_whitespace() {
            if !*prev_space && !out.is_empty() && !out.ends_with('\n') {
                out.push(' ');
                *prev_space = true;
            }
        } else {
            out.push(ch);
            *prev_space = false;
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if in_tag {
            if b == b'>' {
                in_tag = false;
            }
            i += 1;
            continue;
        }
        if b == b'<' {
            in_tag = true;
            if !prev_space && !out.is_empty() && !out.ends_with('\n') {
                out.push(' ');
                prev_space = true;
            }
            i += 1;
            continue;
        }
        if b == b'&' {
            if let Some(semi_rel) = bytes[i + 1..bytes.len().min(i + 12)]
                .iter()
                .position(|&c| c == b';')
            {
                let entity = &html[i + 1..i + 1 + semi_rel];
                let decoded_char = match entity {
                    "amp" => Some('&'),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "quot" => Some('"'),
                    "apos" | "#39" | "#x27" => Some('\''),
                    "nbsp" | "#160" | "#xA0" | "#xa0" => Some(' '),
                    s if s.starts_with("#x") || s.starts_with("#X") => {
                        u32::from_str_radix(&s[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    s if s.starts_with('#') => s[1..].parse::<u32>().ok().and_then(char::from_u32),
                    _ => None,
                };
                if let Some(ch) = decoded_char {
                    push_collapsed(&mut out, &mut prev_space, ch);
                    i += semi_rel + 2;
                    continue;
                }
            }
        }
        if b < 0x80 {
            push_collapsed(&mut out, &mut prev_space, b as char);
            i += 1;
        } else {
            let ch = html[i..].chars().next().unwrap();
            push_collapsed(&mut out, &mut prev_space, ch);
            i += ch.len_utf8();
        }
    }

    while out.ends_with([' ', '\n']) {
        out.pop();
    }
    out
}

pub(super) fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch == '\n' {
            if out.ends_with(' ') {
                out.pop();
            }
            if !out.ends_with("\n\n") && !out.is_empty() {
                out.push('\n');
            }
            prev_space = false;
        } else if ch.is_whitespace() {
            if !prev_space && !out.is_empty() && !out.ends_with('\n') {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

// ---------------------------------------------------------------------------
// Redlib HTML Parser (Listing + Post / Comment Tree)
// ---------------------------------------------------------------------------

pub(super) fn select_elements(dom: &Dom, root: NodeId, selector: &str) -> Vec<NodeId> {
    css(dom, root, selector)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|sel| match sel {
            Selection::Element(id) => Some(id),
            Selection::Text(_) => None,
        })
        .collect()
}

pub(super) fn node_text(dom: &Dom, id: NodeId) -> String {
    collapse_whitespace(&dom.text_content(id))
}

pub(super) fn node_attr(dom: &Dom, id: NodeId, name: &str) -> Option<String> {
    dom.attr(id, name).map(str::to_owned)
}

pub(super) fn parse_redlib_listing_html(html: &str, base_url: &str) -> Vec<RawPost> {
    let Ok(dom) = parse_html5(html, &Html5Options::default()) else {
        return Vec::new();
    };
    let Some(root) = dom.document_element() else {
        return Vec::new();
    };
    let mut post_nodes = select_elements(&dom, root, ".post");
    if post_nodes.is_empty() {
        post_nodes = select_elements(&dom, root, "article");
    }

    let mut posts = Vec::new();
    for node in post_nodes {
        let title_link = select_elements(&dom, node, ".post_title a, h2.post_title a, h2 a")
            .into_iter()
            .next();
        let title = title_link
            .map(|id| node_text(&dom, id))
            .or_else(|| {
                select_elements(&dom, node, ".post_title, h2")
                    .into_iter()
                    .next()
                    .map(|id| node_text(&dom, id))
            })
            .unwrap_or_default();

        if title.is_empty() {
            continue;
        }

        let href = title_link
            .and_then(|id| node_attr(&dom, id, "href"))
            .or_else(|| {
                select_elements(&dom, node, "a.post_comments, a[href*='/comments/']")
                    .into_iter()
                    .next()
                    .and_then(|id| node_attr(&dom, id, "href"))
            })
            .unwrap_or_default();

        let resolved_url = resolve_url_against(base_url, &href);
        let permalink = extract_permalink_from_url(&resolved_url);
        let id = node_attr(&dom, node, "id")
            .map(|s| s.trim_start_matches("t3_").to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| extract_post_id_from_url(&resolved_url));

        let author = select_elements(&dom, node, ".post_author, a[href*='/u/']")
            .into_iter()
            .next()
            .map(|id| {
                node_text(&dom, id)
                    .trim_start_matches("u/")
                    .trim_start_matches("/u/")
                    .to_owned()
            })
            .filter(|s| !s.is_empty());

        let subreddit = select_elements(&dom, node, ".post_subreddit, a[href*='/r/']")
            .into_iter()
            .next()
            .map(|id| {
                node_text(&dom, id)
                    .trim_start_matches("r/")
                    .trim_start_matches("/r/")
                    .to_owned()
            })
            .filter(|s| !s.is_empty() && !s.contains(' '))
            .or_else(|| extract_subreddit_from_url(&resolved_url));

        let score = select_elements(&dom, node, ".post_score")
            .into_iter()
            .next()
            .and_then(|id| parse_int_prefix(&node_text(&dom, id)));

        let num_comments = select_elements(&dom, node, ".post_comments")
            .into_iter()
            .next()
            .and_then(|id| parse_uint_prefix(&node_text(&dom, id)));

        let created_utc = select_elements(&dom, node, "time, .created")
            .into_iter()
            .next()
            .and_then(|id| {
                node_attr(&dom, id, "datetime")
                    .or_else(|| node_attr(&dom, id, "title"))
                    .or_else(|| Some(node_text(&dom, id)))
            })
            .map(|s| normalize_timestamp_str(&s))
            .filter(|s| !s.is_empty());

        let body = select_elements(&dom, node, ".post_body, .md")
            .into_iter()
            .next()
            .map(|id| node_text(&dom, id))
            .unwrap_or_default();

        posts.push(RawPost {
            id,
            title,
            author,
            subreddit,
            url: resolved_url,
            permalink,
            score,
            num_comments,
            created_utc,
            body,
            ..RawPost::default()
        });
    }

    posts
}

pub(super) fn parse_redlib_post_html(
    html: &str,
    target: &PostTarget,
) -> (Option<RawPost>, Vec<RawComment>) {
    let Ok(dom) = parse_html5(html, &Html5Options::default()) else {
        return (None, Vec::new());
    };
    let Some(root) = dom.document_element() else {
        return (None, Vec::new());
    };

    let post = select_elements(&dom, root, "#post, .post")
        .into_iter()
        .next()
        .and_then(|node| {
            let title = select_elements(&dom, node, ".post_title, h1, h2")
                .into_iter()
                .next()
                .map(|id| node_text(&dom, id))
                .unwrap_or_default();
            let body = select_elements(&dom, node, ".post_body, .md")
                .into_iter()
                .next()
                .map(|id| node_text(&dom, id))
                .unwrap_or_default();
            if title.trim().is_empty() && body.trim().is_empty() {
                return None;
            }
            let author = select_elements(&dom, node, ".post_author")
                .into_iter()
                .next()
                .map(|id| {
                    node_text(&dom, id)
                        .trim_start_matches("u/")
                        .trim_start_matches("/u/")
                        .to_owned()
                })
                .filter(|s| !s.is_empty());
            let score = select_elements(&dom, node, ".post_score")
                .into_iter()
                .next()
                .and_then(|id| parse_int_prefix(&node_text(&dom, id)));
            let created_utc = select_elements(&dom, node, "time, .created")
                .into_iter()
                .next()
                .and_then(|id| {
                    node_attr(&dom, id, "datetime").or_else(|| node_attr(&dom, id, "title"))
                })
                .map(|s| normalize_timestamp_str(&s));

            let permalink = match &target.subreddit {
                Some(sub) => Some(format!("/r/{sub}/comments/{}/", target.post_id)),
                None => Some(format!("/comments/{}/", target.post_id)),
            };
            Some(RawPost {
                id: Some(target.post_id.clone()),
                title,
                author,
                subreddit: target.subreddit.clone(),
                url: format!(
                    "https://www.reddit.com{}",
                    permalink.as_deref().unwrap_or("")
                ),
                permalink,
                score,
                num_comments: None,
                created_utc,
                body,
                ..RawPost::default()
            })
        });

    let comment_nodes = select_elements(&dom, root, ".comment");
    let comment_set: HashMap<NodeId, Option<String>> = comment_nodes
        .iter()
        .map(|&nid| {
            let cid = node_attr(&dom, nid, "id")
                .or_else(|| node_attr(&dom, nid, "data-comment-id"))
                .map(|s| s.trim_start_matches("t1_").to_owned())
                .filter(|s| !s.is_empty());
            (nid, cid)
        })
        .collect();

    let mut comments = Vec::new();
    for nid in comment_nodes {
        // Compute tree depth & parent_id by walking DOM ancestors.
        let mut depth = 0usize;
        let mut parent_comment_id: Option<String> = None;
        let mut cur = dom.parent(nid);
        while let Some(anc) = cur {
            if let Some(anc_cid) = comment_set.get(&anc) {
                if parent_comment_id.is_none() {
                    parent_comment_id = anc_cid.as_ref().map(|c| format!("t1_{c}"));
                }
                depth += 1;
            }
            cur = dom.parent(anc);
        }
        let parent_id = parent_comment_id.or_else(|| Some(format!("t3_{}", target.post_id)));

        // Direct comment fields (prefer first .comment_body inside this comment).
        let body = select_elements(&dom, nid, ".comment_body")
            .into_iter()
            .next()
            .map(|id| node_text(&dom, id))
            .unwrap_or_default();
        if body.is_empty() {
            continue;
        }
        let author = select_elements(&dom, nid, ".comment_author")
            .into_iter()
            .next()
            .map(|id| {
                node_text(&dom, id)
                    .trim_start_matches("u/")
                    .trim_start_matches("/u/")
                    .to_owned()
            })
            .filter(|s| !s.is_empty());
        let score = select_elements(&dom, nid, ".comment_score")
            .into_iter()
            .next()
            .and_then(|id| parse_int_prefix(&node_text(&dom, id)));
        let created_utc = select_elements(&dom, nid, "time, .created")
            .into_iter()
            .next()
            .and_then(|id| node_attr(&dom, id, "datetime").or_else(|| node_attr(&dom, id, "title")))
            .map(|s| normalize_timestamp_str(&s));

        comments.push(RawComment {
            id: comment_set.get(&nid).cloned().flatten(),
            parent_id,
            author,
            score,
            created_utc,
            depth,
            body,
            ..RawComment::default()
        });
    }

    (post, comments)
}

// ---------------------------------------------------------------------------
// Arctic Shift JSON Parser
// ---------------------------------------------------------------------------

pub(super) fn parse_arctic_shift_posts_json(raw: &str) -> Result<Vec<RawPost>, ChannelFailure> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| {
        ChannelFailure::new(
            FailureKind::ParseError,
            None,
            format!("invalid Arctic Shift JSON: {e}"),
        )
    })?;

    let rows = parsed
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())
        .ok_or_else(|| {
            ChannelFailure::new(
                FailureKind::ParseError,
                None,
                "Arctic Shift JSON missing `data` array",
            )
        })?;

    let mut posts = Vec::with_capacity(rows.len());
    for row in rows {
        let title = row
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let id = row.get("id").and_then(Value::as_str).map(str::to_owned);
        let subreddit = row
            .get("subreddit")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let permalink = row
            .get("permalink")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| match (subreddit.as_deref(), id.as_deref()) {
                (Some(sub), Some(pid)) => Some(format!("/r/{sub}/comments/{pid}/")),
                _ => None,
            });
        let url = row
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                permalink
                    .as_ref()
                    .map(|p| format!("https://www.reddit.com{p}"))
            })
            .unwrap_or_default();
        if title.is_empty() && url.is_empty() {
            continue;
        }
        let author = row.get("author").and_then(Value::as_str).map(str::to_owned);
        let score = row.get("score").and_then(Value::as_i64);
        let num_comments = row.get("num_comments").and_then(Value::as_u64);
        let created_utc = row.get("created_utc").and_then(value_to_iso_utc);
        let body = row
            .get("selftext")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();

        posts.push(RawPost {
            id,
            title,
            author,
            subreddit,
            url,
            permalink,
            score,
            num_comments,
            created_utc,
            body,
            flair: non_empty_str(row.get("link_flair_text")),
            upvote_ratio: row.get("upvote_ratio").and_then(Value::as_f64),
            awards: row
                .get("total_awards_received")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0),
            is_nsfw: row.get("over_18").and_then(Value::as_bool),
            is_spoiler: row.get("spoiler").and_then(Value::as_bool),
            is_stickied: row.get("stickied").and_then(Value::as_bool),
            domain: non_empty_str(row.get("domain")),
            media_url: extract_reddit_media_url(row),
            crosspost_parent: extract_crosspost_parent(row),
        });
    }
    Ok(posts)
}

pub(super) fn parse_arctic_shift_comments_json(
    raw: &str,
) -> Result<Vec<RawComment>, ChannelFailure> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| {
        ChannelFailure::new(
            FailureKind::ParseError,
            None,
            format!("invalid Arctic Shift comments JSON: {e}"),
        )
    })?;

    let rows = parsed
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())
        .ok_or_else(|| {
            ChannelFailure::new(
                FailureKind::ParseError,
                None,
                "Arctic Shift comments JSON missing `data` array",
            )
        })?;

    let mut parent_by_id: HashMap<String, String> = HashMap::new();
    let mut raw_comments = Vec::with_capacity(rows.len());

    for row in rows {
        let body = row
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if body.is_empty() {
            continue;
        }
        let id = row.get("id").and_then(Value::as_str).map(str::to_owned);
        let parent_id = row
            .get("parent_id")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let (Some(cid), Some(pid)) = (&id, &parent_id) {
            parent_by_id.insert(cid.clone(), pid.clone());
        }
        raw_comments.push(RawComment {
            id,
            parent_id,
            author: row.get("author").and_then(Value::as_str).map(str::to_owned),
            score: row.get("score").and_then(Value::as_i64),
            created_utc: row.get("created_utc").and_then(value_to_iso_utc),
            depth: 0,
            body,
            author_flair: non_empty_str(row.get("author_flair_text")),
            awards: row
                .get("total_awards_received")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0),
            is_submitter: row.get("is_submitter").and_then(Value::as_bool),
            distinguished: non_empty_str(row.get("distinguished")),
            stickied: row.get("stickied").and_then(Value::as_bool),
            controversiality: row
                .get("controversiality")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0),
        });
    }

    // Compute tree depth from parent_id chain (`t3_...` -> 0, `t1_<parent>` -> depth + 1).
    for c in &mut raw_comments {
        let mut depth = 0usize;
        let mut cur_parent = c.parent_id.clone();
        while let Some(pid) = cur_parent {
            if let Some(parent_cid) = pid.strip_prefix("t1_") {
                depth += 1;
                if depth >= 32 {
                    break;
                }
                cur_parent = parent_by_id.get(parent_cid).cloned();
            } else {
                break;
            }
        }
        c.depth = depth;
    }

    Ok(raw_comments)
}

// ---------------------------------------------------------------------------
// site:reddit.com Search Parsers (SearXNG/RustXNG JSON & DDG HTML)
// ---------------------------------------------------------------------------

pub(super) fn parse_json_site_search(
    raw: &str,
    subreddit: Option<&str>,
) -> Result<Vec<RawPost>, ChannelFailure> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| {
        ChannelFailure::new(
            FailureKind::ParseError,
            None,
            format!("invalid search provider JSON: {e}"),
        )
    })?;

    let results = parsed
        .get("results")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())
        .ok_or_else(|| {
            ChannelFailure::new(
                FailureKind::ParseError,
                None,
                "search provider JSON missing `results` array",
            )
        })?;

    let mut posts = Vec::new();
    for item in results {
        let Some(url) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        if !url_matches_reddit(url, subreddit) {
            continue;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let body = item
            .get("content")
            .or_else(|| item.get("snippet"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let created_utc = item
            .get("publishedDate")
            .or_else(|| item.get("published_date"))
            .and_then(value_to_iso_utc);
        posts.push(RawPost {
            id: extract_post_id_from_url(url),
            title,
            author: None,
            subreddit: extract_subreddit_from_url(url).or_else(|| subreddit.map(str::to_owned)),
            url: url.to_owned(),
            permalink: extract_permalink_from_url(url),
            score: None,
            num_comments: None,
            created_utc,
            body,
            ..RawPost::default()
        });
    }
    Ok(posts)
}

pub(super) fn parse_html_site_search(html: &str, subreddit: Option<&str>) -> Vec<RawPost> {
    let Ok(dom) = parse_html5(html, &Html5Options::default()) else {
        return Vec::new();
    };
    let Some(root) = dom.document_element() else {
        return Vec::new();
    };
    let mut posts = Vec::new();

    for res_node in select_elements(&dom, root, ".result, .results_links") {
        let Some(link_node) = select_elements(&dom, res_node, "a.result__a, h2 a, a[href]")
            .into_iter()
            .next()
        else {
            continue;
        };
        let Some(raw_href) = node_attr(&dom, link_node, "href") else {
            continue;
        };
        let url = unwrap_search_redirect_url(&raw_href);
        if !url_matches_reddit(&url, subreddit) {
            continue;
        }
        let title = node_text(&dom, link_node);
        let body = select_elements(&dom, res_node, ".result__snippet, p")
            .into_iter()
            .next()
            .map(|id| node_text(&dom, id))
            .unwrap_or_default();

        posts.push(RawPost {
            id: extract_post_id_from_url(&url),
            title,
            author: None,
            subreddit: extract_subreddit_from_url(&url).or_else(|| subreddit.map(str::to_owned)),
            url: url.clone(),
            permalink: extract_permalink_from_url(&url),
            score: None,
            num_comments: None,
            created_utc: None,
            body,
            ..RawPost::default()
        });
    }

    posts
}

pub(super) fn unwrap_search_redirect_url(href: &str) -> String {
    let candidate = if href.starts_with("//") {
        format!("https:{href}")
    } else if href.starts_with('/') {
        format!("https://duckduckgo.com{href}")
    } else {
        href.to_owned()
    };
    if let Ok(parsed) = Url::parse(&candidate) {
        for (k, v) in parsed.query_pairs() {
            if k == "uddg" && (v.starts_with("http://") || v.starts_with("https://")) {
                return v.into_owned();
            }
        }
    }
    candidate
}

pub(super) fn url_matches_reddit(url: &str, subreddit: Option<&str>) -> bool {
    let Ok(parsed) = Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host_l = host.to_ascii_lowercase();
    let is_reddit = host_l == "reddit.com" || host_l.ends_with(".reddit.com");
    if !is_reddit {
        return false;
    }
    if let Some(sub) = subreddit {
        let prefix = format!("/r/{}/", sub.to_ascii_lowercase());
        let exact = format!("/r/{}", sub.to_ascii_lowercase());
        let path_l = parsed.path().to_ascii_lowercase();
        return path_l.starts_with(&prefix) || path_l == exact;
    }
    true
}

// ---------------------------------------------------------------------------
// Reddit Official / old.reddit.com JSON Parser (Zero-DOM JsonScanner Fast Path)
// ---------------------------------------------------------------------------

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_reddit_media_url(data: &Value) -> Option<String> {
    data.pointer("/secure_media/reddit_video/fallback_url")
        .or_else(|| data.pointer("/media/reddit_video/fallback_url"))
        .or_else(|| data.pointer("/preview/images/0/source/url"))
        .and_then(Value::as_str)
        .map(|s| decode_xml_entities(s.trim()))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let post_hint = data.get("post_hint").and_then(Value::as_str);
            if matches!(post_hint, Some("image" | "hosted:video" | "rich:video")) {
                non_empty_str(
                    data.get("url_overridden_by_dest")
                        .or_else(|| data.get("url")),
                )
            } else {
                None
            }
        })
}

fn extract_crosspost_parent(data: &Value) -> Option<String> {
    data.pointer("/crosspost_parent_list/0/permalink")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| non_empty_str(data.get("crosspost_parent")))
}

#[inline]
fn trim_cow_non_empty(s: Cow<'_, str>) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == s.len() {
        Some(s.into_owned())
    } else {
        Some(trimmed.to_owned())
    }
}

fn scan_reddit_timestamp(sc: &mut JsonScanner<'_>) -> Result<Option<String>, &'static str> {
    match sc.peek() {
        Some(b'0'..=b'9' | b'-') => Ok(sc.next_opt_i64()?.map(unix_secs_to_iso_utc)),
        Some(b'"') => {
            let s = sc.next_string()?;
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else if let Ok(n) = trimmed.parse::<i64>() {
                Ok(Some(unix_secs_to_iso_utc(n)))
            } else {
                Ok(Some(normalize_timestamp_str(trimmed)))
            }
        }
        Some(_) => {
            sc.skip_value()?;
            Ok(None)
        }
        None => Err("unexpected EOF"),
    }
}

fn scan_media_video_fallback(sc: &mut JsonScanner<'_>) -> Result<Option<String>, &'static str> {
    if sc.peek() != Some(b'{') {
        sc.skip_value()?;
        return Ok(None);
    }
    let mut found: Option<String> = None;
    sc.read_object(|k, sc| {
        if k == "reddit_video" && sc.peek() == Some(b'{') {
            sc.read_object(|vk, sc| {
                if vk == "fallback_url" {
                    if let Some(s) = sc.next_opt_string()? {
                        let d = decode_xml_cow(s.trim());
                        if !d.is_empty() {
                            found = Some(d.into_owned());
                        }
                    }
                } else {
                    sc.skip_value()?;
                }
                Ok(())
            })
        } else {
            sc.skip_value()
        }
    })?;
    Ok(found)
}

fn scan_preview_source_url(sc: &mut JsonScanner<'_>) -> Result<Option<String>, &'static str> {
    if sc.peek() != Some(b'{') {
        sc.skip_value()?;
        return Ok(None);
    }
    let mut found: Option<String> = None;
    sc.read_object(|k, sc| {
        if k == "images" && sc.peek() == Some(b'[') {
            let mut first = true;
            sc.read_array(|sc| {
                if first && sc.peek() == Some(b'{') {
                    first = false;
                    sc.read_object(|ik, sc| {
                        if ik == "source" && sc.peek() == Some(b'{') {
                            sc.read_object(|sk, sc| {
                                if sk == "url" {
                                    if let Some(s) = sc.next_opt_string()? {
                                        let d = decode_xml_cow(s.trim());
                                        if !d.is_empty() {
                                            found = Some(d.into_owned());
                                        }
                                    }
                                } else {
                                    sc.skip_value()?;
                                }
                                Ok(())
                            })
                        } else {
                            sc.skip_value()
                        }
                    })
                } else {
                    first = false;
                    sc.skip_value()
                }
            })
        } else {
            sc.skip_value()
        }
    })?;
    Ok(found)
}

fn scan_crosspost_list_permalink(sc: &mut JsonScanner<'_>) -> Result<Option<String>, &'static str> {
    if sc.peek() != Some(b'[') {
        sc.skip_value()?;
        return Ok(None);
    }
    let mut found: Option<String> = None;
    let mut first = true;
    sc.read_array(|sc| {
        if first && sc.peek() == Some(b'{') {
            first = false;
            sc.read_object(|k, sc| {
                if k == "permalink" {
                    if let Some(s) = sc.next_opt_string()? {
                        found = trim_cow_non_empty(s);
                    }
                } else {
                    sc.skip_value()?;
                }
                Ok(())
            })
        } else {
            first = false;
            sc.skip_value()
        }
    })?;
    Ok(found)
}

fn scan_reddit_post_data(sc: &mut JsonScanner<'_>) -> Result<Option<RawPost>, &'static str> {
    if sc.peek() != Some(b'{') {
        sc.skip_value()?;
        return Ok(None);
    }
    let mut id: Option<String> = None;
    let mut title = String::new();
    let mut author: Option<String> = None;
    let mut subreddit: Option<String> = None;
    let mut subreddit_prefixed: Option<String> = None;
    let mut permalink: Option<String> = None;
    let mut url: Option<String> = None;
    let mut url_dest: Option<String> = None;
    let mut score: Option<i64> = None;
    let mut num_comments: Option<u64> = None;
    let mut created_utc: Option<String> = None;
    let mut body = String::new();
    let mut flair: Option<String> = None;
    let mut upvote_ratio: Option<f64> = None;
    let mut awards: Option<u64> = None;
    let mut is_nsfw: Option<bool> = None;
    let mut is_spoiler: Option<bool> = None;
    let mut is_stickied: Option<bool> = None;
    let mut domain: Option<String> = None;
    let mut post_hint: Option<String> = None;
    let mut secure_media_url: Option<String> = None;
    let mut media_video_url: Option<String> = None;
    let mut preview_url: Option<String> = None;
    let mut crosspost_list_perm: Option<String> = None;
    let mut crosspost_parent_id: Option<String> = None;

    sc.read_object(|k, sc| {
        match k {
            "id" => id = sc.next_opt_string()?.map(Cow::into_owned),
            "title" => {
                if let Some(s) = sc.next_opt_string()? {
                    title = s.into_owned();
                }
            }
            "author" => author = sc.next_opt_string()?.map(Cow::into_owned),
            "subreddit" => subreddit = sc.next_opt_string()?.map(Cow::into_owned),
            "subreddit_name_prefixed" => {
                subreddit_prefixed = sc
                    .next_opt_string()?
                    .map(|s| s.trim_start_matches("r/").to_owned());
            }
            "permalink" => permalink = sc.next_opt_string()?.map(Cow::into_owned),
            "url" => url = sc.next_opt_string()?.map(Cow::into_owned),
            "url_overridden_by_dest" => {
                url_dest = sc.next_opt_string()?.and_then(trim_cow_non_empty);
            }
            "score" => score = sc.next_opt_i64()?,
            "num_comments" => num_comments = sc.next_opt_u64()?,
            "created_utc" => created_utc = scan_reddit_timestamp(sc)?,
            "selftext" => {
                if let Some(s) = sc.next_opt_string()? {
                    body = s.into_owned();
                }
            }
            "link_flair_text" => flair = sc.next_opt_string()?.and_then(trim_cow_non_empty),
            "upvote_ratio" => upvote_ratio = sc.next_opt_f64()?,
            "total_awards_received" => awards = sc.next_opt_u64()?.filter(|&n| n > 0),
            "over_18" => is_nsfw = sc.next_opt_bool()?,
            "spoiler" => is_spoiler = sc.next_opt_bool()?,
            "stickied" => is_stickied = sc.next_opt_bool()?,
            "domain" => domain = sc.next_opt_string()?.and_then(trim_cow_non_empty),
            "post_hint" => post_hint = sc.next_opt_string()?.map(Cow::into_owned),
            "secure_media" => secure_media_url = scan_media_video_fallback(sc)?,
            "media" => media_video_url = scan_media_video_fallback(sc)?,
            "preview" => preview_url = scan_preview_source_url(sc)?,
            "crosspost_parent_list" => crosspost_list_perm = scan_crosspost_list_permalink(sc)?,
            "crosspost_parent" => {
                crosspost_parent_id = sc.next_opt_string()?.and_then(trim_cow_non_empty);
            }
            _ => sc.skip_value()?,
        }
        Ok(())
    })?;

    let subreddit = subreddit.or(subreddit_prefixed);
    let permalink = permalink.or_else(|| match (subreddit.as_deref(), id.as_deref()) {
        (Some(sub), Some(pid)) => Some(format!("/r/{sub}/comments/{pid}/")),
        _ => None,
    });
    let url_str = url
        .clone()
        .or_else(|| {
            permalink
                .as_ref()
                .map(|p| format!("https://www.reddit.com{p}"))
        })
        .unwrap_or_default();
    if title.is_empty() && url_str.is_empty() {
        return Ok(None);
    }

    let media_url = secure_media_url
        .or(media_video_url)
        .or(preview_url)
        .or_else(|| {
            if matches!(
                post_hint.as_deref(),
                Some("image" | "hosted:video" | "rich:video")
            ) {
                url_dest.or_else(|| {
                    url.and_then(|u| {
                        let t = u.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t.to_owned())
                        }
                    })
                })
            } else {
                None
            }
        });

    let crosspost_parent = crosspost_list_perm.or(crosspost_parent_id);

    Ok(Some(RawPost {
        id,
        title,
        author,
        subreddit,
        url: url_str,
        permalink,
        score,
        num_comments,
        created_utc,
        body,
        flair,
        upvote_ratio,
        awards,
        is_nsfw,
        is_spoiler,
        is_stickied,
        domain,
        media_url,
        crosspost_parent,
    }))
}

#[allow(dead_code)]
pub(super) fn parse_reddit_listing_json(raw: &str) -> Result<Vec<RawPost>, ChannelFailure> {
    parse_reddit_listing_json_limit(raw, usize::MAX)
}

pub(super) fn parse_reddit_listing_json_limit(
    raw: &str,
    limit: usize,
) -> Result<Vec<RawPost>, ChannelFailure> {
    let mut sc = JsonScanner::new(raw);
    let mut posts = Vec::with_capacity(limit.min(64));
    let mut saw_children = false;

    sc.read_object(|k, sc| {
        if k == "data" && sc.peek() == Some(b'{') {
            sc.read_object(|dk, sc| {
                if dk == "children" && sc.peek() == Some(b'[') {
                    saw_children = true;
                    sc.read_array(|sc| {
                        if posts.len() >= limit || sc.peek() != Some(b'{') {
                            return sc.skip_value();
                        }
                        let mut is_t3 = true;
                        let mut post_opt: Option<RawPost> = None;
                        sc.read_object(|ck, sc| {
                            match ck {
                                "kind" => {
                                    if let Some(kind) = sc.next_opt_string()? {
                                        if kind.as_ref() != "t3" {
                                            is_t3 = false;
                                        }
                                    }
                                }
                                "data" => {
                                    if is_t3 {
                                        post_opt = scan_reddit_post_data(sc)?;
                                    } else {
                                        sc.skip_value()?;
                                    }
                                }
                                _ => sc.skip_value()?,
                            }
                            Ok(())
                        })?;
                        if is_t3 {
                            if let Some(p) = post_opt {
                                posts.push(p);
                            }
                        }
                        Ok(())
                    })
                } else {
                    sc.skip_value()
                }
            })
        } else {
            sc.skip_value()
        }
    })
    .map_err(|e| {
        ChannelFailure::new(
            FailureKind::ParseError,
            None,
            format!("invalid Reddit listing JSON: {e}"),
        )
    })?;

    if !saw_children {
        return Err(ChannelFailure::new(
            FailureKind::ParseError,
            None,
            "Reddit listing JSON missing `/data/children` array",
        ));
    }

    Ok(posts)
}

fn scan_reddit_comment_listing(
    sc: &mut JsonScanner<'_>,
    depth: usize,
    limit: usize,
    out: &mut Vec<RawComment>,
) -> Result<(), &'static str> {
    if depth >= 32 || out.len() >= limit || sc.peek() != Some(b'{') {
        return sc.skip_value();
    }
    sc.read_object(|k, sc| {
        if k == "data" && sc.peek() == Some(b'{') {
            sc.read_object(|dk, sc| {
                if dk == "children" && sc.peek() == Some(b'[') {
                    sc.read_array(|sc| {
                        if out.len() >= limit || sc.peek() != Some(b'{') {
                            return sc.skip_value();
                        }
                        let mut is_t1 = false;
                        let mut saw_kind = false;
                        let start_len = out.len();
                        sc.read_object(|ck, sc| {
                            match ck {
                                "kind" => {
                                    saw_kind = true;
                                    if let Some(kind) = sc.next_opt_string()? {
                                        is_t1 = kind.as_ref() == "t1";
                                    }
                                }
                                "data" => {
                                    if (!saw_kind || is_t1) && sc.peek() == Some(b'{') {
                                        scan_reddit_comment_data(sc, depth, limit, out)?;
                                    } else {
                                        sc.skip_value()?;
                                    }
                                }
                                _ => sc.skip_value()?,
                            }
                            Ok(())
                        })?;
                        if !is_t1 {
                            out.truncate(start_len);
                        }
                        Ok(())
                    })
                } else {
                    sc.skip_value()
                }
            })
        } else {
            sc.skip_value()
        }
    })
}

fn scan_reddit_comment_data(
    sc: &mut JsonScanner<'_>,
    depth: usize,
    limit: usize,
    out: &mut Vec<RawComment>,
) -> Result<(), &'static str> {
    let mut id: Option<String> = None;
    let mut parent_id: Option<String> = None;
    let mut author: Option<String> = None;
    let mut score: Option<i64> = None;
    let mut created_utc: Option<String> = None;
    let mut body: Option<String> = None;
    let mut author_flair: Option<String> = None;
    let mut awards: Option<u64> = None;
    let mut is_submitter: Option<bool> = None;
    let mut distinguished: Option<String> = None;
    let mut stickied: Option<bool> = None;
    let mut controversiality: Option<u64> = None;
    let mut nested_replies: Vec<RawComment> = Vec::new();

    sc.read_object(|k, sc| {
        match k {
            "id" => id = sc.next_opt_string()?.map(Cow::into_owned),
            "parent_id" => parent_id = sc.next_opt_string()?.map(Cow::into_owned),
            "author" => author = sc.next_opt_string()?.map(Cow::into_owned),
            "score" => score = sc.next_opt_i64()?,
            "created_utc" => created_utc = scan_reddit_timestamp(sc)?,
            "body" => body = sc.next_opt_string()?.and_then(trim_cow_non_empty),
            "author_flair_text" => {
                author_flair = sc.next_opt_string()?.and_then(trim_cow_non_empty);
            }
            "total_awards_received" => awards = sc.next_opt_u64()?.filter(|&n| n > 0),
            "is_submitter" => is_submitter = sc.next_opt_bool()?,
            "distinguished" => distinguished = sc.next_opt_string()?.and_then(trim_cow_non_empty),
            "stickied" => stickied = sc.next_opt_bool()?,
            "controversiality" => controversiality = sc.next_opt_u64()?.filter(|&n| n > 0),
            "replies" => {
                if sc.peek() == Some(b'{') && out.len() + 1 < limit {
                    let rem = limit.saturating_sub(out.len() + 1);
                    scan_reddit_comment_listing(sc, depth + 1, rem, &mut nested_replies)?;
                } else {
                    sc.skip_value()?;
                }
            }
            _ => sc.skip_value()?,
        }
        Ok(())
    })?;

    if let Some(body_text) = body {
        if out.len() < limit {
            out.push(RawComment {
                id,
                parent_id,
                author,
                score,
                created_utc,
                depth,
                body: body_text,
                author_flair,
                awards,
                is_submitter,
                distinguished,
                stickied,
                controversiality,
            });
            for r in nested_replies {
                if out.len() >= limit {
                    break;
                }
                out.push(r);
            }
        }
    }
    Ok(())
}

pub(super) fn parse_reddit_post_json(
    raw: &str,
    target: &PostTarget,
    limit: usize,
) -> Result<(Option<RawPost>, Vec<RawComment>), ChannelFailure> {
    let mut sc = JsonScanner::new(raw);
    if sc.peek() != Some(b'[') {
        return Err(ChannelFailure::new(
            FailureKind::ParseError,
            None,
            "Reddit post JSON expected top-level 2-element array",
        ));
    }

    let mut post: Option<RawPost> = None;
    let mut comments = Vec::with_capacity(limit.min(64));
    let mut elem_idx = 0usize;

    sc.read_array(|sc| {
        if elem_idx == 0 {
            if sc.peek() == Some(b'{') {
                sc.read_object(|k, sc| {
                    if k == "data" && sc.peek() == Some(b'{') {
                        sc.read_object(|dk, sc| {
                            if dk == "children" && sc.peek() == Some(b'[') {
                                let mut first = true;
                                sc.read_array(|sc| {
                                    if first && sc.peek() == Some(b'{') {
                                        first = false;
                                        sc.read_object(|ck, sc| {
                                            if ck == "data" {
                                                post = scan_reddit_post_data(sc)?;
                                            } else {
                                                sc.skip_value()?;
                                            }
                                            Ok(())
                                        })
                                    } else {
                                        first = false;
                                        sc.skip_value()
                                    }
                                })
                            } else {
                                sc.skip_value()
                            }
                        })
                    } else {
                        sc.skip_value()
                    }
                })?;
            } else {
                sc.skip_value()?;
            }
        } else if elem_idx == 1 {
            scan_reddit_comment_listing(sc, 0, limit, &mut comments)?;
        } else {
            sc.skip_value()?;
        }
        elem_idx += 1;
        Ok(())
    })
    .map_err(|e| {
        ChannelFailure::new(
            FailureKind::ParseError,
            None,
            format!("invalid Reddit post JSON: {e}"),
        )
    })?;

    if let Some(p) = post.as_mut() {
        if p.id.is_none() {
            p.id = Some(target.post_id.clone());
        }
        if p.subreddit.is_none() {
            p.subreddit = target.subreddit.clone();
        }
    }

    Ok((post, comments))
}
