//! Source credibility tier classification and 1-hop primary source link extraction (#286).
//!
//! Produces lightweight, deterministic metadata (`SourceTier` + short signal tags)
//! so AI agents can judge source authority and provenance without heavy token overhead,
//! and extracts candidate primary-source links (PDFs, official docs, papers, specs,
//! government statistics, releases) from secondary articles.

use std::collections::HashSet;
use std::fmt;

use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_dom::Dom;
use serde::{Deserialize, Serialize};
use url::Url;

use crate::sanitize::{has_excluded_ancestor, normalize, visible_text, Exclusions};

/// Coarse source authority tier inferred from domain attributes and page structure.
/// Intended as an advisory signal for AI agents rather than an absolute ranking.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SourceTier {
    Primary,
    Academic,
    Official,
    Secondary,
    Aggregator,
}

impl SourceTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Academic => "academic",
            Self::Official => "official",
            Self::Secondary => "secondary",
            Self::Aggregator => "aggregator",
        }
    }

    /// Returns `true` for primary-like sources (`primary`, `academic`, `official`).
    pub fn is_primary_like(self) -> bool {
        matches!(self, Self::Primary | Self::Academic | Self::Official)
    }

    /// Sort priority for primary-first output (lower is higher priority).
    pub fn priority_rank(self) -> u8 {
        match self {
            Self::Primary => 0,
            Self::Academic => 1,
            Self::Official => 2,
            Self::Secondary => 3,
            Self::Aggregator => 4,
        }
    }
}

impl fmt::Display for SourceTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Source tier classification paired with concise evidence tags.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SourceSignal {
    pub tier: SourceTier,
    pub signals: Vec<String>,
}

impl SourceSignal {
    /// Format a compact, low-token Markdown header tag such as
    /// `[tier: academic | pdf, doi]` or `[tier: secondary]`.
    pub fn format_md_tag(&self) -> String {
        format_md_tier_tag(self.tier, &self.signals)
    }
}

/// Format a compact Markdown tier tag from a tier and signal list.
pub fn format_md_tier_tag(tier: SourceTier, signals: &[String]) -> String {
    if signals.is_empty() {
        format!("[tier: {}]", tier.as_str())
    } else {
        let shown: Vec<&str> = signals.iter().take(4).map(String::as_str).collect();
        format!("[tier: {} | {}]", tier.as_str(), shown.join(", "))
    }
}

/// Inputs for full source classification combining URL, metadata, and page structure.
#[derive(Clone, Debug, Default)]
pub struct SourceClassificationInput<'a> {
    pub url: &'a str,
    pub title: Option<&'a str>,
    pub author: Option<&'a str>,
    pub published_at: Option<&'a str>,
    pub modified_at: Option<&'a str>,
    pub text: &'a str,
    pub headings: &'a [String],
    pub outbound_link_count: usize,
    pub primary_link_count: usize,
    pub is_pdf: bool,
}

/// A candidate primary-source link extracted from a secondary article's body.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrimaryLinkCandidate {
    pub url: String,
    pub anchor_text: String,
    pub tier: SourceTier,
    pub signals: Vec<String>,
    pub score: u32,
}

/// Lightweight URL-only source tier classification used both as the base of full
/// page classification and for scoring candidate 1-hop primary links.
pub fn classify_url_tier(raw_url: &str) -> (SourceTier, Vec<String>) {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return (SourceTier::Secondary, Vec::new());
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let bare_host = host.strip_prefix("www.").unwrap_or(&host);
    let path = parsed.path().to_ascii_lowercase();
    let query = parsed.query().unwrap_or_default().to_ascii_lowercase();

    let mut signals = Vec::new();
    let mut push_sig = |sig: &str| {
        if !signals.iter().any(|s| s == sig) {
            signals.push(sig.to_string());
        }
    };

    let is_pdf_url = path.ends_with(".pdf")
        || path.contains("/pdf/")
        || query.contains("format=pdf")
        || query.contains("type=pdf");
    if is_pdf_url {
        push_sig("pdf");
    }

    let is_doi = bare_host == "doi.org" || bare_host == "dx.doi.org" || contains_doi_pattern(&path);
    if is_doi {
        push_sig("doi");
    }

    let is_gov = is_gov_host(bare_host)
        || path.starts_with("/gov/")
        || path.contains("/statistics/")
        || path.contains("/whitepaper/");
    if is_gov {
        push_sig("gov");
    }

    let is_spec = is_spec_host(bare_host)
        || path.contains("/rfc/")
        || has_rfc_segment(&path)
        || path.contains("/spec/")
        || path.contains("/specs/")
        || path.contains("/specification/");
    if is_spec {
        push_sig("spec");
    }

    let is_release = is_release_url(bare_host, &path);
    if is_release {
        push_sig("release");
    }

    let is_academic = is_academic_host(bare_host)
        || path.contains("/paper/")
        || path.contains("/papers/")
        || path.contains("/preprint/")
        || (bare_host == "arxiv.org" && (path.starts_with("/abs/") || path.starts_with("/pdf/")));
    if is_academic {
        push_sig("academic_domain");
    }

    let is_official_docs = is_official_docs_url(bare_host, &path);
    if is_official_docs {
        push_sig("official_docs");
    }

    let is_repo = is_repo_host(bare_host);
    if is_repo && !is_release {
        push_sig("repo");
    }

    let is_aggregator = is_aggregator_host(bare_host);
    if is_aggregator {
        push_sig("aggregator_domain");
    }

    let is_secondary = is_secondary_host(bare_host);

    let tier = if is_gov || is_spec || is_release {
        SourceTier::Primary
    } else if is_academic || is_doi {
        SourceTier::Academic
    } else if is_pdf_url && !is_aggregator && !is_secondary {
        SourceTier::Primary
    } else if is_official_docs || is_repo {
        SourceTier::Official
    } else if is_aggregator {
        SourceTier::Aggregator
    } else {
        SourceTier::Secondary
    };

    (tier, signals)
}

/// Classify a fetched page using URL attributes, extracted metadata, and page structure.
pub fn classify_source(input: &SourceClassificationInput<'_>) -> SourceSignal {
    let (mut tier, mut signals) = classify_url_tier(input.url);
    let mut push_sig = |sig: &str| {
        if !signals.iter().any(|s| s == sig) {
            signals.push(sig.to_string());
        }
    };

    if input.is_pdf {
        push_sig("pdf");
    }

    let has_doi_in_body = contains_doi_pattern(input.text);
    if has_doi_in_body {
        push_sig("doi");
    }

    let paper_struct = has_paper_structure(input.headings, input.text);
    if paper_struct {
        push_sig("paper_structure");
    }

    // Promote secondary pages when strong document-level academic or primary evidence exists.
    if tier == SourceTier::Secondary {
        if paper_struct || (has_doi_in_body && input.is_pdf) {
            tier = SourceTier::Academic;
        } else if input.is_pdf {
            tier = SourceTier::Primary;
        }
    }

    if input.author.is_some_and(|a| !a.trim().is_empty()) {
        push_sig("author");
    }
    if input.published_at.is_some_and(|d| !d.trim().is_empty())
        || input.modified_at.is_some_and(|d| !d.trim().is_empty())
    {
        push_sig("dated");
    }
    if input.primary_link_count > 0 {
        push_sig("cites_primary");
    }

    let is_listicle = input.title.is_some_and(looks_like_seo_listicle)
        || input.headings.iter().any(|h| looks_like_seo_listicle(h));
    if is_listicle {
        push_sig("listicle_seo");
    }

    let text_chars = input.text.chars().filter(|c| !c.is_whitespace()).count();
    let high_link_density = input.outbound_link_count >= 15 && text_chars < 1500;
    if high_link_density {
        push_sig("high_link_density");
    }

    if tier == SourceTier::Secondary
        && ((is_listicle && (input.outbound_link_count >= 8 || input.author.is_none()))
            || high_link_density)
    {
        tier = SourceTier::Aggregator;
    }

    SourceSignal { tier, signals }
}

/// Count outbound links in non-chrome body regions and extract ranked 1-hop primary-source
/// link candidates from raw HTML.
pub fn extract_primary_links(html: &str, base_url: &str) -> (usize, Vec<PrimaryLinkCandidate>) {
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return (0, Vec::new());
    };
    extract_primary_links_from_dom(&dom, base_url)
}

/// DOM-level helper for counting outbound links and extracting primary-source candidates.
pub fn extract_primary_links_from_dom(
    dom: &Dom,
    base_url: &str,
) -> (usize, Vec<PrimaryLinkCandidate>) {
    let Ok(base) = Url::parse(base_url.trim()) else {
        return (0, Vec::new());
    };
    let excluded = Exclusions::new(dom);
    let base_host = base.host_str().unwrap_or_default().to_ascii_lowercase();
    let base_canon = strip_fragment_and_slash(&base);

    let mut outbound_count = 0usize;
    let mut seen_outbound = HashSet::new();
    let mut best_by_url: Vec<(String, PrimaryLinkCandidate)> = Vec::new();

    for id in dom.descendants_or_self(dom.root) {
        let node = dom.node(id);
        if node.tag != "a" || has_excluded_ancestor(dom, &excluded, id, dom.root) {
            continue;
        }
        let Some(raw_href) = dom.attr(id, "href") else {
            continue;
        };
        let href = raw_href.trim();
        if href.is_empty()
            || href.starts_with('#')
            || href.starts_with("javascript:")
            || href.starts_with("mailto:")
            || href.starts_with("tel:")
        {
            continue;
        }
        let Ok(mut resolved) = base.join(href) else {
            continue;
        };
        if !matches!(resolved.scheme(), "http" | "https") {
            continue;
        }
        resolved.set_fragment(None);
        let canon = strip_fragment_and_slash(&resolved);
        if canon == base_canon {
            continue;
        }
        if is_ignored_link(&resolved) {
            continue;
        }

        let link_host = resolved.host_str().unwrap_or_default().to_ascii_lowercase();
        if link_host != base_host && seen_outbound.insert(canon.clone()) {
            outbound_count += 1;
        }

        let (tier, signals) = classify_url_tier(resolved.as_str());
        if !tier.is_primary_like() {
            continue;
        }

        let anchor_text = normalize(&visible_text(dom, &excluded, id));
        let mut score: u32 = match tier {
            SourceTier::Primary => 60,
            SourceTier::Academic => 55,
            SourceTier::Official => 45,
            SourceTier::Secondary | SourceTier::Aggregator => 0,
        };
        for sig in &signals {
            score += match sig.as_str() {
                "pdf" => 20,
                "doi" => 20,
                "gov" => 20,
                "spec" => 18,
                "release" => 15,
                "academic_domain" => 15,
                "official_docs" => 12,
                "repo" => 8,
                _ => 0,
            };
        }
        if link_host != base_host {
            score += 10;
        }
        if anchor_hints_primary(&anchor_text) {
            score += 15;
        }

        let candidate = PrimaryLinkCandidate {
            url: resolved.to_string(),
            anchor_text,
            tier,
            signals,
            score,
        };

        if let Some((_, existing)) = best_by_url.iter_mut().find(|(k, _)| k == &canon) {
            if candidate.score > existing.score {
                *existing = candidate;
            }
        } else {
            best_by_url.push((canon, candidate));
        }
    }

    let mut candidates: Vec<PrimaryLinkCandidate> =
        best_by_url.into_iter().map(|(_, c)| c).collect();
    // Deterministic descending score sort (stable order for ties).
    candidates.sort_by_key(|a| std::cmp::Reverse(a.score));
    (outbound_count, candidates)
}

fn strip_fragment_and_slash(url: &Url) -> String {
    let mut u = url.clone();
    u.set_fragment(None);
    u.to_string().trim_end_matches('/').to_string()
}

fn is_ignored_link(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let bare = host.strip_prefix("www.").unwrap_or(&host);
    let path = url.path().to_ascii_lowercase();

    const ASSET_EXTS: &[&str] = &[
        ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".css", ".js", ".woff", ".woff2",
        ".ttf", ".eot", ".mp4", ".mp3", ".zip", ".tar.gz",
    ];
    if ASSET_EXTS.iter().any(|ext| path.ends_with(ext)) {
        return true;
    }

    // Social share / login intents.
    if (bare == "twitter.com" || bare == "x.com") && path.starts_with("/intent/") {
        return true;
    }
    if bare == "facebook.com" && path.starts_with("/sharer") {
        return true;
    }
    if bare == "linkedin.com" && path.starts_with("/share") {
        return true;
    }
    if matches!(
        path.as_str(),
        "/login" | "/signin" | "/signup" | "/register" | "/privacy" | "/terms"
    ) {
        return true;
    }
    false
}

fn anchor_hints_primary(anchor: &str) -> bool {
    let low = anchor.to_ascii_lowercase();
    const EN_HINTS: &[&str] = &[
        "pdf",
        "paper",
        "official",
        "documentation",
        "docs",
        "spec",
        "specification",
        "release",
        "source",
        "original",
        "report",
        "whitepaper",
        "preprint",
        "doi",
        "github",
    ];
    const JA_HINTS: &[&str] = &[
        "一次",
        "公式",
        "論文",
        "仕様",
        "白書",
        "統計",
        "原典",
        "リリース",
        "ドキュメント",
    ];
    EN_HINTS.iter().any(|h| low.contains(h)) || JA_HINTS.iter().any(|h| anchor.contains(h))
}

fn is_gov_host(bare_host: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        ".gov",
        ".go.jp",
        ".gov.uk",
        ".gov.au",
        ".gov.ca",
        ".gouv.fr",
        ".gc.ca",
        ".europa.eu",
        ".mil",
    ];
    const EXACT: &[&str] = &[
        "who.int",
        "oecd.org",
        "worldbank.org",
        "imf.org",
        "un.org",
        "e-stat.go.jp",
        "ndl.go.jp",
        "boj.or.jp",
    ];
    EXACT.contains(&bare_host) || SUFFIXES.iter().any(|s| bare_host.ends_with(s))
}

fn is_spec_host(bare_host: &str) -> bool {
    const EXACT_OR_SUB: &[&str] = &[
        "rfc-editor.org",
        "datatracker.ietf.org",
        "ietf.org",
        "w3.org",
        "whatwg.org",
        "tc39.es",
        "iso.org",
        "unicode.org",
        "ecma-international.org",
        "standards.ieee.org",
    ];
    EXACT_OR_SUB
        .iter()
        .any(|d| bare_host == *d || bare_host.ends_with(&format!(".{d}")))
}

fn has_rfc_segment(path: &str) -> bool {
    path.split('/').any(|seg| {
        seg.strip_prefix("rfc").is_some_and(|rest| {
            let digits = rest.split('.').next().unwrap_or("");
            !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
        })
    })
}

fn is_release_url(bare_host: &str, path: &str) -> bool {
    if (bare_host == "github.com" || bare_host == "gitlab.com")
        && (path.contains("/releases") || path.contains("/tags/"))
    {
        return true;
    }
    path.contains("/releases/")
        || path.ends_with("/releases")
        || path.contains("/release-notes")
        || path.contains("/changelog")
}

fn is_academic_host(bare_host: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        ".edu", ".ac.jp", ".ac.uk", ".edu.au", ".edu.cn", ".ac.kr", ".edu.sg",
    ];
    const DOMAINS: &[&str] = &[
        "arxiv.org",
        "biorxiv.org",
        "medrxiv.org",
        "pubmed.ncbi.nlm.nih.gov",
        "ncbi.nlm.nih.gov",
        "pmc.ncbi.nlm.nih.gov",
        "semanticscholar.org",
        "openreview.net",
        "aclanthology.org",
        "aclweb.org",
        "ieeexplore.ieee.org",
        "dl.acm.org",
        "nature.com",
        "science.org",
        "springer.com",
        "sciencedirect.com",
        "wiley.com",
        "tandfonline.com",
        "jstor.org",
        "jstage.jst.go.jp",
        "cir.nii.ac.jp",
        "ci.nii.ac.jp",
        "ssrn.com",
        "osf.io",
        "zenodo.org",
        "hal.science",
        "proceedings.mlr.press",
        "papers.nips.cc",
        "neurips.cc",
    ];
    SUFFIXES.iter().any(|s| bare_host.ends_with(s))
        || DOMAINS
            .iter()
            .any(|d| bare_host == *d || bare_host.ends_with(&format!(".{d}")))
}

fn is_official_docs_url(bare_host: &str, path: &str) -> bool {
    const HOST_PREFIXES: &[&str] = &[
        "docs.",
        "doc.",
        "developer.",
        "developers.",
        "api.",
        "reference.",
        "manual.",
        "learn.",
    ];
    if HOST_PREFIXES.iter().any(|p| bare_host.starts_with(p)) {
        return true;
    }
    const OFFICIAL_DOMAINS: &[&str] = &[
        "rust-lang.org",
        "python.org",
        "go.dev",
        "nodejs.org",
        "typescriptlang.org",
        "react.dev",
        "kubernetes.io",
        "docker.com",
        "postgresql.org",
        "sqlite.org",
        "kernel.org",
        "cloud.google.com",
        "aws.amazon.com",
        "openai.com",
        "anthropic.com",
        "deepmind.google",
    ];
    if OFFICIAL_DOMAINS
        .iter()
        .any(|d| bare_host == *d || bare_host.ends_with(&format!(".{d}")))
    {
        return true;
    }
    const DOC_PATHS: &[&str] = &[
        "/docs/",
        "/documentation/",
        "/reference/",
        "/manual/",
        "/api-reference/",
        "/official/",
    ];
    DOC_PATHS.iter().any(|p| path.contains(p))
}

fn is_repo_host(bare_host: &str) -> bool {
    const REPO_DOMAINS: &[&str] = &[
        "github.com",
        "gitlab.com",
        "codeberg.org",
        "bitbucket.org",
        "crates.io",
        "pypi.org",
        "npmjs.com",
        "pkg.go.dev",
    ];
    REPO_DOMAINS.contains(&bare_host)
}

fn is_aggregator_host(bare_host: &str) -> bool {
    const AGGREGATORS: &[&str] = &[
        "news.ycombinator.com",
        "reddit.com",
        "old.reddit.com",
        "lobste.rs",
        "togetter.com",
        "posfie.com",
        "b.hatena.ne.jp",
        "getpocket.com",
        "flipboard.com",
        "feedly.com",
        "news.google.com",
        "smartnews.com",
        "gunosy.com",
    ];
    AGGREGATORS
        .iter()
        .any(|d| bare_host == *d || bare_host.ends_with(&format!(".{d}")))
        || bare_host.starts_with("matome.")
}

fn is_secondary_host(bare_host: &str) -> bool {
    const SECONDARY: &[&str] = &[
        "wikipedia.org",
        "qiita.com",
        "zenn.dev",
        "medium.com",
        "dev.to",
        "note.com",
        "substack.com",
        "stackoverflow.com",
        "stackexchange.com",
        "hatenablog.com",
        "hatenablog.jp",
        "hatenadiary.jp",
        "ameblo.jp",
        "blogger.com",
        "wordpress.com",
        "techcrunch.com",
        "theverge.com",
        "wired.com",
        "arstechnica.com",
        "itmedia.co.jp",
        "gigazine.net",
        "publickey1.jp",
        "gihyo.jp",
    ];
    SECONDARY
        .iter()
        .any(|d| bare_host == *d || bare_host.ends_with(&format!(".{d}")))
}

/// Detect a standard DOI pattern (`10.<4-9 digits>/<non-whitespace suffix>`).
pub fn contains_doi_pattern(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 7 < bytes.len() {
        if bytes[i] == b'1'
            && bytes[i + 1] == b'0'
            && bytes[i + 2] == b'.'
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 3;
            let mut digits = 0usize;
            while j < bytes.len() && bytes[j].is_ascii_digit() && digits < 9 {
                j += 1;
                digits += 1;
            }
            if digits >= 4
                && j + 1 < bytes.len()
                && bytes[j] == b'/'
                && !bytes[j + 1].is_ascii_whitespace()
                && bytes[j + 1] != b'"'
                && bytes[j + 1] != b'\''
            {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn has_paper_structure(headings: &[String], text: &str) -> bool {
    let combined_headings: String = headings
        .iter()
        .map(|h| h.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    let head_sample: String = text
        .chars()
        .take(4000)
        .collect::<String>()
        .to_ascii_lowercase();
    let has_abstract = combined_headings.contains("abstract")
        || head_sample.contains("abstract")
        || headings
            .iter()
            .any(|h| h.contains("要旨") || h.contains("抄録"))
        || text.contains("要旨");

    if !has_abstract {
        return false;
    }

    let markers = [
        "references",
        "bibliography",
        "methodology",
        "methods",
        "introduction",
        "conclusion",
        "related work",
        "experiments",
    ];
    let ja_markers = ["参考文献", "はじめに", "結論", "実験", "手法"];
    let en_hits = markers
        .iter()
        .filter(|&&m| combined_headings.contains(m) || text.to_ascii_lowercase().contains(m))
        .count();
    let ja_hits = ja_markers
        .iter()
        .filter(|&&m| headings.iter().any(|h| h.contains(m)) || text.contains(m))
        .count();
    en_hits + ja_hits >= 2
}

fn looks_like_seo_listicle(title: &str) -> bool {
    let low = title.to_ascii_lowercase();
    const EN_PATTERNS: &[&str] = &[
        "top 5 ",
        "top 10 ",
        "top 15 ",
        "top 20 ",
        "best ",
        "roundup",
        "weekly digest",
        "curated list",
    ];
    const JA_PATTERNS: &[&str] = &[
        "まとめ",
        "おすすめ",
        "徹底比較",
        "ランキング",
        "選！",
        "選まとめ",
        "選を",
        "選【",
    ];
    if EN_PATTERNS.iter().any(|p| low.contains(p)) {
        return true;
    }
    if JA_PATTERNS.iter().any(|p| title.contains(p)) {
        return true;
    }
    // Pattern like "10選" or "5選"
    let chars: Vec<char> = title.chars().collect();
    for w in chars.windows(2) {
        if w[0].is_ascii_digit() && w[1] == '選' {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_government_spec_and_release_urls_as_primary() {
        let (tier, sigs) = classify_url_tier("https://www.e-stat.go.jp/stat-search/files");
        assert_eq!(tier, SourceTier::Primary);
        assert!(sigs.contains(&"gov".to_string()));

        let (tier, sigs) = classify_url_tier("https://datatracker.ietf.org/doc/html/rfc9114");
        assert_eq!(tier, SourceTier::Primary);
        assert!(sigs.contains(&"spec".to_string()));

        let (tier, sigs) =
            classify_url_tier("https://github.com/iiinno/RustScrapling/releases/tag/v0.1.4");
        assert_eq!(tier, SourceTier::Primary);
        assert!(sigs.contains(&"release".to_string()));
    }

    #[test]
    fn classifies_academic_and_official_docs_and_formats_md_tag() {
        let sig = classify_source(&SourceClassificationInput {
            url: "https://arxiv.org/pdf/2401.12345.pdf",
            title: Some("A Study on Web Extraction"),
            author: Some("Jane Doe"),
            published_at: Some("2024-01-15"),
            text: "Abstract. We propose a method. DOI: 10.1145/3589334.3645123. Introduction and References.",
            headings: &[
                "Abstract".into(),
                "Introduction".into(),
                "References".into(),
            ],
            is_pdf: true,
            ..Default::default()
        });
        assert_eq!(sig.tier, SourceTier::Academic);
        assert!(sig.signals.contains(&"pdf".to_string()));
        assert!(sig.signals.contains(&"doi".to_string()));
        assert!(sig.signals.contains(&"academic_domain".to_string()));
        let md = sig.format_md_tag();
        assert!(md.starts_with("[tier: academic | "), "{md}");
        assert!(md.contains("pdf"), "{md}");
        assert!(md.contains("doi"), "{md}");

        let (tier, sigs) = classify_url_tier("https://doc.rust-lang.org/book/ch04-01.html");
        assert_eq!(tier, SourceTier::Official);
        assert!(sigs.contains(&"official_docs".to_string()));
    }

    #[test]
    fn classifies_secondary_blog_and_seo_aggregator() {
        let blog = classify_source(&SourceClassificationInput {
            url: "https://zenn.dev/alice/articles/rust-tips",
            title: Some("Rust の非同期処理の仕組みを解説"),
            author: Some("Alice"),
            published_at: Some("2026-05-01"),
            text: &"Rust の tokio ランタイムの動作を丁寧に解説します。".repeat(20),
            ..Default::default()
        });
        assert_eq!(blog.tier, SourceTier::Secondary);
        assert!(blog.signals.contains(&"author".to_string()));
        assert!(blog.signals.contains(&"dated".to_string()));

        let seo = classify_source(&SourceClassificationInput {
            url: "https://example-blog.test/posts/best-tools",
            title: Some("おすすめスクレイピングツール10選まとめ"),
            author: None,
            text: &"最新ツールを比較します。".repeat(10),
            outbound_link_count: 12,
            ..Default::default()
        });
        assert_eq!(seo.tier, SourceTier::Aggregator);
        assert!(seo.signals.contains(&"listicle_seo".to_string()));

        let (hn_tier, _) = classify_url_tier("https://news.ycombinator.com/item?id=12345");
        assert_eq!(hn_tier, SourceTier::Aggregator);
    }

    #[test]
    fn extracts_ranked_primary_links_ignoring_nav_and_assets() {
        let html = r#"
        <html><body>
          <header><nav><a href="https://docs.example.org/nav-doc">Nav Doc</a></nav></header>
          <article>
            <p>See the <a href="https://arxiv.org/pdf/2401.00001.pdf">original paper PDF</a>
               and <a href="https://github.com/org/repo/releases/tag/v1.0">official release</a>
               as well as <a href="https://other-blog.test/post">another blog</a>
               and <a href="/images/diagram.png">diagram</a>.</p>
          </article>
        </body></html>"#;
        let (outbound, candidates) =
            extract_primary_links(html, "https://blog.example.test/summary");
        assert_eq!(outbound, 3);
        assert_eq!(candidates.len(), 2, "{candidates:?}");
        assert_eq!(candidates[0].url, "https://arxiv.org/pdf/2401.00001.pdf");
        assert_eq!(candidates[0].tier, SourceTier::Academic);
        assert_eq!(
            candidates[1].url,
            "https://github.com/org/repo/releases/tag/v1.0"
        );
        assert_eq!(candidates[1].tier, SourceTier::Primary);
    }
}
