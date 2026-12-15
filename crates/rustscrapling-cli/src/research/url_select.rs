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
        || key.eq_ignore_ascii_case("gbraid")
        || key.eq_ignore_ascii_case("wbraid")
        || key.eq_ignore_ascii_case("msclkid")
        || key.eq_ignore_ascii_case("mc_cid")
        || key.eq_ignore_ascii_case("mc_eid")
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
#[allow(dead_code)]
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

// ---------------------------------------------------------------------------
// Primary-Source Authority & `grove-insight` Diversity Ranking (L4-09)
// ---------------------------------------------------------------------------

use rustscrapling_extract::{classify_primary_source_tier, classify_url_tier, PrimarySourceTier};

/// Input candidate for Primary-Source Authority & `grove-insight` diversity ranking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorityUrlInput {
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub original_rank: usize,
}

/// Configuration for [`select_authority_diverse_urls`].
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AuthorityRankConfig {
    pub limit: usize,
    pub max_per_host: usize,
    /// Progressive score penalty per already-selected URL from the same host.
    pub host_repeat_penalty: f64,
    /// Bonus for introducing an under-represented primary tier (`Academic`, `OfficialDocs`, `CodeRepo`).
    pub tier_diversity_bonus: f64,
    /// Penalize SEO listicles, content farms, and cross-domain title/slug clones.
    pub enable_seo_penalty: bool,
}

impl Default for AuthorityRankConfig {
    fn default() -> Self {
        Self {
            limit: 8,
            max_per_host: 2,
            host_repeat_penalty: 14.0,
            tier_diversity_bonus: 10.0,
            enable_seo_penalty: true,
        }
    }
}

/// Selected URL with computed authority score, tier, and diagnostic signals.
#[derive(Debug, Clone, PartialEq)]
pub struct RankedUrlSelection {
    pub url: String,
    pub canonical_url: String,
    pub host: String,
    pub tier: PrimarySourceTier,
    pub score: f64,
    pub signals: Vec<&'static str>,
}

#[inline]
fn host_matches_any(bare: &str, domains: &[&str]) -> bool {
    domains.iter().any(|&d| {
        bare == d
            || (bare.len() > d.len()
                && bare.ends_with(d)
                && bare.as_bytes()[bare.len() - d.len() - 1] == b'.')
    })
}

pub(crate) fn is_seo_farm_host(bare: &str) -> bool {
    const FARMS: &[&str] = &[
        "pinterest.com",
        "quora.com",
        "w3schools.com",
        "geeksforgeeks.org",
        "javatpoint.com",
        "tutorialspoint.com",
        "scribd.com",
        "coursehero.com",
        "chegg.com",
        "slideshare.net",
        "brainly.com",
        "studocu.com",
        "bairesdev.com",
        "simplilearn.com",
        "upgrad.com",
    ];
    host_matches_any(bare, FARMS)
}

/// Returns `true` for low-signal scraper mirrors, Q&A clones, and thin syndication
/// aggregators that duplicate canonical primary sources.
pub(crate) fn is_mirror_or_aggregator_host(bare: &str) -> bool {
    const MIRRORS: &[&str] = &[
        // Academic & repository scraper mirrors
        "arxiv-vanity.com",
        "ar5iv.labs.arxiv.org",
        "alphaxiv.org",
        "gitmemory.com",
        "githubmemory.com",
        "awesomeopensource.com",
        "libhunt.com",
        "openbase.com",
        // Q&A / documentation scraper clones
        "stackoom.com",
        "code-examples.net",
        "codenong.com",
        "programmerall.com",
        "programmersought.com",
        "developpaper.com",
        "copyprogramming.com",
        "itranslater.com",
        "fixexception.com",
        "titanwolf.org",
        "w3cub.com",
        "docs4dev.com",
        // Thin bookmark/news aggregators & proxy mirrors
        "b.hatena.ne.jp",
        "news.google.com",
        "flipboard.com",
        "smartnews.com",
        "msn.com",
        "cdn.ampproject.org",
        "translate.goog",
        "webcache.googleusercontent.com",
    ];
    host_matches_any(bare, MIRRORS)
}

/// Additional authority bonus for canonical primary-source domains (academic
/// publishers/preprint archives, official documentation/specs, and code repos).
pub(crate) fn canonical_authority_boost(bare: &str) -> (f64, Option<&'static str>) {
    const CANONICAL_ACADEMIC: &[&str] = &[
        "arxiv.org",
        "doi.org",
        "dx.doi.org",
        "openreview.net",
        "aclanthology.org",
        "pubmed.ncbi.nlm.nih.gov",
        "europepmc.org",
        "dl.acm.org",
        "ieeexplore.ieee.org",
        "nature.com",
        "science.org",
        "semanticscholar.org",
        "openalex.org",
    ];
    const CANONICAL_DOCS: &[&str] = &[
        "datatracker.ietf.org",
        "rfc-editor.org",
        "w3.org",
        "docs.rs",
        "doc.rust-lang.org",
        "doc.rust-jp.rs",
        "developer.mozilla.org",
        "learn.microsoft.com",
        "man7.org",
        "kernel.org",
        "docs.python.org",
        "go.dev",
        "pkg.go.dev",
        "tokio.rs",
        "react.dev",
        "nextjs.org",
        "nuxt.com",
        "kubernetes.io",
    ];
    const CANONICAL_REPOS: &[&str] = &[
        "github.com",
        "gitlab.com",
        "codeberg.org",
        "git.kernel.org",
        "crates.io",
    ];

    if is_mirror_or_aggregator_host(bare) {
        return (0.0, None);
    }
    if host_matches_any(bare, CANONICAL_ACADEMIC) {
        return (10.0, Some("canonical_academic"));
    }
    if bare.starts_with("docs.")
        || bare.starts_with("doc.")
        || host_matches_any(bare, CANONICAL_DOCS)
    {
        return (8.0, Some("canonical_docs"));
    }
    if host_matches_any(bare, CANONICAL_REPOS) {
        return (6.0, Some("canonical_repo"));
    }
    (0.0, None)
}

/// Extract a canonical work identity (`arxiv:<id>`, `rfc:<num>`, `doi:<id>`) from
/// a URL so mirrors and format variants (e.g., `arxiv.org/abs/2401.12345v2`,
/// `arxiv.org/pdf/2401.12345.pdf`, `ar5iv.labs.arxiv.org/html/2401.12345`,
/// `arxiv-vanity.com/papers/2401.12345`) collapse to the highest-authority canonical URL.
pub(crate) fn extract_canonical_work_key(url: &str, bare_host: &str) -> Option<String> {
    let without_query = url.split(['?', '#']).next().unwrap_or(url);
    let after_scheme = without_query
        .strip_prefix("https://")
        .or_else(|| without_query.strip_prefix("http://"))
        .unwrap_or(without_query);
    let path_start = after_scheme.find('/')?;
    let path = &after_scheme[path_start..];

    // 1. arXiv canonical ID (e.g. 2401.12345) across arxiv.org and mirrors
    let is_arxiv_like = bare_host == "arxiv.org"
        || bare_host.ends_with(".arxiv.org")
        || bare_host == "arxiv-vanity.com"
        || bare_host == "alphaxiv.org"
        || bare_host == "huggingface.co";
    if is_arxiv_like {
        for seg in path.split('/').filter(|s| !s.is_empty()) {
            let cleaned = seg
                .strip_suffix(".pdf")
                .or_else(|| seg.strip_suffix(".html"))
                .unwrap_or(seg);
            // Strip optional version suffix `v<digits>`
            let base = match cleaned.rfind('v') {
                Some(idx)
                    if idx >= 9
                        && cleaned[idx + 1..].bytes().all(|b| b.is_ascii_digit())
                        && !cleaned[idx + 1..].is_empty() =>
                {
                    &cleaned[..idx]
                }
                _ => cleaned,
            };
            if let Some(dot) = base.find('.') {
                let left = &base[..dot];
                let right = &base[dot + 1..];
                if left.len() == 4
                    && (4..=5).contains(&right.len())
                    && left.bytes().all(|b| b.is_ascii_digit())
                    && right.bytes().all(|b| b.is_ascii_digit())
                {
                    return Some(format!("arxiv:{base}"));
                }
            }
        }
    }

    // 2. IETF RFC canonical ID (`rfc:<digits>`)
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let cleaned = seg
            .strip_suffix(".txt")
            .or_else(|| seg.strip_suffix(".html"))
            .or_else(|| seg.strip_suffix(".pdf"))
            .unwrap_or(seg);
        if cleaned.len() >= 6 && cleaned.as_bytes()[..3].eq_ignore_ascii_case(b"rfc") {
            let digits = &cleaned[3..];
            if (3..=5).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()) {
                return Some(format!("rfc:{digits}"));
            }
        }
    }

    // 3. DOI canonical ID (`doi:10.<registrant>/<suffix>`)
    if bare_host == "doi.org"
        || bare_host == "dx.doi.org"
        || path.contains("/doi/")
        || bare_host == "api.crossref.org"
    {
        if let Some(idx) = path.find("10.") {
            let rest = path[idx..].trim_end_matches('/');
            if let Some(slash) = rest.find('/') {
                let registrant = &rest[3..slash];
                let suffix = &rest[slash + 1..];
                if (4..=9).contains(&registrant.len())
                    && registrant.bytes().all(|b| b.is_ascii_digit())
                    && !suffix.is_empty()
                {
                    let mut normalized = String::with_capacity(4 + rest.len());
                    normalized.push_str("doi:");
                    for b in rest.bytes() {
                        normalized.push(b.to_ascii_lowercase() as char);
                    }
                    return Some(normalized);
                }
            }
        }
    }

    None
}

#[inline]
fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if hb.len() < nb.len() {
        return false;
    }
    let first = nb[0];
    let last_start = hb.len() - nb.len();
    let mut i = 0usize;
    while i <= last_start {
        if hb[i].to_ascii_lowercase() == first {
            let mut j = 1usize;
            while j < nb.len() && hb[i + j].to_ascii_lowercase() == nb[j] {
                j += 1;
            }
            if j == nb.len() {
                return true;
            }
        }
        i += 1;
    }
    false
}

pub(crate) fn looks_like_seo_listicle_title(title: &str) -> bool {
    const EN: &[&str] = &[
        "top 5 ",
        "top 10 ",
        "top 15 ",
        "top 20 ",
        "best ",
        "ultimate guide",
        "roundup",
        "curated list",
        "you need to know",
    ];
    const JA: &[&str] = &[
        "まとめ",
        "おすすめ",
        "徹底比較",
        "ランキング",
        "選！",
        "選まとめ",
        "選を",
        "選【",
    ];
    if EN
        .iter()
        .any(|&p| contains_ascii_case_insensitive(title, p))
        || JA.iter().any(|&p| title.contains(p))
    {
        return true;
    }
    let mut prev_digit = false;
    for ch in title.chars() {
        if prev_digit && ch == '選' {
            return true;
        }
        prev_digit = ch.is_ascii_digit();
    }
    false
}

#[inline]
fn fnv1a_push_byte(hash: u64, b: u8) -> u64 {
    (hash ^ (b as u64)).wrapping_mul(0x0000_0100_0000_01b3)
}

#[inline]
fn fnv1a_push_char(mut hash: u64, ch: char) -> u64 {
    let mut buf = [0u8; 4];
    for &b in ch.encode_utf8(&mut buf).as_bytes() {
        hash = fnv1a_push_byte(hash, b);
    }
    hash
}

#[allow(dead_code)]
fn title_or_slug_token_hashes(url: &str, title: &str) -> Vec<u64> {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    let source = if title.trim().len() >= 12 {
        title
    } else {
        // Fallback to URL path slug when title is absent.
        url.split(['?', '#']).next().unwrap_or(url)
    };
    let mut hashes: Vec<u64> = Vec::with_capacity(12);
    let mut h = FNV_OFFSET;
    let mut token_bytes = 0usize;
    for ch in source.chars() {
        if ch.is_alphanumeric() {
            if ch.is_ascii() {
                h = fnv1a_push_byte(h, (ch as u8).to_ascii_lowercase());
                token_bytes += 1;
            } else {
                for lower in ch.to_lowercase() {
                    h = fnv1a_push_char(h, lower);
                    token_bytes += lower.len_utf8();
                }
            }
        } else if token_bytes > 0 {
            if token_bytes >= 3 {
                hashes.push(h);
            }
            h = FNV_OFFSET;
            token_bytes = 0;
        }
    }
    if token_bytes >= 3 {
        hashes.push(h);
    }
    hashes.sort_unstable();
    hashes.dedup();
    hashes
}

/// Compute sorted deduplicated FNV-1a token hashes from body text (capped at
/// `max_tokens` sampled tokens) for fast post-fetch mirror near-duplicate detection.
pub(crate) fn text_token_hashes(text: &str, max_tokens: usize) -> Vec<u64> {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    if max_tokens == 0 {
        return Vec::new();
    }
    let mut hashes: Vec<u64> = Vec::with_capacity(max_tokens.min(256));
    let mut h = FNV_OFFSET;
    let mut token_bytes = 0usize;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if ch.is_ascii() {
                h = fnv1a_push_byte(h, (ch as u8).to_ascii_lowercase());
                token_bytes += 1;
            } else {
                for lower in ch.to_lowercase() {
                    h = fnv1a_push_char(h, lower);
                    token_bytes += lower.len_utf8();
                }
            }
        } else if token_bytes > 0 {
            if token_bytes >= 3 {
                hashes.push(h);
                if hashes.len() >= max_tokens {
                    break;
                }
            }
            h = FNV_OFFSET;
            token_bytes = 0;
        }
    }
    if token_bytes >= 3 && hashes.len() < max_tokens {
        hashes.push(h);
    }
    hashes.sort_unstable();
    hashes.dedup();
    hashes
}

#[inline]
pub(crate) fn token_hash_jaccard(a: &[u64], b: &[u64]) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut inter) = (0usize, 0usize, 0usize);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                inter += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = a.len() + b.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

#[allow(dead_code)]
#[inline]
fn primary_tier_index(tier: PrimarySourceTier) -> usize {
    match tier {
        PrimarySourceTier::Academic => 0,
        PrimarySourceTier::OfficialDocs => 1,
        PrimarySourceTier::CodeRepo => 2,
        PrimarySourceTier::News => 3,
        PrimarySourceTier::Community => 4,
        PrimarySourceTier::Other => 5,
    }
}

/// Rank and select URLs using Primary-Source Authority weighting, SEO duplicate /
/// content-farm penalties, and `grove-insight` greedy multi-domain & multi-tier
/// diversity selection.
#[allow(dead_code)]
pub fn select_authority_diverse_urls(
    candidates: Vec<AuthorityUrlInput>,
    config: &AuthorityRankConfig,
) -> Vec<RankedUrlSelection> {
    if config.limit == 0 || candidates.is_empty() {
        return Vec::new();
    }

    struct ScoredCand {
        url: String,
        canonical_url: String,
        host: String,
        host_id: usize,
        tier: PrimarySourceTier,
        is_mirror: bool,
        work_key: Option<String>,
        base_score: f64,
        original_rank: usize,
        signals: Vec<&'static str>,
        tokens: Vec<u64>,
        picked: bool,
    }

    let mut seen_canon = HashSet::with_capacity(candidates.len());
    let mut host_ids: HashMap<String, usize> = HashMap::with_capacity(candidates.len().min(64));
    let mut scored: Vec<ScoredCand> = Vec::with_capacity(candidates.len());

    for cand in candidates {
        let trimmed = cand.url.trim();
        if trimmed.is_empty() {
            continue;
        }
        let canon = canonicalize_url(trimmed);
        if !seen_canon.insert(canon.clone()) {
            continue;
        }
        let host = host_from_canonical(&canon)
            .map(str::to_owned)
            .unwrap_or_else(|| host_of_url(trimmed));
        let bare = host.strip_prefix("www.").unwrap_or(&host);
        let is_mirror = is_mirror_or_aggregator_host(bare);

        let host_id = if let Some(&id) = host_ids.get(&host) {
            id
        } else {
            let next_id = host_ids.len();
            host_ids.insert(host.clone(), next_id);
            next_id
        };

        let tier = classify_primary_source_tier(trimmed, Some(&cand.title), Some(&cand.snippet));
        let (_, url_signals) = classify_url_tier(trimmed);

        let mut score = match tier {
            PrimarySourceTier::Academic => 40.0,
            PrimarySourceTier::OfficialDocs => 36.0,
            PrimarySourceTier::CodeRepo => 28.0,
            PrimarySourceTier::News => 12.0,
            PrimarySourceTier::Community => 4.0,
            PrimarySourceTier::Other => 0.0,
        };

        let mut signals: Vec<&'static str> = Vec::with_capacity(8);
        signals.push(match tier {
            PrimarySourceTier::Academic => "tier:academic",
            PrimarySourceTier::OfficialDocs => "tier:official_docs",
            PrimarySourceTier::CodeRepo => "tier:code_repo",
            PrimarySourceTier::News => "tier:news",
            PrimarySourceTier::Community => "tier:community",
            PrimarySourceTier::Other => "tier:other",
        });

        let (canon_boost, canon_sig) = canonical_authority_boost(bare);
        if let Some(sig) = canon_sig {
            score += canon_boost;
            signals.push(sig);
        }

        for sig in &url_signals {
            match sig.as_str() {
                "pdf" => {
                    score += 10.0;
                    signals.push("pdf");
                }
                "doi" => {
                    score += 10.0;
                    signals.push("doi");
                }
                "gov" => {
                    score += 12.0;
                    signals.push("gov");
                }
                "spec" => {
                    score += 10.0;
                    signals.push("spec");
                }
                "release" => {
                    score += 8.0;
                    signals.push("release");
                }
                _ => {}
            }
        }

        // Preserve original search relevance via reciprocal-rank decay.
        score += 18.0 / (1.0 + 0.15 * cand.original_rank as f64);

        if config.enable_seo_penalty {
            if is_mirror {
                score -= 24.0;
                signals.push("mirror_aggregator_penalty");
            }
            if is_seo_farm_host(bare) {
                score -= 18.0;
                signals.push("seo_farm_penalty");
            }
            if looks_like_seo_listicle_title(&cand.title) {
                score -= 25.0;
                signals.push("seo_listicle_penalty");
            }
        }

        let work_key = extract_canonical_work_key(trimmed, bare);
        let tokens = title_or_slug_token_hashes(trimmed, &cand.title);
        scored.push(ScoredCand {
            url: trimmed.to_owned(),
            canonical_url: canon,
            host,
            host_id,
            tier,
            is_mirror,
            work_key,
            base_score: score,
            original_rank: cand.original_rank,
            signals,
            tokens,
            picked: false,
        });
    }

    // Deduplicate mirrors/format variants sharing the same canonical work key
    // (e.g. `arxiv:<id>`, `rfc:<num>`, `doi:<id>`) by keeping only the highest-authority
    // canonical URL and marking lower-authority mirrors as already picked (suppressed).
    let mut best_by_work: HashMap<String, usize> = HashMap::new();
    for i in 0..scored.len() {
        let Some(key) = scored[i].work_key.clone() else {
            continue;
        };
        if let Some(&prev_idx) = best_by_work.get(&key) {
            let cur = &scored[i];
            let prev = &scored[prev_idx];
            let cur_wins = (prev.is_mirror && !cur.is_mirror)
                || (prev.is_mirror == cur.is_mirror
                    && (cur.base_score > prev.base_score
                        || (cur.base_score == prev.base_score
                            && cur.original_rank < prev.original_rank)));
            if cur_wins {
                scored[prev_idx].picked = true;
                best_by_work.insert(key, i);
            } else {
                scored[i].picked = true;
            }
        } else {
            best_by_work.insert(key, i);
        }
    }

    // Greedy `grove-insight` diversity selection:
    // At each step, pick the highest dynamically-adjusted unpicked candidate
    // respecting `max_per_host`, per-host repeat penalty, multi-domain primary
    // diversity (>= 4 unique primary domains when available), multi-tier primary
    // diversity bonus, and cross-domain SEO/mirror title/slug duplicate suppression.
    let num_hosts = host_ids.len();
    let mut selected: Vec<RankedUrlSelection> = Vec::with_capacity(config.limit.min(scored.len()));
    let mut host_counts: Vec<usize> = vec![0; num_hosts];
    let mut host_has_primary: Vec<bool> = vec![false; num_hosts];
    let mut unique_primary_hosts = 0usize;
    let mut tier_counts = [0usize; 6];
    let mut selected_indices: Vec<usize> = Vec::with_capacity(config.limit);

    for pass in 0..2 {
        // Pass 0 enforces `max_per_host`; Pass 1 backfills if fewer than `limit` selected.
        while selected.len() < config.limit {
            let mut best_idx: Option<usize> = None;
            let mut best_eff_score = f64::NEG_INFINITY;
            let mut best_is_seo_dup = false;
            let mut best_is_mirror_dup = false;

            for (i, cand) in scored.iter().enumerate() {
                if cand.picked {
                    continue;
                }
                let h_count = host_counts[cand.host_id];
                if pass == 0 && config.max_per_host > 0 && h_count >= config.max_per_host {
                    continue;
                }

                let mut eff = cand.base_score - config.host_repeat_penalty * (h_count as f64);

                // Boost novel primary-source domains so we achieve >= 4 unique primary domains
                // whenever available before taking repeat URLs from an already-represented host.
                if cand.tier.is_primary() && !cand.is_mirror {
                    if !host_has_primary[cand.host_id] {
                        eff += if unique_primary_hosts < 4 { 18.0 } else { 6.0 };
                    }
                    // Boost first representative of each primary tier (Academic, OfficialDocs, CodeRepo).
                    if tier_counts[primary_tier_index(cand.tier)] == 0 {
                        eff += config.tier_diversity_bonus;
                    }
                }

                // Penalize cross-domain syndicated/SEO or mirror near-duplicate titles/slugs.
                let mut is_seo_dup = false;
                let mut is_mirror_dup = false;
                if config.enable_seo_penalty && cand.tokens.len() >= 4 {
                    let mirror_clone = cand.is_mirror
                        && selected_indices.iter().any(|&prev_i| {
                            scored[prev_i].tier.is_primary()
                                && token_hash_jaccard(&scored[prev_i].tokens, &cand.tokens) >= 0.65
                        });
                    if mirror_clone {
                        eff -= 36.0;
                        is_mirror_dup = true;
                    } else if selected_indices.iter().any(|&prev_i| {
                        token_hash_jaccard(&scored[prev_i].tokens, &cand.tokens) >= 0.72
                    }) {
                        eff -= 30.0;
                        is_seo_dup = true;
                    }
                }

                let better = match best_idx {
                    None => true,
                    Some(prev_idx) => {
                        eff > best_eff_score
                            || (eff == best_eff_score
                                && cand.original_rank < scored[prev_idx].original_rank)
                    }
                };
                if better {
                    best_idx = Some(i);
                    best_eff_score = eff;
                    best_is_seo_dup = is_seo_dup;
                    best_is_mirror_dup = is_mirror_dup;
                }
            }

            let Some(pick_idx) = best_idx else {
                break;
            };
            scored[pick_idx].picked = true;
            let cand = &scored[pick_idx];
            host_counts[cand.host_id] += 1;
            if cand.tier.is_primary() && !cand.is_mirror && !host_has_primary[cand.host_id] {
                host_has_primary[cand.host_id] = true;
                unique_primary_hosts += 1;
            }
            tier_counts[primary_tier_index(cand.tier)] += 1;
            selected_indices.push(pick_idx);

            let mut sigs = cand.signals.clone();
            if best_is_mirror_dup {
                sigs.push("mirror_dup_penalty");
            } else if best_is_seo_dup {
                sigs.push("seo_dup_penalty");
            }

            selected.push(RankedUrlSelection {
                url: cand.url.clone(),
                canonical_url: cand.canonical_url.clone(),
                host: cand.host.clone(),
                tier: cand.tier,
                score: (best_eff_score * 100.0).round() / 100.0,
                signals: sigs,
            });
        }
    }

    selected
}
