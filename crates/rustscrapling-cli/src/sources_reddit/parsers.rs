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
};

// ---------------------------------------------------------------------------
// XML (Atom / RSS 2.0) Parser
// ---------------------------------------------------------------------------

pub(super) fn parse_reddit_feed_posts(xml: &str) -> Result<Vec<RawPost>, ChannelFailure> {
    if !contains_ascii_ci(xml, "<feed") && !contains_ascii_ci(xml, "<rss") {
        return Err(ChannelFailure::new(
            FailureKind::ParseError,
            None,
            "response is neither Atom (<feed>) nor RSS (<rss>)",
        ));
    }

    let mut posts = Vec::new();
    if contains_ascii_ci(xml, "<entry") {
        for block in extract_xml_blocks(xml, "entry") {
            if let Some(post) = parse_atom_entry(block) {
                posts.push(post);
            }
        }
    } else if contains_ascii_ci(xml, "<item") {
        for block in extract_xml_blocks(xml, "item") {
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
    let title = extract_xml_text(block, "title")
        .map(|s| decode_xml_entities(&s))
        .unwrap_or_default();
    let link = extract_xml_attr(block, "link", "href")
        .or_else(|| extract_xml_text(block, "link"))
        .map(|s| decode_xml_entities(&s))
        .unwrap_or_default();
    if title.is_empty() && link.is_empty() {
        return None;
    }

    let raw_id = extract_xml_text(block, "id").map(|s| decode_xml_entities(&s));
    let id = extract_post_id_from_url(&link).or_else(|| {
        raw_id
            .as_deref()
            .and_then(|s| s.strip_prefix("t3_").or_else(|| s.strip_prefix("t1_")))
            .map(str::to_owned)
            .or(raw_id)
    });

    let author = extract_xml_blocks(block, "author")
        .into_iter()
        .next()
        .and_then(|a| extract_xml_text(a, "name"))
        .map(|s| decode_xml_entities(&s).trim_start_matches("/u/").to_owned());

    let subreddit = extract_xml_attr(block, "category", "term")
        .map(|s| decode_xml_entities(&s))
        .or_else(|| extract_subreddit_from_url(&link));

    let created_utc = extract_xml_text(block, "updated")
        .or_else(|| extract_xml_text(block, "published"))
        .map(|s| normalize_timestamp_str(&decode_xml_entities(&s)));

    let content_raw = extract_xml_text(block, "content")
        .or_else(|| extract_xml_text(block, "summary"))
        .unwrap_or_default();
    let body = html_to_plain_text(&decode_xml_entities(&content_raw));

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
    let title = extract_xml_text(block, "title")
        .map(|s| decode_xml_entities(&s))
        .unwrap_or_default();
    let link = extract_xml_text(block, "link")
        .map(|s| decode_xml_entities(&s))
        .unwrap_or_default();
    if title.is_empty() && link.is_empty() {
        return None;
    }

    let id = extract_post_id_from_url(&link)
        .or_else(|| extract_xml_text(block, "guid").map(|s| decode_xml_entities(&s)));
    let author = extract_xml_text(block, "author")
        .or_else(|| extract_xml_text(block, "dc:creator"))
        .map(|s| decode_xml_entities(&s).trim_start_matches("/u/").to_owned());
    let subreddit = extract_xml_text(block, "category")
        .map(|s| decode_xml_entities(&s))
        .or_else(|| extract_subreddit_from_url(&link));
    let created_utc = extract_xml_text(block, "pubDate")
        .map(|s| normalize_timestamp_str(&decode_xml_entities(&s)));
    let desc = extract_xml_text(block, "description").unwrap_or_default();
    let body = html_to_plain_text(&decode_xml_entities(&desc));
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

pub(super) fn extract_xml_text(xml: &str, tag: &str) -> Option<String> {
    let raw = extract_xml_blocks(xml, tag).into_iter().next()?;
    Some(strip_cdata(raw).trim().to_owned())
}

pub(super) fn html_to_plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => {
                in_tag = true;
                if !out.ends_with([' ', '\n']) && !out.is_empty() {
                    out.push(' ');
                }
            }
            '>' => {
                in_tag = false;
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    collapse_whitespace(&decode_xml_entities(&out))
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
// Reddit Official / old.reddit.com JSON Parser (Listing + Post/Comment Tree)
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

fn parse_reddit_json_post_data(data: &Value) -> Option<RawPost> {
    let title = data
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let id = data.get("id").and_then(Value::as_str).map(str::to_owned);
    let subreddit = data
        .get("subreddit")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            data.get("subreddit_name_prefixed")
                .and_then(Value::as_str)
                .map(|s| s.trim_start_matches("r/").to_owned())
        });
    let permalink = data
        .get("permalink")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| match (subreddit.as_deref(), id.as_deref()) {
            (Some(sub), Some(pid)) => Some(format!("/r/{sub}/comments/{pid}/")),
            _ => None,
        });
    let url = data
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
        return None;
    }
    let author = data
        .get("author")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let score = data.get("score").and_then(Value::as_i64);
    let num_comments = data.get("num_comments").and_then(Value::as_u64);
    let created_utc = data.get("created_utc").and_then(value_to_iso_utc);
    let body = data
        .get("selftext")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    Some(RawPost {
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
        flair: non_empty_str(data.get("link_flair_text")),
        upvote_ratio: data.get("upvote_ratio").and_then(Value::as_f64),
        awards: data
            .get("total_awards_received")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0),
        is_nsfw: data.get("over_18").and_then(Value::as_bool),
        is_spoiler: data.get("spoiler").and_then(Value::as_bool),
        is_stickied: data.get("stickied").and_then(Value::as_bool),
        domain: non_empty_str(data.get("domain")),
        media_url: extract_reddit_media_url(data),
        crosspost_parent: extract_crosspost_parent(data),
    })
}

pub(super) fn parse_reddit_listing_json(raw: &str) -> Result<Vec<RawPost>, ChannelFailure> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| {
        ChannelFailure::new(
            FailureKind::ParseError,
            None,
            format!("invalid Reddit listing JSON: {e}"),
        )
    })?;

    let children = parsed
        .pointer("/data/children")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ChannelFailure::new(
                FailureKind::ParseError,
                None,
                "Reddit listing JSON missing `/data/children` array",
            )
        })?;

    let mut posts = Vec::with_capacity(children.len());
    for child in children {
        if let Some(kind) = child.get("kind").and_then(Value::as_str) {
            if kind != "t3" {
                continue;
            }
        }
        let Some(data) = child.get("data") else {
            continue;
        };
        if let Some(post) = parse_reddit_json_post_data(data) {
            posts.push(post);
        }
    }
    Ok(posts)
}

fn collect_reddit_json_comments(
    children: &[Value],
    depth: usize,
    limit: usize,
    out: &mut Vec<RawComment>,
) {
    if depth >= 32 || out.len() >= limit {
        return;
    }
    for child in children {
        if out.len() >= limit {
            break;
        }
        if child.get("kind").and_then(Value::as_str) != Some("t1") {
            continue;
        }
        let Some(data) = child.get("data") else {
            continue;
        };
        let body = data
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if body.is_empty() {
            continue;
        }
        out.push(RawComment {
            id: data.get("id").and_then(Value::as_str).map(str::to_owned),
            parent_id: data
                .get("parent_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            author: data
                .get("author")
                .and_then(Value::as_str)
                .map(str::to_owned),
            score: data.get("score").and_then(Value::as_i64),
            created_utc: data.get("created_utc").and_then(value_to_iso_utc),
            depth,
            body,
            author_flair: non_empty_str(data.get("author_flair_text")),
            awards: data
                .get("total_awards_received")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0),
            is_submitter: data.get("is_submitter").and_then(Value::as_bool),
            distinguished: non_empty_str(data.get("distinguished")),
            stickied: data.get("stickied").and_then(Value::as_bool),
            controversiality: data
                .get("controversiality")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0),
        });
        if let Some(replies) = data
            .pointer("/replies/data/children")
            .and_then(Value::as_array)
        {
            collect_reddit_json_comments(replies, depth + 1, limit, out);
        }
    }
}

pub(super) fn parse_reddit_post_json(
    raw: &str,
    target: &PostTarget,
    limit: usize,
) -> Result<(Option<RawPost>, Vec<RawComment>), ChannelFailure> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| {
        ChannelFailure::new(
            FailureKind::ParseError,
            None,
            format!("invalid Reddit post JSON: {e}"),
        )
    })?;

    let arr = parsed.as_array().ok_or_else(|| {
        ChannelFailure::new(
            FailureKind::ParseError,
            None,
            "Reddit post JSON expected top-level 2-element array",
        )
    })?;

    let mut post = arr
        .first()
        .and_then(|v| v.pointer("/data/children/0/data"))
        .and_then(parse_reddit_json_post_data);

    if let Some(p) = post.as_mut() {
        if p.id.is_none() {
            p.id = Some(target.post_id.clone());
        }
        if p.subreddit.is_none() {
            p.subreddit = target.subreddit.clone();
        }
    }

    let mut comments = Vec::new();
    if let Some(children) = arr
        .get(1)
        .and_then(|v| v.pointer("/data/children"))
        .and_then(Value::as_array)
    {
        collect_reddit_json_comments(children, 0, limit, &mut comments);
    }

    Ok((post, comments))
}
