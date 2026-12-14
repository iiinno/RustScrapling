//! Multilingual parallel search and precision condition filters for `rscr research` (#304).
//!
//! Covers:
//! - `--langs ja,en,zh` parallel multilingual queries, deduplication, per-language
//!   domain diversity, balanced token/char budgeting, and `[lang: <code>]` output tagging.
//! - `--since` / `--after` / `--before`, `--site`, `--exclude-site`, `--filetype`
//!   two-stage filtering:
//!   1. Search provider query operators (`site:`, `-site:`, `filetype:`) and `time_range`.
//!   2. Post-fetch verification against `final_url`, `Content-Type` / PDF magic, and
//!      page publication/modification dates (`datePublished`, `article:published_time`,
//!      `dateModified`, HTTP `Last-Modified`).

use clap::Args;
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

use crate::research::{
    canonicalize_url, extract_host_slice_fast, host_from_canonical, host_of_url,
};

const SECS_PER_DAY: i64 = 86_400;

#[derive(Args, Debug, Clone, Default)]
pub struct ResearchFilterArgs {
    /// Comma-separated languages for parallel cross-lingual search and balanced
    /// deduplicated collection (e.g. "ja,en,zh").
    #[arg(long, value_delimiter = ',')]
    pub langs: Vec<String>,
    /// Relative lower bound for publication date (e.g. "24h", "7d", "2w", "3m", "1y",
    /// or "day", "week", "month", "year").
    #[arg(long)]
    pub since: Option<String>,
    /// Inclusive lower bound for publication date (YYYY-MM-DD or RFC 3339).
    #[arg(long)]
    pub after: Option<String>,
    /// Inclusive upper bound for publication date (YYYY-MM-DD or RFC 3339).
    #[arg(long)]
    pub before: Option<String>,
    /// Restrict results to one or more domains (comma-separated, e.g. "docs.rs,github.com").
    #[arg(long, value_delimiter = ',')]
    pub site: Vec<String>,
    /// Exclude one or more domains from results (comma-separated).
    #[arg(long, value_delimiter = ',')]
    pub exclude_site: Vec<String>,
    /// Restrict results to a specific file type (e.g. "pdf", "html", "json").
    #[arg(long)]
    pub filetype: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedResearchFilters {
    pub langs: Vec<String>,
    pub after_epoch: Option<i64>,
    pub before_epoch: Option<i64>,
    pub time_range: Option<&'static str>,
    pub sites: Vec<String>,
    pub exclude_sites: Vec<String>,
    pub filetype: Option<String>,
}

impl ResolvedResearchFilters {
    pub fn resolve(args: &ResearchFilterArgs) -> Result<Self, String> {
        let now_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        Self::resolve_at(args, now_epoch)
    }

    pub fn resolve_at(args: &ResearchFilterArgs, now_epoch: i64) -> Result<Self, String> {
        let mut langs = Vec::new();
        let mut seen_langs = HashSet::new();
        for raw in &args.langs {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if seen_langs.insert(key) {
                langs.push(trimmed.to_string());
            }
        }

        let since_epoch = match args
            .since
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(spec) => Some(parse_relative_since(spec, now_epoch)?),
            None => None,
        };
        let explicit_after = match args
            .after
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(parse_date_bound(raw, false)?),
            None => None,
        };
        let after_epoch = match (since_epoch, explicit_after) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let before_epoch = match args
            .before
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(parse_date_bound(raw, true)?),
            None => None,
        };

        if let (Some(a), Some(b)) = (after_epoch, before_epoch) {
            if a > b {
                return Err(format!(
                    "invalid date range: lower bound ({}) is after upper bound ({})",
                    format_utc_date(a),
                    format_utc_date(b)
                ));
            }
        }

        let time_range = after_epoch.and_then(|after| infer_time_range(after, now_epoch));

        let sites = normalize_domains(&args.site);
        let exclude_sites = normalize_domains(&args.exclude_site);
        let filetype = args
            .filetype
            .as_deref()
            .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        Ok(Self {
            langs,
            after_epoch,
            before_epoch,
            time_range,
            sites,
            exclude_sites,
            filetype,
        })
    }

    pub fn has_date_filter(&self) -> bool {
        self.after_epoch.is_some() || self.before_epoch.is_some()
    }

    pub fn has_site_filter(&self) -> bool {
        !self.sites.is_empty() || !self.exclude_sites.is_empty()
    }

    pub fn is_multilang(&self) -> bool {
        !self.langs.is_empty()
    }

    /// Build the effective search query with precision operators (`site:`, `-site:`, `filetype:`).
    pub fn build_provider_query(&self, base_query: &str) -> String {
        let trimmed = base_query.trim();
        let est_cap = trimmed.len()
            + self.sites.len() * 24
            + self.exclude_sites.len() * 20
            + self.filetype.as_ref().map_or(0, |f| f.len() + 10);
        let mut out = String::with_capacity(est_cap);
        if !trimmed.is_empty() {
            out.push_str(trimmed);
        }
        if self.sites.len() == 1 {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("site:");
            out.push_str(&self.sites[0]);
        } else if self.sites.len() > 1 {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push('(');
            for (i, d) in self.sites.iter().enumerate() {
                if i > 0 {
                    out.push_str(" OR ");
                }
                out.push_str("site:");
                out.push_str(d);
            }
            out.push(')');
        }
        for d in &self.exclude_sites {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("-site:");
            out.push_str(d);
        }
        if let Some(ft) = &self.filetype {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str("filetype:");
            out.push_str(ft);
        }
        out
    }

    /// Check whether a URL satisfies `--site` and `--exclude-site`.
    pub fn check_site(&self, raw_url: &str) -> Result<(), String> {
        if !self.has_site_filter() {
            return Ok(());
        }
        let owned_host;
        let host: &str = if let Some(fast) = extract_host_slice_fast(raw_url) {
            fast
        } else {
            owned_host = Url::parse(raw_url.trim())
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .unwrap_or_default();
            &owned_host
        };
        if host.is_empty() {
            return Err("URL has no host".to_string());
        }
        if !self.sites.is_empty() && !self.sites.iter().any(|d| host_matches_domain(host, d)) {
            return Err(format!(
                "host '{}' does not match --site ({})",
                host.to_ascii_lowercase(),
                self.sites.join(", ")
            ));
        }
        if let Some(excluded) = self
            .exclude_sites
            .iter()
            .find(|d| host_matches_domain(host, d))
        {
            return Err(format!(
                "host '{}' matched --exclude-site '{excluded}'",
                host.to_ascii_lowercase()
            ));
        }
        Ok(())
    }

    /// Check whether a fetched response satisfies `--filetype`.
    pub fn check_filetype(
        &self,
        final_url: &str,
        content_type: Option<&str>,
        is_pdf_body: bool,
    ) -> Result<(), String> {
        let Some(ft) = self.filetype.as_deref() else {
            return Ok(());
        };
        let ct = content_type
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let owned_ext;
        let url_ext: &str = if let Some(ext) = extract_url_ext_fast(final_url) {
            ext
        } else {
            owned_ext = Url::parse(final_url.trim())
                .ok()
                .and_then(|u| {
                    u.path_segments()
                        .and_then(|mut s| s.next_back())
                        .and_then(|seg| seg.rsplit_once('.'))
                        .map(|(_, ext)| ext.to_ascii_lowercase())
                })
                .unwrap_or_default();
            &owned_ext
        };

        let matched = match ft {
            "pdf" => {
                is_pdf_body
                    || ct.eq_ignore_ascii_case("application/pdf")
                    || url_ext.eq_ignore_ascii_case("pdf")
            }
            "html" | "htm" => {
                ct.eq_ignore_ascii_case("text/html")
                    || ct.eq_ignore_ascii_case("application/xhtml+xml")
                    || url_ext.eq_ignore_ascii_case("html")
                    || url_ext.eq_ignore_ascii_case("htm")
            }
            "json" => contains_ascii_ci(ct, "json") || url_ext.eq_ignore_ascii_case("json"),
            "xml" => contains_ascii_ci(ct, "xml") || url_ext.eq_ignore_ascii_case("xml"),
            "txt" | "text" => {
                ct.eq_ignore_ascii_case("text/plain") || url_ext.eq_ignore_ascii_case("txt")
            }
            "md" | "markdown" => {
                contains_ascii_ci(ct, "markdown")
                    || url_ext.eq_ignore_ascii_case("md")
                    || url_ext.eq_ignore_ascii_case("markdown")
            }
            "csv" => ct.eq_ignore_ascii_case("text/csv") || url_ext.eq_ignore_ascii_case("csv"),
            other => {
                url_ext.eq_ignore_ascii_case(other)
                    || (ct.len() > other.len()
                        && ct.as_bytes()[ct.len() - other.len() - 1] == b'/'
                        && ct[ct.len() - other.len()..].eq_ignore_ascii_case(other))
            }
        };
        if matched {
            Ok(())
        } else {
            let ct_low = ct.to_ascii_lowercase();
            let ext_low = url_ext.to_ascii_lowercase();
            Err(format!(
                "response (content-type='{}', url_ext='{}') does not match --filetype '{ft}'",
                if ct_low.is_empty() {
                    "unknown"
                } else {
                    &ct_low
                },
                if ext_low.is_empty() { "none" } else { &ext_low },
            ))
        }
    }

    /// Post-fetch date verification against page `published_at`, `modified_at`, and HTTP `Last-Modified`.
    ///
    /// Returns `Ok(Some(raw_date))` when a date was found and falls inside the requested range
    /// (or when no date filter is active), `Ok(None)` when no parseable date metadata was found,
    /// and `Err(reason)` when a parseable date falls outside `[after_epoch, before_epoch]`.
    pub fn check_date(
        &self,
        published_at: Option<&str>,
        modified_at: Option<&str>,
        last_modified_header: Option<&str>,
    ) -> Result<Option<String>, String> {
        let resolved = resolve_page_date(published_at, modified_at, last_modified_header);
        if !self.has_date_filter() {
            return Ok(resolved.map(|(raw, _, _)| raw));
        }
        let Some((raw, start_epoch, end_epoch)) = resolved else {
            return Ok(None);
        };
        if let Some(after) = self.after_epoch {
            if end_epoch < after {
                return Err(format!(
                    "page date '{raw}' is earlier than lower bound {}",
                    format_utc_date(after)
                ));
            }
        }
        if let Some(before) = self.before_epoch {
            if start_epoch > before {
                return Err(format!(
                    "page date '{raw}' is later than upper bound {}",
                    format_utc_date(before)
                ));
            }
        }
        Ok(Some(raw))
    }
}

/// Append optional `time_range` parameter to an already-built search provider URL.
pub fn append_time_range_param(
    search_url: &str,
    time_range: Option<&str>,
) -> Result<String, String> {
    let Some(range) = time_range.filter(|s| !s.is_empty()) else {
        return Ok(search_url.to_string());
    };
    let mut parsed =
        Url::parse(search_url).map_err(|e| format!("invalid search URL '{search_url}': {e}"))?;
    let already_has = parsed
        .query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("time_range"));
    if !already_has {
        parsed.query_pairs_mut().append_pair("time_range", range);
    }
    Ok(parsed.to_string())
}

/// Extract HTTP `Last-Modified` header value (case-insensitive).
pub fn last_modified_header(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("last-modified"))
        .map(|(_, v)| v.as_str())
}

/// Deduplicate and round-robin select URLs across multiple language buckets while
/// enforcing per-language `max_per_host` diversity and backfilling from overflow.
pub fn select_multilang_urls(
    buckets: Vec<(String, Vec<String>)>,
    limit: usize,
    max_per_host: usize,
) -> Vec<(String, Option<String>)> {
    if limit == 0 || buckets.is_empty() {
        return Vec::new();
    }

    struct LangQueue {
        lang: String,
        primary: VecDeque<(String, String)>,
        overflow: VecDeque<(String, String)>,
    }

    let mut queues: Vec<LangQueue> = Vec::with_capacity(buckets.len());
    for (lang, urls) in buckets {
        let cap = urls.len().min(limit.saturating_mul(2)).max(16);
        let mut lang_seen = HashSet::with_capacity(cap);
        let mut host_counts: HashMap<String, usize> = HashMap::with_capacity(limit.clamp(16, 256));
        let mut primary = VecDeque::with_capacity(limit.min(urls.len()));
        let mut overflow = VecDeque::new();
        for u in urls {
            let trimmed = u.trim();
            if trimmed.is_empty() {
                continue;
            }
            let canon = canonicalize_url(trimmed);
            if lang_seen.contains(&canon) {
                continue;
            }
            let owned_host;
            let host_ref: &str = match host_from_canonical(&canon) {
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
            let url_owned = if trimmed.len() == u.len() {
                u
            } else {
                trimmed.to_string()
            };
            lang_seen.insert(canon.clone());
            if count_ok {
                primary.push_back((url_owned, canon));
                if primary.len() >= limit {
                    break;
                }
            } else if overflow.len() < limit.saturating_sub(primary.len()) {
                overflow.push_back((url_owned, canon));
            }
        }
        queues.push(LangQueue {
            lang,
            primary,
            overflow,
        });
    }

    let mut global_seen = HashSet::with_capacity(limit);
    let mut selected: Vec<(String, Option<String>)> = Vec::with_capacity(limit);

    // Pass 1: round-robin across each language's domain-diverse primary queue.
    loop {
        if selected.len() >= limit {
            return selected;
        }
        let mut progressed = false;
        for q in &mut queues {
            if selected.len() >= limit {
                break;
            }
            while let Some((u, canon)) = q.primary.pop_front() {
                if global_seen.insert(canon) {
                    selected.push((u, Some(q.lang.clone())));
                    progressed = true;
                    break;
                }
            }
        }
        if !progressed {
            break;
        }
    }

    // Pass 2: round-robin backfill from overflow queues.
    loop {
        if selected.len() >= limit {
            break;
        }
        let mut progressed = false;
        for q in &mut queues {
            if selected.len() >= limit {
                break;
            }
            while let Some((u, canon)) = q.overflow.pop_front() {
                if global_seen.insert(canon) {
                    selected.push((u, Some(q.lang.clone())));
                    progressed = true;
                    break;
                }
            }
        }
        if !progressed {
            break;
        }
    }

    selected
}

/// Annotate compact Markdown output with `[lang: <code>]` on the `Source:` header line.
pub fn annotate_markdown_lang(rendered: &str, lang: &str) -> String {
    let lang = lang.trim();
    if lang.is_empty() {
        return rendered.to_string();
    }
    let tag = format!(" [lang: {lang}]");
    let mut out = String::with_capacity(rendered.len() + tag.len());
    let mut annotated = false;
    for line in rendered.split_inclusive('\n') {
        if !annotated && line.starts_with("Source: ") {
            if let Some(stripped) = line.strip_suffix('\n') {
                out.push_str(stripped);
                out.push_str(&tag);
                out.push('\n');
            } else {
                out.push_str(line);
                out.push_str(&tag);
            }
            annotated = true;
        } else {
            out.push_str(line);
        }
    }
    if !annotated {
        out.push_str(&format!("[lang: {lang}]\n"));
    }
    out
}

/// Annotate each JSONL provenance block line with `"lang": "<code>"`.
pub fn annotate_jsonl_lang(jsonl: &str, lang: &str) -> Result<String, String> {
    let lang = lang.trim();
    if lang.is_empty() {
        return Ok(jsonl.to_string());
    }
    let mut out = String::with_capacity(jsonl.len() + 32);
    for line in jsonl.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let mut val: Value =
            serde_json::from_str(line).map_err(|e| format!("parsing provenance JSONL: {e}"))?;
        if let Some(obj) = val.as_object_mut() {
            obj.insert("lang".to_string(), Value::String(lang.to_string()));
        }
        let serialized = serde_json::to_string(&val)
            .map_err(|e| format!("serializing provenance JSONL: {e}"))?;
        out.push_str(&serialized);
        out.push('\n');
    }
    Ok(out)
}

/// Compute per-source character budget when `--max-chars` is set across multiple languages.
///
/// Reserves an equal share of the remaining total budget for each language that still has
/// pending items, preventing the first language from exhausting `--max-chars`.
pub fn balanced_per_source_cap(
    per_source_default: usize,
    total_cap: Option<usize>,
    total_emitted_chars: usize,
    remaining_items_for_lang: usize,
    remaining_distinct_langs: usize,
) -> Option<usize> {
    let Some(cap) = total_cap else {
        return Some(per_source_default);
    };
    if total_emitted_chars >= cap {
        return None;
    }
    let remaining_total = cap - total_emitted_chars;
    let lang_share = if remaining_distinct_langs > 1 {
        let fair = remaining_total / remaining_distinct_langs;
        let per_item_in_lang = fair / remaining_items_for_lang.max(1);
        per_item_in_lang.max(120).min(remaining_total)
    } else {
        remaining_total
    };
    let effective = if per_source_default == 0 {
        lang_share
    } else {
        per_source_default.min(lang_share)
    };
    Some(effective.min(remaining_total))
}

fn normalize_domains(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let host = if trimmed.contains("://") {
            Url::parse(trimmed)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| trimmed.to_string())
        } else {
            trimmed
                .split('/')
                .next()
                .unwrap_or(trimmed)
                .split(':')
                .next()
                .unwrap_or(trimmed)
                .to_string()
        };
        let norm = host.trim_matches('.').to_ascii_lowercase();
        if !norm.is_empty() && seen.insert(norm.clone()) {
            out.push(norm);
        }
    }
    out
}

#[inline]
fn host_matches_domain(host: &str, domain: &str) -> bool {
    if host.len() == domain.len() {
        host.eq_ignore_ascii_case(domain)
    } else if host.len() > domain.len() {
        let split = host.len() - domain.len();
        host.as_bytes()[split - 1] == b'.' && host[split..].eq_ignore_ascii_case(domain)
    } else {
        false
    }
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    let first_lo = n[0].to_ascii_lowercase();
    let first_hi = n[0].to_ascii_uppercase();
    let limit = h.len() - n.len();
    for i in 0..=limit {
        let b = h[i];
        if (b == first_lo || b == first_hi) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return true;
        }
    }
    false
}

/// Fast zero-allocation URL file extension extractor for clean HTTP(S) URLs.
/// Returns `Some("")` when the URL is valid HTTP(S) with no extension, or `None` to fall back to `Url::parse`.
#[inline]
fn extract_url_ext_fast(raw_url: &str) -> Option<&str> {
    let trimmed = raw_url.trim();
    let bytes = trimmed.as_bytes();
    let after_scheme = if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &trimmed[8..]
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &trimmed[7..]
    } else {
        return None;
    };
    let path_start = match after_scheme
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
    {
        Some(pos) if after_scheme.as_bytes()[pos] == b'/' => pos,
        _ => return Some(""),
    };
    let rest = &after_scheme[path_start..];
    let path_end = rest
        .as_bytes()
        .iter()
        .position(|&b| b == b'?' || b == b'#')
        .unwrap_or(rest.len());
    let path = &rest[..path_end];
    if path.as_bytes().contains(&b'\\') {
        return None;
    }
    let last_seg = path.rsplit('/').next().unwrap_or("");
    match last_seg.rsplit_once('.') {
        Some((_, ext)) => Some(ext),
        None => Some(""),
    }
}

fn infer_time_range(after_epoch: i64, now_epoch: i64) -> Option<&'static str> {
    let diff = now_epoch.saturating_sub(after_epoch);
    if diff <= SECS_PER_DAY + 3600 {
        Some("day")
    } else if diff <= 7 * SECS_PER_DAY + 3600 {
        Some("week")
    } else if diff <= 31 * SECS_PER_DAY + 3600 {
        Some("month")
    } else if diff <= 366 * SECS_PER_DAY + 3600 {
        Some("year")
    } else {
        None
    }
}

pub fn parse_relative_since(spec: &str, now_epoch: i64) -> Result<i64, String> {
    let lower = spec.trim().to_ascii_lowercase();
    let delta_secs: i64 = match lower.as_str() {
        "day" => SECS_PER_DAY,
        "week" => 7 * SECS_PER_DAY,
        "month" => 30 * SECS_PER_DAY,
        "year" => 365 * SECS_PER_DAY,
        _ => {
            if lower.len() < 2 {
                return Err(format!(
                    "invalid --since '{spec}': expected e.g. '24h', '7d', '2w', '3m', '1y', or 'day'/'week'/'month'/'year'"
                ));
            }
            let (num_part, unit) = lower.split_at(lower.len() - 1);
            let count: i64 = num_part.parse().map_err(|_| {
                format!(
                    "invalid --since '{spec}': expected a positive integer followed by h/d/w/m/y"
                )
            })?;
            if count <= 0 {
                return Err(format!("invalid --since '{spec}': duration must be > 0"));
            }
            let unit_secs = match unit {
                "h" => 3600,
                "d" => SECS_PER_DAY,
                "w" => 7 * SECS_PER_DAY,
                "m" => 30 * SECS_PER_DAY,
                "y" => 365 * SECS_PER_DAY,
                _ => {
                    return Err(format!(
                        "invalid --since '{spec}': unsupported unit '{unit}' (use h, d, w, m, or y)"
                    ));
                }
            };
            count
                .checked_mul(unit_secs)
                .ok_or_else(|| format!("invalid --since '{spec}': duration overflow"))?
        }
    };
    Ok(now_epoch.saturating_sub(delta_secs))
}

pub fn parse_date_bound(raw: &str, end_of_day: bool) -> Result<i64, String> {
    let trimmed = raw.trim();
    if let Some((start, end)) = parse_iso_timestamp_range(trimmed) {
        return Ok(if end_of_day { end } else { start });
    }
    Err(format!(
        "invalid date '{raw}': expected YYYY-MM-DD or RFC 3339 timestamp (e.g. 2026-01-15)"
    ))
}

/// Resolve the best available page date from `published_at`, `modified_at`, or HTTP `Last-Modified`.
pub fn resolve_page_date(
    published_at: Option<&str>,
    modified_at: Option<&str>,
    last_modified_header: Option<&str>,
) -> Option<(String, i64, i64)> {
    for candidate in [published_at, modified_at, last_modified_header]
        .into_iter()
        .flatten()
    {
        let trimmed = candidate.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((start, end)) = parse_metadata_timestamp(trimmed) {
            return Some((trimmed.to_string(), start, end));
        }
    }
    None
}

/// Parse an ISO-8601/RFC 3339 date or HTTP-date (`Last-Modified`) into an inclusive UTC
/// epoch-second range `(start_epoch, end_epoch)`.
pub fn parse_metadata_timestamp(raw: &str) -> Option<(i64, i64)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(range) = parse_iso_timestamp_range(trimmed) {
        return Some(range);
    }
    if let Some(epoch) = parse_http_date(trimmed) {
        return Some((epoch, epoch));
    }
    None
}

fn parse_iso_timestamp_range(s: &str) -> Option<(i64, i64)> {
    // Normalize `/` date separators (e.g. 2026/05/10) for date prefix.
    let bytes = s.as_bytes();
    if bytes.len() < 4 || !bytes[0..4].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    if s.len() == 4 {
        let start = civil_to_epoch(year, 1, 1, 0, 0, 0)?;
        let end = civil_to_epoch(year, 12, 31, 23, 59, 59)?;
        return Some((start, end));
    }
    let sep1 = bytes[4];
    if sep1 != b'-' && sep1 != b'/' {
        return None;
    }
    if bytes.len() < 7 || !bytes[5..7].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let month: u32 = s[5..7].parse().ok()?;
    if s.len() == 7 {
        let last_day = days_in_month(year, month)?;
        let start = civil_to_epoch(year, month, 1, 0, 0, 0)?;
        let end = civil_to_epoch(year, month, last_day, 23, 59, 59)?;
        return Some((start, end));
    }
    if bytes.len() < 10 || (bytes[7] != b'-' && bytes[7] != b'/') {
        return None;
    }
    if !bytes[8..10].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let day: u32 = s[8..10].parse().ok()?;
    if s.len() == 10 {
        let start = civil_to_epoch(year, month, day, 0, 0, 0)?;
        let end = civil_to_epoch(year, month, day, 23, 59, 59)?;
        return Some((start, end));
    }
    if bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ' {
        return None;
    }
    let time_part = &s[11..];
    let (hour, min, sec, tz_offset) = parse_iso_time_and_tz(time_part)?;
    let epoch = civil_to_epoch(year, month, day, hour, min, sec)? - tz_offset;
    Some((epoch, epoch))
}

fn parse_iso_time_and_tz(s: &str) -> Option<(u32, u32, u32, i64)> {
    let b = s.as_bytes();
    if b.len() < 5 || b[2] != b':' {
        return None;
    }
    let hour: u32 = s[0..2].parse().ok()?;
    let min: u32 = s[3..5].parse().ok()?;
    let mut idx = 5usize;
    let sec: u32 = if idx < b.len() && b[idx] == b':' {
        if idx + 3 > b.len() {
            return None;
        }
        let v = s[idx + 1..idx + 3].parse().ok()?;
        idx += 3;
        v
    } else {
        0
    };
    // Optional fractional seconds (.123 or ,123)
    if idx < b.len() && (b[idx] == b'.' || b[idx] == b',') {
        idx += 1;
        while idx < b.len() && b[idx].is_ascii_digit() {
            idx += 1;
        }
    }
    let tz = s[idx..].trim();
    let tz_offset: i64 = if tz.is_empty() || tz.eq_ignore_ascii_case("z") {
        0
    } else if tz.starts_with('+') || tz.starts_with('-') {
        let sign: i64 = if tz.starts_with('-') { -1 } else { 1 };
        let rest = &tz[1..];
        let (th, tm): (i64, i64) = if let Some((h, m)) = rest.split_once(':') {
            (h.parse().ok()?, m.parse().ok()?)
        } else if rest.len() == 4 {
            (rest[0..2].parse().ok()?, rest[2..4].parse().ok()?)
        } else if rest.len() == 2 {
            (rest.parse().ok()?, 0)
        } else {
            return None;
        };
        if th > 23 || tm > 59 {
            return None;
        }
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };
    Some((hour, min, sec, tz_offset))
}

/// Parse RFC 7231 IMF-fixdate (`Wed, 21 Oct 2015 07:28:00 GMT`), RFC 850, or asctime HTTP dates.
fn parse_http_date(s: &str) -> Option<i64> {
    let trimmed = s.trim();
    // IMF-fixdate: "Wed, 21 Oct 2015 07:28:00 GMT"
    // RFC 850:     "Sunday, 06-Nov-94 08:49:37 GMT"
    // asctime:     "Sun Nov  6 08:49:37 1994"
    let mut tokens = [""; 7];
    let mut count = 0usize;
    for tok in trimmed.split_whitespace() {
        if count >= 7 {
            return None;
        }
        tokens[count] = tok;
        count += 1;
    }
    if count == 6 && tokens[0].ends_with(',') {
        let day: u32 = tokens[1].parse().ok()?;
        let month = parse_month_abbr(tokens[2])?;
        let year: i64 = tokens[3].parse().ok()?;
        let (h, m, sec) = parse_hms(tokens[4])?;
        return civil_to_epoch(year, month, day, h, m, sec);
    }
    if count == 4 && tokens[0].ends_with(',') && tokens[1].contains('-') {
        let mut parts = tokens[1].split('-');
        let day: u32 = parts.next()?.parse().ok()?;
        let month = parse_month_abbr(parts.next()?)?;
        let raw_year: i64 = parts.next()?.parse().ok()?;
        let year = if raw_year < 100 {
            if raw_year >= 70 {
                1900 + raw_year
            } else {
                2000 + raw_year
            }
        } else {
            raw_year
        };
        let (h, m, sec) = parse_hms(tokens[2])?;
        return civil_to_epoch(year, month, day, h, m, sec);
    }
    if count == 5 {
        let month = parse_month_abbr(tokens[1])?;
        let day: u32 = tokens[2].parse().ok()?;
        let (h, m, sec) = parse_hms(tokens[3])?;
        let year: i64 = tokens[4].parse().ok()?;
        return civil_to_epoch(year, month, day, h, m, sec);
    }
    None
}

fn parse_hms(s: &str) -> Option<(u32, u32, u32)> {
    let mut parts = s.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let sec: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((h, m, sec))
}

#[inline]
fn parse_month_abbr(s: &str) -> Option<u32> {
    if s.eq_ignore_ascii_case("jan") || s.eq_ignore_ascii_case("january") {
        Some(1)
    } else if s.eq_ignore_ascii_case("feb") || s.eq_ignore_ascii_case("february") {
        Some(2)
    } else if s.eq_ignore_ascii_case("mar") || s.eq_ignore_ascii_case("march") {
        Some(3)
    } else if s.eq_ignore_ascii_case("apr") || s.eq_ignore_ascii_case("april") {
        Some(4)
    } else if s.eq_ignore_ascii_case("may") {
        Some(5)
    } else if s.eq_ignore_ascii_case("jun") || s.eq_ignore_ascii_case("june") {
        Some(6)
    } else if s.eq_ignore_ascii_case("jul") || s.eq_ignore_ascii_case("july") {
        Some(7)
    } else if s.eq_ignore_ascii_case("aug") || s.eq_ignore_ascii_case("august") {
        Some(8)
    } else if s.eq_ignore_ascii_case("sep")
        || s.eq_ignore_ascii_case("sept")
        || s.eq_ignore_ascii_case("september")
    {
        Some(9)
    } else if s.eq_ignore_ascii_case("oct") || s.eq_ignore_ascii_case("october") {
        Some(10)
    } else if s.eq_ignore_ascii_case("nov") || s.eq_ignore_ascii_case("november") {
        Some(11)
    } else if s.eq_ignore_ascii_case("dec") || s.eq_ignore_ascii_case("december") {
        Some(12)
    } else {
        None
    }
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if is_leap_year(year) { 29 } else { 28 }),
        _ => None,
    }
}

/// Howard Hinnant's civil-from-days / days-from-civil algorithm (exact UTC epoch seconds).
fn civil_to_epoch(year: i64, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> Option<i64> {
    let max_day = days_in_month(year, month)?;
    if day == 0 || day > max_day || hour > 23 || min > 59 || sec > 60 {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    let sec_clamped = sec.min(59) as i64;
    Some(days * SECS_PER_DAY + (hour as i64) * 3600 + (min as i64) * 60 + sec_clamped)
}

fn format_utc_date(epoch: i64) -> String {
    let days = epoch.div_euclid(SECS_PER_DAY);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_provider_query_with_site_exclude_and_filetype() {
        let args = ResearchFilterArgs {
            site: vec!["docs.rs".into(), "github.com".into()],
            exclude_site: vec!["spam.example".into()],
            filetype: Some(".PDF".into()),
            ..ResearchFilterArgs::default()
        };
        let resolved = ResolvedResearchFilters::resolve_at(&args, 1_780_000_000).unwrap();
        assert_eq!(
            resolved.build_provider_query("rust async"),
            "rust async (site:docs.rs OR site:github.com) -site:spam.example filetype:pdf"
        );
    }

    #[test]
    fn resolves_since_after_before_and_time_range_deterministically() {
        // 2026-06-15T12:00:00Z
        let now = civil_to_epoch(2026, 6, 15, 12, 0, 0).unwrap();
        let args = ResearchFilterArgs {
            since: Some("7d".into()),
            before: Some("2026-06-15".into()),
            ..ResearchFilterArgs::default()
        };
        let resolved = ResolvedResearchFilters::resolve_at(&args, now).unwrap();
        assert_eq!(resolved.time_range, Some("week"));
        assert_eq!(resolved.after_epoch, Some(now - 7 * SECS_PER_DAY));
        assert_eq!(
            resolved.before_epoch,
            Some(civil_to_epoch(2026, 6, 15, 23, 59, 59).unwrap())
        );

        // Inside range passes, outside range fails
        assert!(resolved
            .check_date(Some("2026-06-10T09:00:00Z"), None, None)
            .unwrap()
            .is_some());
        assert!(resolved.check_date(Some("2026-06-01"), None, None).is_err());
        assert!(resolved
            .check_date(None, None, Some("Mon, 01 Jun 2026 08:00:00 GMT"))
            .is_err());
        assert!(resolved
            .check_date(None, None, Some("Wed, 10 Jun 2026 08:00:00 GMT"))
            .unwrap()
            .is_some());
    }

    #[test]
    fn rejects_inverted_date_range() {
        let args = ResearchFilterArgs {
            after: Some("2026-06-20".into()),
            before: Some("2026-06-10".into()),
            ..ResearchFilterArgs::default()
        };
        let err = ResolvedResearchFilters::resolve_at(&args, 1_780_000_000).unwrap_err();
        assert!(err.contains("invalid date range"), "err={err}");
    }

    #[test]
    fn site_and_exclude_site_match_exact_and_subdomains() {
        let args = ResearchFilterArgs {
            site: vec!["example.org".into()],
            exclude_site: vec!["blog.example.org".into()],
            ..ResearchFilterArgs::default()
        };
        let resolved = ResolvedResearchFilters::resolve_at(&args, 1_780_000_000).unwrap();
        assert!(resolved.check_site("https://example.org/spec").is_ok());
        assert!(resolved.check_site("https://docs.example.org/spec").is_ok());
        assert!(resolved
            .check_site("https://blog.example.org/post")
            .is_err());
        assert!(resolved.check_site("https://notexample.org/spec").is_err());
    }

    #[test]
    fn filetype_checks_pdf_magic_content_type_and_extension() {
        let args = ResearchFilterArgs {
            filetype: Some("pdf".into()),
            ..ResearchFilterArgs::default()
        };
        let resolved = ResolvedResearchFilters::resolve_at(&args, 1_780_000_000).unwrap();
        assert!(resolved
            .check_filetype("https://example.org/paper", Some("application/pdf"), true)
            .is_ok());
        assert!(resolved
            .check_filetype(
                "https://example.org/article.html",
                Some("text/html; charset=utf-8"),
                false
            )
            .is_err());
    }

    #[test]
    fn select_multilang_urls_round_robins_dedups_and_enforces_per_lang_host_diversity() {
        let buckets = vec![
            (
                "ja".to_string(),
                vec![
                    "https://ja.example.com/1".to_string(),
                    "https://ja.example.com/2".to_string(),
                    "https://ja.example.com/3".to_string(),
                    "https://shared.example.com/common?utm_source=x".to_string(),
                ],
            ),
            (
                "en".to_string(),
                vec![
                    "https://en.example.com/1".to_string(),
                    "https://shared.example.com/common".to_string(),
                    "https://en2.example.com/2".to_string(),
                ],
            ),
        ];
        let selected = select_multilang_urls(buckets, 5, 2);
        assert_eq!(selected.len(), 5);
        // Round-robin: ja/1, en/1, ja/2, shared (deduped from en), ...
        assert_eq!(
            selected[0],
            ("https://ja.example.com/1".into(), Some("ja".into()))
        );
        assert_eq!(
            selected[1],
            ("https://en.example.com/1".into(), Some("en".into()))
        );
        assert_eq!(
            selected[2],
            ("https://ja.example.com/2".into(), Some("ja".into()))
        );
        // shared.example.com appears only once across both languages
        let shared_count = selected
            .iter()
            .filter(|(u, _)| u.starts_with("https://shared.example.com/common"))
            .count();
        assert_eq!(shared_count, 1);
    }

    #[test]
    fn annotates_markdown_and_jsonl_with_lang_tag() {
        let md = "# Title\nSource: https://example.com/a (HTTP 200) [primary]\n\nBody text.\n";
        let tagged = annotate_markdown_lang(md, "en");
        assert!(
            tagged.contains("Source: https://example.com/a (HTTP 200) [primary] [lang: en]\n"),
            "tagged={tagged}"
        );

        let jsonl = "{\"index\":1,\"text\":\"hello\"}\n";
        let tagged_jsonl = annotate_jsonl_lang(jsonl, "ja").unwrap();
        let v: Value = serde_json::from_str(tagged_jsonl.trim()).unwrap();
        assert_eq!(v["lang"], "ja");
    }

    #[test]
    fn parses_http_dates_and_iso_with_tz_offsets() {
        let imf = parse_metadata_timestamp("Wed, 21 Oct 2015 07:28:00 GMT").unwrap();
        assert_eq!(imf.0, civil_to_epoch(2015, 10, 21, 7, 28, 0).unwrap());

        let rfc850 = parse_metadata_timestamp("Sunday, 06-Nov-94 08:49:37 GMT").unwrap();
        assert_eq!(rfc850.0, civil_to_epoch(1994, 11, 6, 8, 49, 37).unwrap());

        let asctime = parse_metadata_timestamp("Sun Nov  6 08:49:37 1994").unwrap();
        assert_eq!(asctime.0, civil_to_epoch(1994, 11, 6, 8, 49, 37).unwrap());

        // 2026-05-10T09:00:00+09:00 == 2026-05-10T00:00:00Z
        let jst = parse_metadata_timestamp("2026-05-10T09:00:00+09:00").unwrap();
        assert_eq!(jst.0, civil_to_epoch(2026, 5, 10, 0, 0, 0).unwrap());
    }
}
