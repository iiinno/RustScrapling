//! URL canonicalization, deduplication, host-diverse selection, and primary-hop selection.

use std::collections::{HashMap, HashSet};

use url::Url;

use super::fetch::Fetched;

#[inline]
pub(crate) fn is_tracking_param(key: &str) -> bool {
    let b = key.as_bytes();
    (b.len() >= 4 && b[..4].eq_ignore_ascii_case(b"utm_"))
        || key.eq_ignore_ascii_case("fbclid")
        || key.eq_ignore_ascii_case("gclid")
}

/// Fast zero-allocation host extractor for clean ASCII HTTP(S) URLs.
/// Returns `None` for non-HTTP(S), IPv6, userinfo (`@`), percent-encoded, or non-ASCII
/// authorities so callers can fall back to `url::Url::parse`.
#[inline]
pub(crate) fn extract_host_slice_fast(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    let after_scheme = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &trimmed[8..]
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &trimmed[7..]
    } else {
        return None;
    };

    let auth_end = after_scheme
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    if authority.is_empty() {
        return None;
    }

    let mut colon_pos = None;
    for (i, &b) in authority.as_bytes().iter().enumerate() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' => {}
            b':' if colon_pos.is_none() => colon_pos = Some(i),
            _ => return None,
        }
    }

    let host = match colon_pos {
        Some(pos) => {
            let port_str = &authority[pos + 1..];
            if port_str.is_empty() || port_str.parse::<u16>().is_err() {
                return None;
            }
            &authority[..pos]
        }
        None => authority,
    };

    if host.is_empty() {
        return None;
    }
    Some(host)
}

/// Extract lowercase host slice directly from an already-canonicalized URL.
#[inline]
pub(crate) fn host_from_canonical(canon: &str) -> Option<&str> {
    let rest = canon
        .strip_prefix("https://")
        .or_else(|| canon.strip_prefix("http://"))?;
    let auth_end = rest
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty()
        || authority
            .as_bytes()
            .iter()
            .any(|&b| b == b'@' || b == b'[' || b == b']')
    {
        return None;
    }
    let host = match authority.as_bytes().iter().position(|&b| b == b':') {
        Some(pos) => &authority[..pos],
        None => authority,
    };
    (!host.is_empty()).then_some(host)
}

#[inline]
fn is_safe_fast_path(path: &str) -> bool {
    let b = path.as_bytes();
    for i in 0..b.len() {
        let c = b[i];
        if c <= 0x20
            || c >= 0x7f
            || matches!(
                c,
                b'\\' | b'"' | b'<' | b'>' | b'`' | b'{' | b'}' | b'^' | b'?' | b'#'
            )
        {
            return false;
        }
        // Reject dot-segments (`/./`, `/../`, trailing `/.`, `/..`) to let `Url::parse` resolve them.
        if c == b'.' && i > 0 && b[i - 1] == b'/' {
            let next = b.get(i + 1).copied();
            if matches!(next, None | Some(b'/')) {
                return false;
            }
            if next == Some(b'.') && matches!(b.get(i + 2).copied(), None | Some(b'/')) {
                return false;
            }
        }
    }
    true
}

#[inline]
fn is_safe_fast_query_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'*')
}

/// Fast zero-`Url::parse` canonicalizer for clean ASCII HTTP(S) URLs.
/// Matches `Url::parse` + fragment strip + tracking param strip + trailing slash strip 100%.
fn canonicalize_url_fast(trimmed: &str) -> Option<String> {
    let bytes = trimmed.as_bytes();
    let (scheme, after_scheme, default_port): (&str, &str, u16) =
        if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
            ("https://", &trimmed[8..], 443)
        } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
            ("http://", &trimmed[7..], 80)
        } else {
            return None;
        };

    let auth_end = after_scheme
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    if authority.is_empty() {
        return None;
    }

    let mut colon_pos = None;
    let mut host_has_upper = false;
    for (i, &b) in authority.as_bytes().iter().enumerate() {
        match b {
            b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' => {}
            b'A'..=b'Z' => host_has_upper = true,
            b':' if colon_pos.is_none() => colon_pos = Some(i),
            _ => return None,
        }
    }

    let (host, keep_port): (&str, Option<&str>) = match colon_pos {
        Some(pos) => {
            let h = &authority[..pos];
            let port_str = &authority[pos + 1..];
            if h.is_empty() || port_str.is_empty() {
                return None;
            }
            let port_num: u16 = port_str.parse().ok()?;
            // Reject leading zeros like `:00443` so Url::parse canonicalizes them.
            if port_str.len() > 1 && port_str.starts_with('0') {
                return None;
            }
            let keep = if port_num == default_port {
                None
            } else {
                Some(port_str)
            };
            (h, keep)
        }
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }

    // Strip `#fragment`.
    let rest = &after_scheme[auth_end..];
    let no_frag = match rest.as_bytes().iter().position(|&b| b == b'#') {
        Some(pos) => &rest[..pos],
        None => rest,
    };

    let (path, query_opt) = match no_frag.as_bytes().iter().position(|&b| b == b'?') {
        Some(pos) => (&no_frag[..pos], Some(&no_frag[pos + 1..])),
        None => (no_frag, None),
    };

    if !is_safe_fast_path(path) {
        return None;
    }

    let Some(query) = query_opt else {
        let trimmed_path = path.trim_end_matches('/');
        let mut out = String::with_capacity(
            scheme.len() + host.len() + keep_port.map_or(0, |p| 1 + p.len()) + trimmed_path.len(),
        );
        out.push_str(scheme);
        if host_has_upper {
            for b in host.bytes() {
                out.push(b.to_ascii_lowercase() as char);
            }
        } else {
            out.push_str(host);
        }
        if let Some(p) = keep_port {
            out.push(':');
            out.push_str(p);
        }
        out.push_str(trimmed_path);
        return Some(out);
    };

    // Validate query for fast-path: every `&`-separated non-empty segment must contain `=`
    // and only unreserved form-urlencoded bytes so `query_pairs` + `append_pair` is an identity
    // on kept segments.
    let mut kept_any = false;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let eq = pair.as_bytes().iter().position(|&b| b == b'=')?;
        let k = &pair[..eq];
        let v = &pair[eq + 1..];
        if !k.bytes().all(is_safe_fast_query_byte) || !v.bytes().all(is_safe_fast_query_byte) {
            return None;
        }
        if !is_tracking_param(k) {
            kept_any = true;
        }
    }

    let mut out = String::with_capacity(trimmed.len() + 1);
    out.push_str(scheme);
    if host_has_upper {
        for b in host.bytes() {
            out.push(b.to_ascii_lowercase() as char);
        }
    } else {
        out.push_str(host);
    }
    if let Some(p) = keep_port {
        out.push(':');
        out.push_str(p);
    }

    if !kept_any {
        out.push_str(path.trim_end_matches('/'));
        return Some(out);
    }

    if path.is_empty() {
        out.push('/');
    } else {
        out.push_str(path);
    }
    out.push('?');
    let mut first = true;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let eq = pair.as_bytes().iter().position(|&b| b == b'=').unwrap();
        let k = &pair[..eq];
        if is_tracking_param(k) {
            continue;
        }
        if !first {
            out.push('&');
        }
        first = false;
        out.push_str(pair);
    }
    while out.ends_with('/') {
        out.pop();
    }
    Some(out)
}

/// Canonicalize URL by removing fragments, common tracking params (`utm_*`, `fbclid`, `gclid`),
/// and trailing slashes for accurate deduplication.
pub fn canonicalize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(fast) = canonicalize_url_fast(trimmed) {
        return fast;
    }
    let Ok(mut parsed) = Url::parse(trimmed) else {
        return trimmed.trim_end_matches('/').to_string();
    };
    parsed.set_fragment(None);
    if parsed.query().is_some() {
        let kept: Vec<(String, String)> = parsed
            .query_pairs()
            .filter(|(k, _)| {
                // `ref` is not stripped: on sites such as GitHub it selects
                // different content (`?ref=<branch>`).
                !is_tracking_param(k)
            })
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if kept.is_empty() {
            parsed.set_query(None);
        } else {
            let mut ser = parsed.query_pairs_mut();
            ser.clear();
            for (k, v) in kept {
                ser.append_pair(&k, &v);
            }
        }
    }
    let mut s: String = parsed.into();
    while s.ends_with('/') {
        s.pop();
    }
    s
}

pub fn deduplicate_urls(urls: impl IntoIterator<Item = String>, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let iter = urls.into_iter();
    let cap = iter.size_hint().0.min(limit);
    let mut seen = HashSet::with_capacity(cap);
    let mut out = Vec::with_capacity(cap);
    for u in iter {
        let trimmed = u.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonicalize_url(trimmed);
        if seen.insert(key) {
            if trimmed.len() == u.len() {
                out.push(u);
            } else {
                out.push(trimmed.to_string());
            }
            if out.len() >= limit {
                break;
            }
        }
    }
    out
}

/// Deduplicate URLs while preferring domain diversity (at most `max_per_host`
/// URLs per host in the primary pass, backfilling from overflow if fewer than
/// `limit` unique URLs were selected).
pub fn select_diverse_urls(
    urls: impl IntoIterator<Item = String>,
    limit: usize,
    max_per_host: usize,
) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let iter = urls.into_iter();
    let hint = iter.size_hint().0;
    let mut seen = HashSet::with_capacity(hint.min(limit.saturating_mul(4)).max(16));
    let mut host_counts = HashMap::<String, usize>::with_capacity(limit.clamp(16, 256));
    let mut primary = Vec::with_capacity(limit.min(hint.max(16)));
    let mut overflow = Vec::new();
    for u in iter {
        let trimmed = u.trim();
        if trimmed.is_empty() {
            continue;
        }
        let key = canonicalize_url(trimmed);
        if seen.contains(&key) {
            continue;
        }
        let host_slice = host_from_canonical(&key);
        let owned_host;
        let host_ref: &str = match host_slice {
            Some(h) => h,
            None => {
                owned_host = host_of_url(trimmed);
                &owned_host
            }
        };
        let count_ok = if max_per_host == 0 {
            true
        } else if let Some(c) = host_counts.get_mut(host_ref) {
            if *c < max_per_host {
                *c += 1;
                true
            } else {
                false
            }
        } else {
            host_counts.insert(host_ref.to_owned(), 1);
            true
        };
        seen.insert(key);
        if count_ok {
            if trimmed.len() == u.len() {
                primary.push(u);
            } else {
                primary.push(trimmed.to_string());
            }
            if primary.len() >= limit {
                return primary;
            }
        } else if overflow.len() < limit.saturating_sub(primary.len()) {
            if trimmed.len() == u.len() {
                overflow.push(u);
            } else {
                overflow.push(trimmed.to_string());
            }
        }
    }
    let needed = limit.saturating_sub(primary.len());
    primary.extend(overflow.into_iter().take(needed));
    primary
}

/// A 1-hop primary source candidate selected for follow-up fetching.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrimaryHopTarget {
    pub(super) url: String,
    pub(super) cited_by: String,
    pub(super) score: u32,
}

pub(crate) fn host_of_url(raw: &str) -> String {
    if let Some(h) = extract_host_slice_fast(raw) {
        return h.to_ascii_lowercase();
    }
    Url::parse(raw.trim())
        .ok()
        .and_then(|p| p.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default()
}

/// Select up to `remaining_budget` 1-hop primary source targets from fetched secondary
/// articles while strictly respecting deduplication (`fetched_url_set`) and `max_per_host`.
pub(super) fn select_primary_hop_urls(
    fetched: &[Fetched],
    fetched_url_set: &HashSet<String>,
    host_counts: &HashMap<String, usize>,
    remaining_budget: usize,
    max_per_host: usize,
) -> Vec<PrimaryHopTarget> {
    if remaining_budget == 0 {
        return Vec::new();
    }
    let total_cands: usize = fetched
        .iter()
        .filter(|item| !item.signal.tier.is_primary_like())
        .map(|item| item.primary_links.len())
        .sum();
    if total_cands == 0 {
        return Vec::new();
    }

    // Sort lightweight index tuples without cloning any URLs until selected.
    let mut ranked: Vec<(u32, usize, usize, usize)> = Vec::with_capacity(total_cands);
    for (f_idx, item) in fetched.iter().enumerate() {
        if item.signal.tier.is_primary_like() {
            continue;
        }
        for (c_idx, cand) in item.primary_links.iter().enumerate() {
            ranked.push((cand.score, item.order, f_idx, c_idx));
        }
    }
    ranked.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.3.cmp(&b.3))
    });

    let mut local_seen: HashSet<String> =
        HashSet::with_capacity(remaining_budget.saturating_mul(2));
    let mut local_counts: HashMap<String, usize> = HashMap::with_capacity(remaining_budget);
    let mut selected = Vec::with_capacity(remaining_budget);
    for (score, _, f_idx, c_idx) in ranked {
        if selected.len() >= remaining_budget {
            break;
        }
        let item = &fetched[f_idx];
        let cand = &item.primary_links[c_idx];
        let canon = canonicalize_url(&cand.url);
        if fetched_url_set.contains(&canon) || !local_seen.insert(canon) {
            continue;
        }
        let host_slice = extract_host_slice_fast(&cand.url);
        let owned_host;
        let host_ref: &str = match host_slice {
            Some(h) if !h.bytes().any(|b| b.is_ascii_uppercase()) => h,
            Some(h) => {
                owned_host = h.to_ascii_lowercase();
                &owned_host
            }
            None => {
                owned_host = host_of_url(&cand.url);
                &owned_host
            }
        };
        let existing_count = host_counts.get(host_ref).copied().unwrap_or(0);
        let added_count = local_counts.get(host_ref).copied().unwrap_or(0);
        if max_per_host > 0 && existing_count + added_count >= max_per_host {
            continue;
        }
        if let Some(c) = local_counts.get_mut(host_ref) {
            *c += 1;
        } else {
            local_counts.insert(host_ref.to_owned(), 1);
        }
        selected.push(PrimaryHopTarget {
            url: cand.url.clone(),
            cited_by: item.doc.source_url.clone(),
            score,
        });
    }
    selected
}
