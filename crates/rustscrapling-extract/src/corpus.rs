//! 3-Layer Progressive Corpus Compression for AI-agent research workflows.
//!
//! Designed for maximum token efficiency while preserving 100% verbatim primary
//! evidence (zero LLM summarization or hallucination):
//! - **L0 Map (`CorpusMap`, ~2 KB)**: Domain diversity breakdown, primary-source
//!   tier classification (`Academic`/`OfficialDocs`/`CodeRepo`/`Community`/`News`/`Other`),
//!   corpus key term frequency, and compact document index with section counts.
//! - **L1 Evidence Cards (`Vec<EvidenceCard>`, configurable token/char budget)**:
//!   BM25-scored, 64-bit SimHash-deduped **verbatim** paragraphs & Markdown tables
//!   anchored to `(doc_id, url, section_idx, heading)`.
//! - **L2 Drill-Down (`read_section(doc, section_idx)`)**: O(1) section-level
//!   verbatim retrieval so AI agents pull full text only for exact sections needed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::outline::{estimate_tokens, parse_markdown_sections, parse_query_terms};
use crate::ExtractedPage;

/// Target compact byte budget for the rendered L0 CorpusMap (~2 KB).
pub const DEFAULT_L0_MAX_BYTES: usize = 2_048;
/// Default token budget for L1 Evidence Cards.
pub const DEFAULT_L1_MAX_TOKENS: usize = 2_400;
/// Default SimHash Hamming distance threshold for near-duplicate suppression.
pub const DEFAULT_SIMHASH_HAMMING_THRESHOLD: u32 = 3;
/// Default maximum evidence cards selected from any single document before overflow.
pub const DEFAULT_MAX_CARDS_PER_DOC: usize = 4;

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

/// Primary-source authority tier for corpus mapping and evidence weighting.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PrimarySourceTier {
    Academic,
    OfficialDocs,
    CodeRepo,
    News,
    Community,
    Other,
}

impl PrimarySourceTier {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Academic => "academic",
            Self::OfficialDocs => "official_docs",
            Self::CodeRepo => "code_repo",
            Self::News => "news",
            Self::Community => "community",
            Self::Other => "other",
        }
    }

    /// Multiplicative authority boost applied to L1 evidence scoring.
    #[inline]
    pub fn authority_multiplier(self) -> f64 {
        match self {
            Self::Academic => 1.35,
            Self::OfficialDocs => 1.30,
            Self::CodeRepo => 1.20,
            Self::News => 1.05,
            Self::Community => 0.95,
            Self::Other => 0.90,
        }
    }

    /// Returns `true` for primary-authority tiers (`Academic`, `OfficialDocs`, `CodeRepo`).
    #[inline]
    pub fn is_primary(self) -> bool {
        matches!(self, Self::Academic | Self::OfficialDocs | Self::CodeRepo)
    }
}

impl fmt::Display for PrimarySourceTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Extract bare lowercase domain (without leading `www.`) from a URL.
pub fn extract_bare_domain(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    if let Ok(parsed) = Url::parse(trimmed) {
        if let Some(host) = parsed.host_str() {
            let lower = host.to_ascii_lowercase();
            return lower.strip_prefix("www.").unwrap_or(&lower).to_owned();
        }
    }
    "unknown".to_owned()
}

/// Deterministically classify a URL (and optional title/text hints) into a
/// [`PrimarySourceTier`].
pub fn classify_primary_source_tier(
    raw_url: &str,
    title: Option<&str>,
    text_sample: Option<&str>,
) -> PrimarySourceTier {
    let Ok(parsed) = Url::parse(raw_url.trim()) else {
        return PrimarySourceTier::Other;
    };
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let bare = host.strip_prefix("www.").unwrap_or(&host);
    let path = parsed.path().to_ascii_lowercase();

    if is_academic_source(bare, &path) {
        return PrimarySourceTier::Academic;
    }
    if is_code_repo_source(bare) {
        return PrimarySourceTier::CodeRepo;
    }
    if is_official_docs_source(bare, &path) {
        return PrimarySourceTier::OfficialDocs;
    }
    if is_community_source(bare) {
        return PrimarySourceTier::Community;
    }
    if is_news_source(bare, &path) {
        return PrimarySourceTier::News;
    }

    // Content-level academic promotion when DOI or paper structure is present.
    if let Some(sample) = text_sample {
        if crate::source_tier::contains_doi_pattern(sample) {
            return PrimarySourceTier::Academic;
        }
    }
    if let Some(t) = title {
        let low = t.to_ascii_lowercase();
        if low.contains("arxiv:") || low.contains("preprint") {
            return PrimarySourceTier::Academic;
        }
    }

    PrimarySourceTier::Other
}

fn host_matches(bare: &str, domain: &str) -> bool {
    bare == domain
        || (bare.len() > domain.len()
            && bare.as_bytes()[bare.len() - domain.len() - 1] == b'.'
            && bare.ends_with(domain))
}

fn is_academic_source(bare: &str, path: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        ".edu", ".ac.jp", ".ac.uk", ".edu.au", ".edu.cn", ".ac.kr", ".edu.sg",
    ];
    const DOMAINS: &[&str] = &[
        "arxiv.org",
        "biorxiv.org",
        "medrxiv.org",
        "doi.org",
        "dx.doi.org",
        "openalex.org",
        "crossref.org",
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
        "ssrn.com",
        "osf.io",
        "zenodo.org",
        "hal.science",
        "proceedings.mlr.press",
        "papers.nips.cc",
        "neurips.cc",
        "scholar.google.com",
    ];
    SUFFIXES.iter().any(|s| bare.ends_with(s))
        || DOMAINS.iter().any(|d| host_matches(bare, d))
        || path.contains("/paper/")
        || path.contains("/papers/")
        || path.contains("/preprint/")
        || crate::source_tier::contains_doi_pattern(path)
}

fn is_code_repo_source(bare: &str) -> bool {
    const REPO_DOMAINS: &[&str] = &[
        "github.com",
        "raw.githubusercontent.com",
        "gist.github.com",
        "gitlab.com",
        "codeberg.org",
        "bitbucket.org",
        "crates.io",
        "pypi.org",
        "npmjs.com",
        "pkg.go.dev",
        "huggingface.co",
        "sr.ht",
    ];
    REPO_DOMAINS.iter().any(|d| host_matches(bare, d))
}

fn is_official_docs_source(bare: &str, path: &str) -> bool {
    const GOV_SUFFIXES: &[&str] = &[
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
    if GOV_SUFFIXES.iter().any(|s| bare.ends_with(s)) {
        return true;
    }
    const DOC_PREFIXES: &[&str] = &[
        "docs.",
        "doc.",
        "developer.",
        "developers.",
        "api.",
        "reference.",
        "manual.",
        "learn.",
        "spec.",
        "specs.",
    ];
    if DOC_PREFIXES.iter().any(|p| bare.starts_with(p)) {
        return true;
    }
    const OFFICIAL_DOMAINS: &[&str] = &[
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
        "who.int",
        "oecd.org",
        "worldbank.org",
        "imf.org",
        "un.org",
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
    if OFFICIAL_DOMAINS.iter().any(|d| host_matches(bare, d)) {
        return true;
    }
    const DOC_PATHS: &[&str] = &[
        "/docs/",
        "/documentation/",
        "/reference/",
        "/manual/",
        "/api-reference/",
        "/rfc/",
        "/spec/",
        "/specs/",
        "/specification/",
    ];
    DOC_PATHS.iter().any(|p| path.contains(p))
}

fn is_community_source(bare: &str) -> bool {
    const COMMUNITY_DOMAINS: &[&str] = &[
        "news.ycombinator.com",
        "reddit.com",
        "old.reddit.com",
        "lobste.rs",
        "stackoverflow.com",
        "stackexchange.com",
        "superuser.com",
        "serverfault.com",
        "qiita.com",
        "zenn.dev",
        "dev.to",
        "medium.com",
        "substack.com",
        "note.com",
        "hatenablog.com",
        "hatenablog.jp",
        "b.hatena.ne.jp",
        "togetter.com",
        "quora.com",
    ];
    COMMUNITY_DOMAINS.iter().any(|d| host_matches(bare, d))
        || bare.starts_with("forum.")
        || bare.starts_with("forums.")
        || bare.starts_with("discuss.")
        || bare.starts_with("community.")
}

fn is_news_source(bare: &str, path: &str) -> bool {
    const NEWS_DOMAINS: &[&str] = &[
        "reuters.com",
        "apnews.com",
        "bloomberg.com",
        "ft.com",
        "wsj.com",
        "nytimes.com",
        "washingtonpost.com",
        "bbc.com",
        "bbc.co.uk",
        "theguardian.com",
        "economist.com",
        "cnbc.com",
        "cnn.com",
        "forbes.com",
        "nikkei.com",
        "nhk.or.jp",
        "asahi.com",
        "mainichi.jp",
        "yomiuri.co.jp",
        "techcrunch.com",
        "theverge.com",
        "wired.com",
        "arstechnica.com",
        "itmedia.co.jp",
        "gigazine.net",
        "publickey1.jp",
        "gihyo.jp",
        "infoq.com",
        "theregister.com",
    ];
    NEWS_DOMAINS.iter().any(|d| host_matches(bare, d))
        || bare.starts_with("news.")
        || path.starts_with("/news/")
}

/// Pre-indexed verbatim section inside a [`CorpusDocument`] for O(1) L2 drill-down.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorpusSection {
    pub section_idx: usize,
    pub level: u8,
    pub id: String,
    pub heading: String,
    pub content: String,
    pub chars: usize,
    pub estimated_tokens: usize,
}

/// A parsed, section-indexed document ready for 3-layer progressive compression.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorpusDocument {
    pub doc_id: String,
    pub url: String,
    pub domain: String,
    pub title: String,
    pub tier: PrimarySourceTier,
    pub markdown: String,
    pub sections: Vec<CorpusSection>,
    pub raw_chars: usize,
    pub raw_tokens: usize,
}

impl CorpusDocument {
    /// Construct a section-indexed [`CorpusDocument`] from Markdown content.
    pub fn from_markdown(
        doc_id: impl Into<String>,
        url: impl Into<String>,
        title: impl Into<String>,
        markdown: impl Into<String>,
    ) -> Self {
        let doc_id = doc_id.into();
        let url = url.into();
        let title = title.into();
        let markdown = markdown.into();
        let domain = extract_bare_domain(&url);
        let sample = markdown
            .get(..markdown.len().min(4000))
            .unwrap_or(&markdown);
        let tier = classify_primary_source_tier(&url, Some(&title), Some(sample));
        let (raw_chars, raw_tokens) = count_chars_and_tokens(&markdown);

        let parsed_sections = parse_markdown_sections(&markdown);
        let sections = if parsed_sections.is_empty() {
            if markdown.trim().is_empty() {
                Vec::new()
            } else {
                vec![CorpusSection {
                    section_idx: 0,
                    level: 1,
                    id: "document".to_owned(),
                    heading: if title.trim().is_empty() {
                        domain.clone()
                    } else {
                        title.clone()
                    },
                    chars: raw_chars,
                    estimated_tokens: raw_tokens,
                    content: markdown.clone(),
                }]
            }
        } else {
            parsed_sections
                .into_iter()
                .enumerate()
                .map(|(section_idx, s)| CorpusSection {
                    section_idx,
                    level: s.level,
                    id: s.id,
                    heading: s.title,
                    chars: s.chars,
                    estimated_tokens: s.estimated_tokens,
                    content: s.content,
                })
                .collect()
        };

        Self {
            doc_id,
            url,
            domain,
            title,
            tier,
            markdown,
            sections,
            raw_chars,
            raw_tokens,
        }
    }

    /// Construct a [`CorpusDocument`] directly from an [`ExtractedPage`].
    pub fn from_extracted_page(
        doc_id: impl Into<String>,
        url: impl Into<String>,
        page: &ExtractedPage,
    ) -> Self {
        let title = page
            .metadata
            .title
            .clone()
            .filter(|t| !t.trim().is_empty())
            .or_else(|| page.headings.first().cloned())
            .unwrap_or_default();
        let body = if !page.markdown.trim().is_empty() {
            page.markdown.clone()
        } else {
            page.text.clone()
        };
        Self::from_markdown(doc_id, url, title, body)
    }

    /// O(1) L2 drill-down into a specific section of this document.
    #[inline]
    pub fn read_section(&self, section_idx: usize) -> Option<&CorpusSection> {
        self.sections.get(section_idx)
    }
}

/// O(1) L2 Drill-Down: retrieve the exact verbatim [`CorpusSection`] by index.
#[inline]
pub fn read_section(doc: &CorpusDocument, section_idx: usize) -> Option<&CorpusSection> {
    doc.sections.get(section_idx)
}

/// In-memory O(1) lookup index over a corpus of documents for agent L2 drill-down.
#[derive(Clone, Debug)]
pub struct CorpusIndex {
    docs: Vec<CorpusDocument>,
    by_id: HashMap<String, usize>,
}

impl CorpusIndex {
    pub fn new(docs: Vec<CorpusDocument>) -> Self {
        let mut by_id = HashMap::with_capacity(docs.len());
        for (i, d) in docs.iter().enumerate() {
            by_id.insert(d.doc_id.clone(), i);
        }
        Self { docs, by_id }
    }

    #[inline]
    pub fn documents(&self) -> &[CorpusDocument] {
        &self.docs
    }

    /// O(1) lookup of a document by `doc_id`.
    #[inline]
    pub fn get_doc(&self, doc_id: &str) -> Option<&CorpusDocument> {
        self.by_id.get(doc_id).map(|&idx| &self.docs[idx])
    }

    /// O(1) L2 drill-down by `(doc_id, section_idx)`.
    #[inline]
    pub fn read_section(&self, doc_id: &str, section_idx: usize) -> Option<&CorpusSection> {
        self.get_doc(doc_id)?.sections.get(section_idx)
    }
}

/// Domain count entry inside the L0 [`CorpusMap`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DomainCount {
    pub domain: String,
    pub count: usize,
    pub tier: PrimarySourceTier,
}

/// Corpus key term frequency entry inside the L0 [`CorpusMap`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TermFrequency {
    pub term: String,
    pub doc_freq: usize,
    pub total_freq: usize,
}

/// Compact per-document index entry inside the L0 [`CorpusMap`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DocumentIndexEntry {
    pub doc_id: String,
    pub url: String,
    pub domain: String,
    pub title: String,
    pub tier: PrimarySourceTier,
    pub section_count: usize,
    pub raw_tokens: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub top_headings: Vec<String>,
}

/// L0 Map (~2 KB compact overview of an entire research corpus).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CorpusMap {
    pub total_documents: usize,
    pub total_sections: usize,
    pub raw_chars: usize,
    pub raw_tokens: usize,
    pub unique_domains: usize,
    pub domain_breakdown: Vec<DomainCount>,
    pub tier_breakdown: BTreeMap<PrimarySourceTier, usize>,
    pub key_terms: Vec<TermFrequency>,
    pub document_index: Vec<DocumentIndexEntry>,
}

impl CorpusMap {
    /// Render a compact L0 Markdown map guaranteed to stay within `max_bytes`
    /// (default ~2 KB = [`DEFAULT_L0_MAX_BYTES`]).
    pub fn to_compact_markdown(&self, max_bytes: usize) -> String {
        let budget = max_bytes.max(256);
        let mut out = String::with_capacity(budget.min(4096));

        let header = format!(
            "# L0 Corpus Map ({} docs, {} sections, {} domains, ~{} raw tok)\n",
            self.total_documents, self.total_sections, self.unique_domains, self.raw_tokens
        );
        out.push_str(&header);

        // Tier breakdown line.
        let tiers: Vec<String> = self
            .tier_breakdown
            .iter()
            .filter(|(_, &c)| c > 0)
            .map(|(t, c)| format!("{}:{c}", t.as_str()))
            .collect();
        if !tiers.is_empty() {
            let line = format!("Tiers: {}\n", tiers.join(" | "));
            if out.len() + line.len() <= budget {
                out.push_str(&line);
            }
        }

        // Top domains line.
        let top_domains: Vec<String> = self
            .domain_breakdown
            .iter()
            .take(8)
            .map(|d| format!("{}({})", d.domain, d.count))
            .collect();
        if !top_domains.is_empty() {
            let line = format!("Domains: {}\n", top_domains.join(", "));
            if out.len() + line.len() <= budget {
                out.push_str(&line);
            }
        }

        // Top key terms line.
        let terms: Vec<String> = self
            .key_terms
            .iter()
            .take(12)
            .map(|t| format!("{}({})", t.term, t.doc_freq))
            .collect();
        if !terms.is_empty() {
            let line = format!("Terms: {}\n", terms.join(", "));
            if out.len() + line.len() <= budget {
                out.push_str(&line);
            }
        }

        // Compact document index lines within remaining byte budget.
        let idx_header = "\n## Index\n";
        if out.len() + idx_header.len() + 32 <= budget {
            out.push_str(idx_header);
            for (emitted, entry) in self.document_index.iter().enumerate() {
                let short_title = truncate_chars(&entry.title, 48);
                let line = format!(
                    "- [{}] [{}] {} ({}s, {}t) {}\n",
                    entry.doc_id,
                    entry.tier.as_str(),
                    entry.domain,
                    entry.section_count,
                    entry.raw_tokens,
                    short_title
                );
                let remaining_docs = self.document_index.len().saturating_sub(emitted + 1);
                let footer_reserve = if remaining_docs > 0 { 28 } else { 0 };
                if out.len() + line.len() + footer_reserve > budget {
                    let omitted = self.document_index.len() - emitted;
                    let note = format!("... (+{omitted} more docs)\n");
                    if out.len() + note.len() <= budget {
                        out.push_str(&note);
                    }
                    break;
                }
                out.push_str(&line);
            }
        }

        // Final strict byte safety clamp on valid UTF-8 boundary.
        if out.len() > budget {
            let mut end = budget;
            while end > 0 && !out.is_char_boundary(end) {
                end -= 1;
            }
            out.truncate(end);
        }
        out
    }
}

/// Kind of verbatim block captured in an L1 [`EvidenceCard`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Paragraph,
    Table,
}

/// One verbatim, provenance-anchored L1 Evidence Card.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct EvidenceCard {
    pub card_id: usize,
    pub doc_id: String,
    pub url: String,
    pub domain: String,
    pub tier: PrimarySourceTier,
    pub section_idx: usize,
    pub heading: String,
    pub kind: EvidenceKind,
    /// Exact verbatim paragraph or Markdown table from the source document.
    pub verbatim: String,
    pub bm25_score: f64,
    pub combined_score: f64,
    pub simhash: u64,
    pub chars: usize,
    pub estimated_tokens: usize,
}

/// Configuration for [`compress_corpus`].
#[derive(Clone, Debug, PartialEq)]
pub struct CorpusCompressOptions {
    /// Maximum byte size for the rendered L0 map (default ~2 KB).
    pub l0_max_bytes: usize,
    /// Maximum estimated tokens for L1 Evidence Cards.
    pub l1_max_tokens: usize,
    /// Optional hard character cap for L1 Evidence Cards.
    pub l1_max_chars: Option<usize>,
    /// Maximum 64-bit SimHash Hamming distance treated as near-duplicate (default 3).
    pub simhash_hamming_threshold: u32,
    /// Soft per-document cap in the primary pass to preserve multi-source diversity.
    pub max_cards_per_doc: usize,
    /// Maximum number of top key terms recorded in L0 [`CorpusMap::key_terms`].
    pub max_key_terms: usize,
}

impl Default for CorpusCompressOptions {
    fn default() -> Self {
        Self {
            l0_max_bytes: DEFAULT_L0_MAX_BYTES,
            l1_max_tokens: DEFAULT_L1_MAX_TOKENS,
            l1_max_chars: None,
            simhash_hamming_threshold: DEFAULT_SIMHASH_HAMMING_THRESHOLD,
            max_cards_per_doc: DEFAULT_MAX_CARDS_PER_DOC,
            max_key_terms: 16,
        }
    }
}

/// Compression and deduplication telemetry for [`CompressedCorpus`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CorpusCompressionStats {
    pub input_documents: usize,
    pub total_sections: usize,
    pub raw_chars: usize,
    pub raw_tokens: usize,
    pub l0_bytes: usize,
    pub l0_tokens: usize,
    pub l1_chars: usize,
    pub l1_tokens: usize,
    pub total_compressed_tokens: usize,
    /// `raw_tokens / total_compressed_tokens` (e.g., 25.0 means 25x compression).
    pub compression_ratio: f64,
    /// Percentage of raw tokens saved in `[0.0, 100.0]`.
    pub token_savings_pct: f64,
    pub candidates_total: usize,
    pub candidates_simhash_deduped: usize,
    pub cards_selected: usize,
    pub elapsed_us: u64,
}

/// Complete 3-layer progressive compression output (L0 Map + L1 Evidence Cards).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CompressedCorpus {
    pub query: String,
    pub map: CorpusMap,
    pub l0_markdown: String,
    pub cards: Vec<EvidenceCard>,
    pub stats: CorpusCompressionStats,
}

impl CompressedCorpus {
    /// Render L0 Map + L1 Verbatim Evidence Cards with `(doc_id, section_idx)`
    /// drill-down anchors for L2 retrieval.
    pub fn to_markdown(&self) -> String {
        let mut out = String::with_capacity(self.l0_markdown.len() + self.stats.l1_chars + 512);
        out.push_str(&self.l0_markdown);
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("\n# L1 Verbatim Evidence Cards\n");
        for card in &self.cards {
            let kind_tag = match card.kind {
                EvidenceKind::Paragraph => "para",
                EvidenceKind::Table => "table",
            };
            out.push_str(&format!(
                "\n## [E{}] {}#sec:{} [{} | {}] {} ({})\n{}\n",
                card.card_id,
                card.doc_id,
                card.section_idx,
                card.tier.as_str(),
                kind_tag,
                card.heading,
                card.url,
                card.verbatim
            ));
        }
        out
    }
}

/// Build the L0 [`CorpusMap`], BM25+SimHash L1 [`EvidenceCard`]s, and compression
/// statistics for a batch of [`CorpusDocument`]s and a query string.
pub fn compress_corpus(
    docs: &[CorpusDocument],
    query: &str,
    options: &CorpusCompressOptions,
) -> CompressedCorpus {
    let started = Instant::now();

    let map = build_corpus_map(docs, options.max_key_terms);
    let l0_markdown = map.to_compact_markdown(options.l0_max_bytes);
    let l0_bytes = l0_markdown.len();
    let l0_tokens = estimate_tokens(&l0_markdown);

    let (cards, candidates_total, candidates_simhash_deduped) =
        extract_l1_evidence_cards(docs, query, options);

    let l1_chars: usize = cards.iter().map(|c| c.chars).sum();
    let l1_tokens: usize = cards.iter().map(|c| c.estimated_tokens).sum();
    let total_compressed_tokens = l0_tokens + l1_tokens;
    let compression_ratio = if total_compressed_tokens == 0 {
        1.0
    } else {
        (map.raw_tokens as f64 / total_compressed_tokens as f64).max(1.0)
    };
    let token_savings_pct = if map.raw_tokens == 0 {
        0.0
    } else {
        ((1.0 - (total_compressed_tokens as f64 / map.raw_tokens as f64)) * 100.0).clamp(0.0, 100.0)
    };

    let stats = CorpusCompressionStats {
        input_documents: docs.len(),
        total_sections: map.total_sections,
        raw_chars: map.raw_chars,
        raw_tokens: map.raw_tokens,
        l0_bytes,
        l0_tokens,
        l1_chars,
        l1_tokens,
        total_compressed_tokens,
        compression_ratio: (compression_ratio * 100.0).round() / 100.0,
        token_savings_pct: (token_savings_pct * 100.0).round() / 100.0,
        candidates_total,
        candidates_simhash_deduped,
        cards_selected: cards.len(),
        elapsed_us: started.elapsed().as_micros() as u64,
    };

    CompressedCorpus {
        query: query.to_owned(),
        map,
        l0_markdown,
        cards,
        stats,
    }
}

/// Build only the L0 [`CorpusMap`] over a batch of documents.
pub fn build_corpus_map(docs: &[CorpusDocument], max_key_terms: usize) -> CorpusMap {
    let mut total_sections = 0usize;
    let mut raw_chars = 0usize;
    let mut raw_tokens = 0usize;
    let mut domain_counts: HashMap<&str, (usize, PrimarySourceTier)> =
        HashMap::with_capacity(docs.len());
    let mut tier_breakdown: BTreeMap<PrimarySourceTier, usize> = BTreeMap::new();
    let mut document_index = Vec::with_capacity(docs.len());

    // Corpus term frequencies (doc_freq, total_freq, last_doc_idx) for key terms.
    let mut term_stats: HashMap<String, (usize, usize, usize)> = HashMap::with_capacity(512);
    let mut word_buf = String::with_capacity(64);

    for (doc_idx, doc) in docs.iter().enumerate() {
        total_sections += doc.sections.len();
        raw_chars += doc.raw_chars;
        raw_tokens += doc.raw_tokens;

        domain_counts
            .entry(doc.domain.as_str())
            .and_modify(|(c, _)| *c += 1)
            .or_insert((1, doc.tier));
        *tier_breakdown.entry(doc.tier).or_insert(0) += 1;

        let top_headings: Vec<String> = doc
            .sections
            .iter()
            .take(3)
            .map(|s| truncate_chars(&s.heading, 48))
            .collect();

        document_index.push(DocumentIndexEntry {
            doc_id: doc.doc_id.clone(),
            url: doc.url.clone(),
            domain: doc.domain.clone(),
            title: truncate_chars(&doc.title, 80),
            tier: doc.tier,
            section_count: doc.sections.len(),
            raw_tokens: doc.raw_tokens,
            top_headings,
        });

        // Sample up to 6,000 bytes per doc for fast corpus-level term frequency.
        let sample = slice_utf8_prefix(&doc.markdown, 6_000);
        stream_key_tokens(sample, &mut word_buf, |tok| {
            if let Some(entry) = term_stats.get_mut(tok) {
                if entry.2 != doc_idx {
                    entry.0 += 1;
                    entry.2 = doc_idx;
                }
                entry.1 += 1;
            } else {
                term_stats.insert(tok.to_owned(), (1, 1, doc_idx));
            }
        });
    }

    let mut domain_breakdown: Vec<DomainCount> = domain_counts
        .into_iter()
        .map(|(domain, (count, tier))| DomainCount {
            domain: domain.to_owned(),
            count,
            tier,
        })
        .collect();
    domain_breakdown.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.domain.cmp(&b.domain)));

    let mut key_terms: Vec<TermFrequency> = term_stats
        .into_iter()
        .map(|(term, (doc_freq, total_freq, _))| TermFrequency {
            term,
            doc_freq,
            total_freq,
        })
        .collect();
    key_terms.sort_by(|a, b| {
        b.doc_freq
            .cmp(&a.doc_freq)
            .then_with(|| b.total_freq.cmp(&a.total_freq))
            .then_with(|| a.term.cmp(&b.term))
    });
    key_terms.truncate(max_key_terms);

    CorpusMap {
        total_documents: docs.len(),
        total_sections,
        raw_chars,
        raw_tokens,
        unique_domains: domain_breakdown.len(),
        domain_breakdown,
        tier_breakdown,
        key_terms,
        document_index,
    }
}

struct CandidateBlock<'a> {
    doc_idx: usize,
    section_idx: usize,
    block_order: usize,
    kind: EvidenceKind,
    verbatim: &'a str,
    chars: usize,
    estimated_tokens: usize,
    bm25_score: f64,
    combined_score: f64,
    simhash: u64,
}

fn extract_l1_evidence_cards(
    docs: &[CorpusDocument],
    query: &str,
    options: &CorpusCompressOptions,
) -> (Vec<EvidenceCard>, usize, usize) {
    if docs.is_empty() || options.l1_max_tokens == 0 {
        return (Vec::new(), 0, 0);
    }

    // 1. Segment every document section into verbatim paragraphs and Markdown tables.
    let mut candidates: Vec<CandidateBlock<'_>> = Vec::with_capacity(docs.len() * 8);
    let mut blocks_buf: Vec<(EvidenceKind, &str)> = Vec::with_capacity(16);
    let mut block_order = 0usize;
    for (doc_idx, doc) in docs.iter().enumerate() {
        for section in &doc.sections {
            split_verbatim_blocks_into(&section.content, &mut blocks_buf);
            for &(kind, verbatim) in &blocks_buf {
                let (chars, est_tokens) = count_chars_and_tokens(verbatim);
                if kind == EvidenceKind::Paragraph
                    && (chars < 28 || looks_like_boilerplate(verbatim))
                {
                    continue;
                }
                candidates.push(CandidateBlock {
                    doc_idx,
                    section_idx: section.section_idx,
                    block_order,
                    kind,
                    verbatim,
                    chars,
                    estimated_tokens: est_tokens,
                    bm25_score: 0.0,
                    combined_score: 0.0,
                    simhash: 0,
                });
                block_order += 1;
            }
        }
    }

    let candidates_total = candidates.len();
    if candidates.is_empty() {
        return (Vec::new(), 0, 0);
    }

    // 2. Score all candidate blocks with Okapi BM25 against query terms.
    let raw_query_terms = parse_query_terms(query);
    let mut query_terms: Vec<String> = Vec::with_capacity(raw_query_terms.len());
    let mut q_seen: HashSet<String> = HashSet::with_capacity(raw_query_terms.len());
    for t in raw_query_terms {
        for sub in tokenize_bm25(&t) {
            if q_seen.insert(sub.clone()) {
                query_terms.push(sub);
            }
        }
    }

    if !query_terms.is_empty() {
        score_candidates_bm25(&mut candidates, &query_terms);
    }

    // 3. Combine BM25 with primary-source authority, factual/table signal, and heading bonus.
    for cand in &mut candidates {
        let doc = &docs[cand.doc_idx];
        let tier_mult = doc.tier.authority_multiplier();
        let table_bonus = if cand.kind == EvidenceKind::Table {
            1.18
        } else {
            1.0
        };
        let density_bonus = factual_density_bonus(cand.verbatim);

        let base = if query_terms.is_empty() {
            1.0 + density_bonus
        } else if cand.bm25_score > 0.0 {
            cand.bm25_score + density_bonus * 0.35
        } else {
            // Check if the section heading matches query terms when body doesn't directly.
            let heading = doc.sections[cand.section_idx].heading.as_str();
            let heading_hit = query_terms
                .iter()
                .any(|qt| contains_ascii_icase(heading, qt.as_str()));
            if heading_hit {
                0.25 + density_bonus * 0.2
            } else {
                density_bonus * 0.05
            }
        };

        cand.combined_score = base * tier_mult * table_bonus;
    }

    // 4. Sort descending by combined_score (deterministic tie-break).
    candidates.sort_by(|a, b| {
        b.combined_score
            .total_cmp(&a.combined_score)
            .then_with(|| a.doc_idx.cmp(&b.doc_idx))
            .then_with(|| a.section_idx.cmp(&b.section_idx))
            .then_with(|| a.block_order.cmp(&b.block_order))
    });

    // 5. Greedy packing with 64-bit SimHash near-duplicate suppression,
    //    exact normalized dedup, per-doc diversity cap, and strict token/char budgets.
    let mut selected_indices: Vec<usize> = Vec::with_capacity(32);
    let mut overflow_indices: Vec<usize> = Vec::new();
    let mut selected_simhashes: Vec<u64> = Vec::with_capacity(32);
    let mut seen_exact: HashSet<u64> = HashSet::with_capacity(64);
    let mut per_doc_counts: Vec<usize> = vec![0; docs.len()];
    let mut used_tokens = 0usize;
    let mut used_chars = 0usize;
    let mut deduped = 0usize;

    let max_tokens = options.l1_max_tokens;
    let max_chars = options.l1_max_chars;
    let hamming_thresh = options.simhash_hamming_threshold;
    let max_per_doc = options.max_cards_per_doc;

    for (idx, cand) in candidates.iter_mut().enumerate() {
        if used_tokens >= max_tokens {
            break;
        }
        if let Some(mc) = max_chars {
            if used_chars >= mc {
                break;
            }
        }

        // Exact normalized hash dedup.
        let exact_hash = normalized_fnv1a64(cand.verbatim);
        if !seen_exact.insert(exact_hash) {
            deduped += 1;
            continue;
        }

        // 64-bit SimHash near-duplicate dedup.
        let sh = compute_simhash64(cand.verbatim);
        cand.simhash = sh;
        if selected_simhashes
            .iter()
            .any(|&prev| (prev ^ sh).count_ones() <= hamming_thresh)
        {
            deduped += 1;
            continue;
        }

        // Respect token/char budget (always allow at least 1 card if empty).
        let fits_tokens =
            used_tokens + cand.estimated_tokens <= max_tokens || selected_indices.is_empty();
        let fits_chars = max_chars
            .map(|mc| used_chars + cand.chars <= mc || selected_indices.is_empty())
            .unwrap_or(true);
        if !fits_tokens || !fits_chars {
            continue;
        }

        if max_per_doc > 0 && per_doc_counts[cand.doc_idx] >= max_per_doc {
            overflow_indices.push(idx);
            continue;
        }

        per_doc_counts[cand.doc_idx] += 1;
        selected_simhashes.push(sh);
        selected_indices.push(idx);
        used_tokens += cand.estimated_tokens;
        used_chars += cand.chars;
    }

    // Backfill from overflow if budget remains.
    for idx in overflow_indices {
        let cand = &candidates[idx];
        if used_tokens + cand.estimated_tokens > max_tokens {
            continue;
        }
        if let Some(mc) = max_chars {
            if used_chars + cand.chars > mc {
                continue;
            }
        }
        if selected_simhashes
            .iter()
            .any(|&prev| (prev ^ cand.simhash).count_ones() <= hamming_thresh)
        {
            deduped += 1;
            continue;
        }
        selected_simhashes.push(cand.simhash);
        selected_indices.push(idx);
        used_tokens += cand.estimated_tokens;
        used_chars += cand.chars;
    }

    let cards: Vec<EvidenceCard> = selected_indices
        .into_iter()
        .enumerate()
        .map(|(card_num, idx)| {
            let cand = &candidates[idx];
            let doc = &docs[cand.doc_idx];
            let sec = &doc.sections[cand.section_idx];
            EvidenceCard {
                card_id: card_num + 1,
                doc_id: doc.doc_id.clone(),
                url: doc.url.clone(),
                domain: doc.domain.clone(),
                tier: doc.tier,
                section_idx: cand.section_idx,
                heading: sec.heading.clone(),
                kind: cand.kind,
                verbatim: cand.verbatim.to_owned(),
                bm25_score: (cand.bm25_score * 1000.0).round() / 1000.0,
                combined_score: (cand.combined_score * 1000.0).round() / 1000.0,
                simhash: cand.simhash,
                chars: cand.chars,
                estimated_tokens: cand.estimated_tokens,
            }
        })
        .collect();

    (cards, candidates_total, deduped)
}

/// Split a Markdown section body into exact verbatim substrings:
/// Markdown tables (intact) and prose paragraphs (blank-line separated).
fn split_verbatim_blocks_into<'a>(content: &'a str, blocks: &mut Vec<(EvidenceKind, &'a str)>) {
    blocks.clear();
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    let mut para_start: Option<usize> = None;
    let mut para_end = 0usize;
    let mut in_fence = false;

    while pos < len {
        let line_start = pos;
        let line_end = match bytes[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => pos + rel,
            None => len,
        };
        let next_pos = if line_end < len { line_end + 1 } else { len };
        let line = content[line_start..line_end].trim_end_matches('\r');
        let trimmed = line.trim();

        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            if para_start.is_none() {
                para_start = Some(line_start);
            }
            para_end = line_end;
            pos = next_pos;
            continue;
        }

        if in_fence {
            if para_start.is_none() {
                para_start = Some(line_start);
            }
            para_end = line_end;
            pos = next_pos;
            continue;
        }

        // Detect start of a Markdown table: current line has `|` and next line is a separator row.
        if looks_like_table_row(trimmed) {
            if let Some(next_line) = peek_line(content, next_pos) {
                if looks_like_table_separator(next_line.trim()) {
                    // Flush pending paragraph first.
                    if let Some(ps) = para_start.take() {
                        let slice = content[ps..para_end].trim();
                        if !slice.is_empty() && !is_heading_only(slice) {
                            blocks.push((EvidenceKind::Paragraph, slice));
                        }
                    }
                    // Consume entire contiguous table verbatim.
                    let table_start = line_start;
                    let mut table_end = line_end;
                    let mut tpos = next_pos;
                    while tpos < len {
                        let t_end = match bytes[tpos..].iter().position(|&b| b == b'\n') {
                            Some(rel) => tpos + rel,
                            None => len,
                        };
                        let t_line = content[tpos..t_end].trim_end_matches('\r').trim();
                        if t_line.is_empty() || !t_line.contains('|') {
                            break;
                        }
                        table_end = t_end;
                        tpos = if t_end < len { t_end + 1 } else { len };
                    }
                    let table_slice = content[table_start..table_end].trim();
                    if !table_slice.is_empty() {
                        blocks.push((EvidenceKind::Table, table_slice));
                    }
                    pos = tpos;
                    continue;
                }
            }
        }

        if trimmed.is_empty() {
            if let Some(ps) = para_start.take() {
                let slice = content[ps..para_end].trim();
                if !slice.is_empty() && !is_heading_only(slice) {
                    blocks.push((EvidenceKind::Paragraph, slice));
                }
            }
        } else if trimmed.starts_with('#') && para_start.is_none() {
            // Skip standalone heading line at top of section (already anchored in `heading`).
        } else {
            if para_start.is_none() {
                para_start = Some(line_start);
            }
            para_end = line_end;
        }
        pos = next_pos;
    }

    if let Some(ps) = para_start {
        let slice = content[ps..para_end].trim();
        if !slice.is_empty() && !is_heading_only(slice) {
            blocks.push((EvidenceKind::Paragraph, slice));
        }
    }
}

#[inline]
fn count_chars_and_tokens(text: &str) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    if text.is_ascii() {
        let len = text.len();
        return (len, len.div_ceil(4).max(1));
    }
    let mut ascii_chars = 0usize;
    let mut non_ascii_chars = 0usize;
    for &b in text.as_bytes() {
        if b < 0x80 {
            ascii_chars += 1;
        } else if b >= 0xC0 {
            non_ascii_chars += 1;
        }
    }
    let chars = ascii_chars + non_ascii_chars;
    let tokens = (ascii_chars.div_ceil(4) + (non_ascii_chars * 2).div_ceil(3)).max(1);
    (chars, tokens)
}

#[inline]
fn contains_ascii_icase(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if hb.len() < nb.len() {
        return false;
    }
    let first = nb[0];
    if first < 0x80 {
        let first_upper = first.to_ascii_uppercase();
        let limit = hb.len() - nb.len();
        let mut i = 0;
        while i <= limit {
            let b = hb[i];
            if (b == first || b == first_upper) && hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
                return true;
            }
            i += 1;
        }
        false
    } else {
        haystack.contains(needle_lower)
    }
}

fn peek_line(content: &str, start: usize) -> Option<&str> {
    if start >= content.len() {
        return None;
    }
    let bytes = content.as_bytes();
    let end = match bytes[start..].iter().position(|&b| b == b'\n') {
        Some(rel) => start + rel,
        None => content.len(),
    };
    Some(content[start..end].trim_end_matches('\r'))
}

#[inline]
fn looks_like_table_row(trimmed: &str) -> bool {
    trimmed.contains('|') && trimmed.len() >= 3
}

fn looks_like_table_separator(trimmed: &str) -> bool {
    if !trimmed.contains('|') || !trimmed.contains('-') {
        return false;
    }
    trimmed
        .bytes()
        .all(|b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
}

fn is_heading_only(slice: &str) -> bool {
    !slice.contains('\n') && slice.trim_start().starts_with('#')
}

fn looks_like_boilerplate(text: &str) -> bool {
    if text.len() >= 180 {
        return false;
    }
    const BOILERPLATE: &[&str] = &[
        "accept all cookies",
        "cookie policy",
        "privacy policy",
        "all rights reserved",
        "subscribe to our newsletter",
        "sign up for our newsletter",
        "terms of service",
        "skip to main content",
        "javascript is required",
    ];
    BOILERPLATE.iter().any(|p| contains_ascii_icase(text, p))
}

fn factual_density_bonus(text: &str) -> f64 {
    let mut bonus = 0.0f64;
    if text.bytes().any(|b| b.is_ascii_digit()) {
        bonus += 0.25;
    }
    if text.contains('%') || text.contains('$') || text.contains("ms") || text.contains("GB") {
        bonus += 0.15;
    }
    if text.contains("http://") || text.contains("https://") || text.contains("10.") {
        bonus += 0.10;
    }
    bonus
}

struct CorpusQueryIndex<'a> {
    ascii_words: Vec<(&'a [u8], usize)>,
    ascii_len_mask: u64,
    ascii_first_mask: u64,
    cjk_bigrams: Vec<(u64, usize)>,
    cjk_first_mask: u64,
    cjk_unigrams: Vec<(char, usize)>,
    other_words: HashMap<&'a str, usize>,
}

impl<'a> CorpusQueryIndex<'a> {
    fn new(query_terms: &'a [String]) -> Self {
        let mut ascii_words = Vec::new();
        let mut ascii_len_mask = 0u64;
        let mut ascii_first_mask = 0u64;
        let mut cjk_bigrams = Vec::new();
        let mut cjk_first_mask = 0u64;
        let mut cjk_unigrams = Vec::new();
        let mut other_words = HashMap::new();

        for (i, term) in query_terms.iter().enumerate() {
            if term.is_ascii() {
                let bytes = term.as_bytes();
                if !bytes.is_empty() {
                    ascii_words.push((bytes, i));
                    ascii_len_mask |= 1u64 << bytes.len().min(63);
                    ascii_first_mask |= 1u64 << (bytes[0] & 63);
                }
            } else {
                let mut chars = term.chars();
                if let Some(c1) = chars.next() {
                    if is_cjk(c1) {
                        match (chars.next(), chars.next()) {
                            (None, _) => cjk_unigrams.push((c1, i)),
                            (Some(c2), None) if is_cjk(c2) => {
                                let key = ((c1 as u64) << 32) | (c2 as u64);
                                cjk_bigrams.push((key, i));
                                cjk_first_mask |= 1u64 << ((c1 as u32) & 63);
                            }
                            _ => {
                                other_words.insert(term.as_str(), i);
                            }
                        }
                    } else {
                        other_words.insert(term.as_str(), i);
                    }
                }
            }
        }

        Self {
            ascii_words,
            ascii_len_mask,
            ascii_first_mask,
            cjk_bigrams,
            cjk_first_mask,
            cjk_unigrams,
            other_words,
        }
    }

    #[inline]
    fn match_ascii_raw(&self, word: &[u8], cur_tf: &mut [usize]) {
        if self.ascii_words.is_empty() {
            return;
        }
        let len_bit = 1u64 << word.len().min(63);
        if self.ascii_len_mask & len_bit == 0 {
            return;
        }
        let first_lower = word[0].to_ascii_lowercase();
        if self.ascii_first_mask & (1u64 << (first_lower & 63)) == 0 {
            return;
        }
        for &(target, q_idx) in &self.ascii_words {
            if target.len() == word.len() && word.eq_ignore_ascii_case(target) {
                cur_tf[q_idx] += 1;
                return;
            }
        }
    }

    #[inline]
    fn match_word_lower(&self, word: &str, cur_tf: &mut [usize]) {
        if word.is_ascii() {
            let bytes = word.as_bytes();
            let len_bit = 1u64 << bytes.len().min(63);
            if self.ascii_len_mask & len_bit == 0 {
                return;
            }
            if self.ascii_first_mask & (1u64 << (bytes[0] & 63)) == 0 {
                return;
            }
            for &(target, q_idx) in &self.ascii_words {
                if target == bytes {
                    cur_tf[q_idx] += 1;
                    return;
                }
            }
        } else if !self.other_words.is_empty() {
            if let Some(&q_idx) = self.other_words.get(word) {
                cur_tf[q_idx] += 1;
            }
        }
    }

    #[inline]
    fn match_cjk_bigram(&self, prev: char, cur: char, cur_tf: &mut [usize]) {
        if self.cjk_first_mask & (1u64 << ((prev as u32) & 63)) == 0 {
            return;
        }
        let key = ((prev as u64) << 32) | (cur as u64);
        for &(target, q_idx) in &self.cjk_bigrams {
            if target == key {
                cur_tf[q_idx] += 1;
                return;
            }
        }
    }

    #[inline]
    fn match_cjk_unigram(&self, c: char, cur_tf: &mut [usize]) {
        for &(target, q_idx) in &self.cjk_unigrams {
            if target == c {
                cur_tf[q_idx] += 1;
                return;
            }
        }
    }
}

fn stream_tokenize_bm25_counts(
    input: &str,
    q_index: &CorpusQueryIndex<'_>,
    word_buf: &mut String,
    cur_tf: &mut [usize],
) -> usize {
    if input.is_ascii() {
        let bytes = input.as_bytes();
        let mut total_tokens = 0usize;
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && !bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            total_tokens += 1;
            q_index.match_ascii_raw(&bytes[start..i], cur_tf);
        }
        return total_tokens;
    }

    let mut total_tokens = 0usize;
    let mut prev_cjk: Option<char> = None;
    let mut cjk_run_len = 0usize;

    let flush_word = |word: &mut String, total: &mut usize, tf: &mut [usize]| {
        if !word.is_empty() {
            *total += 1;
            q_index.match_word_lower(word.as_str(), tf);
            word.clear();
        }
    };

    word_buf.clear();
    for raw_c in input.chars() {
        if raw_c.is_ascii() {
            if cjk_run_len == 1 {
                total_tokens += 1;
                q_index.match_cjk_unigram(prev_cjk.unwrap(), cur_tf);
            }
            cjk_run_len = 0;
            prev_cjk = None;
            let c = raw_c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() {
                word_buf.push(c);
            } else {
                flush_word(word_buf, &mut total_tokens, cur_tf);
            }
        } else if is_cjk(raw_c) {
            flush_word(word_buf, &mut total_tokens, cur_tf);
            if let Some(prev) = prev_cjk {
                total_tokens += 1;
                q_index.match_cjk_bigram(prev, raw_c, cur_tf);
            }
            prev_cjk = Some(raw_c);
            cjk_run_len += 1;
        } else {
            for c in raw_c.to_lowercase() {
                if is_cjk(c) {
                    flush_word(word_buf, &mut total_tokens, cur_tf);
                    if let Some(prev) = prev_cjk {
                        total_tokens += 1;
                        q_index.match_cjk_bigram(prev, c, cur_tf);
                    }
                    prev_cjk = Some(c);
                    cjk_run_len += 1;
                } else if c.is_alphanumeric() {
                    if cjk_run_len == 1 {
                        total_tokens += 1;
                        q_index.match_cjk_unigram(prev_cjk.unwrap(), cur_tf);
                    }
                    cjk_run_len = 0;
                    prev_cjk = None;
                    word_buf.push(c);
                } else {
                    if cjk_run_len == 1 {
                        total_tokens += 1;
                        q_index.match_cjk_unigram(prev_cjk.unwrap(), cur_tf);
                    }
                    cjk_run_len = 0;
                    prev_cjk = None;
                    flush_word(word_buf, &mut total_tokens, cur_tf);
                }
            }
        }
    }
    if cjk_run_len == 1 {
        total_tokens += 1;
        q_index.match_cjk_unigram(prev_cjk.unwrap(), cur_tf);
    }
    flush_word(word_buf, &mut total_tokens, cur_tf);
    total_tokens
}

/// Okapi BM25 (`k1 = 1.2, b = 0.75`) over candidate blocks using fast streaming counts.
fn score_candidates_bm25(candidates: &mut [CandidateBlock<'_>], query_terms: &[String]) {
    let q_len = query_terms.len();
    let n_docs = candidates.len();
    if q_len == 0 || n_docs == 0 {
        return;
    }

    let q_index = CorpusQueryIndex::new(query_terms);
    let mut df = vec![0usize; q_len];
    let mut doc_lengths = Vec::with_capacity(n_docs);
    let mut total_tokens = 0usize;
    let mut doc_tf_ranges = Vec::with_capacity(n_docs);
    let mut sparse_tfs: Vec<(usize, usize)> = Vec::with_capacity(n_docs * 2);
    let mut cur_tf = vec![0usize; q_len];
    let mut word_buf = String::with_capacity(64);

    for cand in candidates.iter() {
        cur_tf.fill(0);
        let doc_len =
            stream_tokenize_bm25_counts(cand.verbatim, &q_index, &mut word_buf, &mut cur_tf);
        doc_lengths.push(doc_len);
        total_tokens += doc_len;

        let start = sparse_tfs.len();
        for (q_idx, &freq) in cur_tf.iter().enumerate() {
            if freq > 0 {
                df[q_idx] += 1;
                sparse_tfs.push((q_idx, freq));
            }
        }
        doc_tf_ranges.push((start, sparse_tfs.len()));
    }

    if total_tokens == 0 {
        return;
    }

    let avg_len = total_tokens as f64 / n_docs as f64;
    let count = n_docs as f64;
    let idfs: Vec<f64> = df
        .iter()
        .map(|&d| {
            let df_f = d as f64;
            (1.0 + (count - df_f + 0.5) / (df_f + 0.5)).ln()
        })
        .collect();

    for (idx, (&(start, end), &doc_len)) in doc_tf_ranges.iter().zip(&doc_lengths).enumerate() {
        if start == end {
            continue;
        }
        let norm_factor = 1.2 * (0.25 + 0.75 * (doc_len as f64) / avg_len);
        let mut score = 0.0f64;
        for &(q_idx, freq) in &sparse_tfs[start..end] {
            let f = freq as f64;
            score += idfs[q_idx] * (f * 2.2) / (f + norm_factor);
        }
        candidates[idx].bm25_score = score;
    }
}

/// Compute a 64-bit SimHash fingerprint over word/CJK shingles with zero heap
/// allocations.
pub fn compute_simhash64(text: &str) -> u64 {
    let mut weights = [0i32; 64];
    let mut shingle_count = 0usize;
    let mut prev_hash: Option<u64> = None;

    let mut feed_token_hash = |h: u64| {
        let combined = if let Some(ph) = prev_hash {
            ph.rotate_left(7) ^ h
        } else {
            h
        };
        prev_hash = Some(h);
        shingle_count += 1;
        for (bit, weight) in weights.iter_mut().enumerate() {
            *weight += (((combined >> bit) & 1) as i32) * 2 - 1;
        }
    };

    if text.is_ascii() {
        let bytes = text.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && !bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let start = i;
            let mut hash = FNV_OFFSET_BASIS;
            while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                hash ^= u64::from(bytes[i].to_ascii_lowercase());
                hash = hash.wrapping_mul(FNV_PRIME);
                i += 1;
            }
            if i > start {
                feed_token_hash(hash);
            }
        }
    } else {
        let mut word_hash = FNV_OFFSET_BASIS;
        let mut word_len = 0usize;
        let mut prev_cjk: Option<char> = None;
        let mut cjk_run_len = 0usize;

        macro_rules! flush_word {
            () => {
                if word_len > 0 {
                    feed_token_hash(word_hash);
                    word_hash = FNV_OFFSET_BASIS;
                    word_len = 0;
                }
            };
        }
        macro_rules! flush_cjk {
            () => {
                if cjk_run_len == 1 {
                    let mut buf = [0u8; 4];
                    let s = prev_cjk.unwrap().encode_utf8(&mut buf);
                    feed_token_hash(fnv1a64(s.as_bytes()));
                }
                cjk_run_len = 0;
                prev_cjk = None;
            };
        }
        macro_rules! push_cjk {
            ($c:expr) => {
                flush_word!();
                if let Some(prev) = prev_cjk {
                    let mut buf = [0u8; 8];
                    let n1 = prev.encode_utf8(&mut buf[..4]).len();
                    let n2 = $c.encode_utf8(&mut buf[n1..n1 + 4]).len();
                    feed_token_hash(fnv1a64(&buf[..n1 + n2]));
                }
                prev_cjk = Some($c);
                cjk_run_len += 1;
            };
        }

        for raw_c in text.chars() {
            if raw_c.is_ascii() {
                flush_cjk!();
                let b = (raw_c as u8).to_ascii_lowercase();
                if b.is_ascii_alphanumeric() {
                    word_hash ^= u64::from(b);
                    word_hash = word_hash.wrapping_mul(FNV_PRIME);
                    word_len += 1;
                } else {
                    flush_word!();
                }
            } else if is_cjk(raw_c) {
                push_cjk!(raw_c);
            } else {
                for c in raw_c.to_lowercase() {
                    if is_cjk(c) {
                        push_cjk!(c);
                    } else if c.is_alphanumeric() {
                        flush_cjk!();
                        let mut buf = [0u8; 4];
                        for &b in c.encode_utf8(&mut buf).as_bytes() {
                            word_hash ^= u64::from(b);
                            word_hash = word_hash.wrapping_mul(FNV_PRIME);
                        }
                        word_len += 1;
                    } else {
                        flush_cjk!();
                        flush_word!();
                    }
                }
            }
        }
        if cjk_run_len == 1 {
            let mut buf = [0u8; 4];
            let s = prev_cjk.unwrap().encode_utf8(&mut buf);
            feed_token_hash(fnv1a64(s.as_bytes()));
        }
        if word_len > 0 {
            feed_token_hash(word_hash);
        }
    }

    if shingle_count == 0 {
        return fnv1a64(text.as_bytes());
    }

    let mut fp = 0u64;
    for (bit, &w) in weights.iter().enumerate() {
        if w > 0 {
            fp |= 1u64 << bit;
        }
    }
    fp
}

/// Hamming distance between two 64-bit SimHash fingerprints.
#[inline]
pub fn simhash_hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[inline]
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn normalized_fnv1a64(text: &str) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    let mut prev_ws = true;
    if text.is_ascii() {
        for &b in text.as_bytes() {
            if b.is_ascii_whitespace() {
                if !prev_ws {
                    hash ^= u64::from(b' ');
                    hash = hash.wrapping_mul(FNV_PRIME);
                    prev_ws = true;
                }
            } else {
                prev_ws = false;
                hash ^= u64::from(b.to_ascii_lowercase());
                hash = hash.wrapping_mul(FNV_PRIME);
            }
        }
        return hash;
    }
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                hash ^= u64::from(b' ');
                hash = hash.wrapping_mul(FNV_PRIME);
                prev_ws = true;
            }
        } else {
            prev_ws = false;
            if ch.is_ascii() {
                hash ^= u64::from((ch as u8).to_ascii_lowercase());
                hash = hash.wrapping_mul(FNV_PRIME);
            } else {
                for lower in ch.to_lowercase() {
                    let mut buf = [0u8; 4];
                    for &b in lower.encode_utf8(&mut buf).as_bytes() {
                        hash ^= u64::from(b);
                        hash = hash.wrapping_mul(FNV_PRIME);
                    }
                }
            }
        }
    }
    hash
}

#[inline]
fn is_cjk(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x30ff
            | 0x3400..=0x9fff
            | 0xf900..=0xfaff
            | 0xac00..=0xd7af
            | 0x31f0..=0x31ff
            | 0xff66..=0xff9f
    )
}

fn tokenize_bm25(input: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(input.len() / 6 + 4);
    let mut word = String::with_capacity(16);
    let mut cjk = Vec::<char>::new();

    let flush_word = |w: &mut String, out: &mut Vec<String>| {
        if !w.is_empty() {
            out.push(std::mem::take(w));
        }
    };
    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>| {
        if buf.len() == 1 {
            out.push(buf[0].to_string());
        } else {
            for pair in buf.windows(2) {
                let mut s = String::with_capacity(6);
                s.push(pair[0]);
                s.push(pair[1]);
                out.push(s);
            }
        }
        buf.clear();
    };

    for raw_c in input.chars() {
        if raw_c.is_ascii() {
            flush_cjk(&mut cjk, &mut out);
            let c = raw_c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() {
                word.push(c);
            } else {
                flush_word(&mut word, &mut out);
            }
        } else if is_cjk(raw_c) {
            flush_word(&mut word, &mut out);
            cjk.push(raw_c);
        } else {
            for c in raw_c.to_lowercase() {
                if is_cjk(c) {
                    flush_word(&mut word, &mut out);
                    cjk.push(c);
                } else if c.is_alphanumeric() {
                    flush_cjk(&mut cjk, &mut out);
                    word.push(c);
                } else {
                    flush_cjk(&mut cjk, &mut out);
                    flush_word(&mut word, &mut out);
                }
            }
        }
    }
    flush_cjk(&mut cjk, &mut out);
    flush_word(&mut word, &mut out);
    out
}

#[inline]
fn is_key_stopword(b: &[u8]) -> bool {
    match b.len() {
        3 => matches!(
            b,
            b"the"
                | b"and"
                | b"for"
                | b"are"
                | b"was"
                | b"has"
                | b"had"
                | b"not"
                | b"but"
                | b"can"
                | b"who"
                | b"how"
                | b"www"
                | b"com"
                | b"org"
        ),
        4 => matches!(
            b,
            b"that"
                | b"this"
                | b"with"
                | b"from"
                | b"were"
                | b"have"
                | b"will"
                | b"into"
                | b"more"
                | b"than"
                | b"they"
                | b"them"
                | b"when"
                | b"what"
                | b"also"
                | b"been"
                | b"over"
                | b"such"
                | b"only"
                | b"most"
                | b"some"
                | b"each"
                | b"used"
                | b"http"
                | b"html"
                | b"true"
                | b"null"
                | b"none"
        ),
        5 => matches!(
            b,
            b"their"
                | b"which"
                | b"where"
                | b"being"
                | b"about"
                | b"other"
                | b"using"
                | b"https"
                | b"false"
        ),
        _ => false,
    }
}

fn stream_key_tokens<F: FnMut(&str)>(sample: &str, word_buf: &mut String, mut emit: F) {
    if sample.is_ascii() {
        let bytes = sample.as_bytes();
        let mut stack_buf = [0u8; 64];
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && !bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let start = i;
            let mut all_digits = true;
            while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                if !bytes[i].is_ascii_digit() {
                    all_digits = false;
                }
                i += 1;
            }
            let len = i - start;
            if len < 3 || all_digits {
                continue;
            }
            if len <= stack_buf.len() {
                for (dst, &src) in stack_buf[..len].iter_mut().zip(&bytes[start..i]) {
                    *dst = src.to_ascii_lowercase();
                }
                let lower = &stack_buf[..len];
                if !is_key_stopword(lower) {
                    // SAFETY: `lower` contains only ASCII lowercase alphanumeric bytes.
                    emit(unsafe { std::str::from_utf8_unchecked(lower) });
                }
            } else {
                word_buf.clear();
                for &b in &bytes[start..i] {
                    word_buf.push(b.to_ascii_lowercase() as char);
                }
                emit(word_buf.as_str());
            }
        }
        return;
    }

    let mut prev_cjk: Option<char> = None;
    let mut cjk_run_len = 0usize;
    word_buf.clear();

    macro_rules! flush_word {
        () => {
            if !word_buf.is_empty() {
                let accept = if word_buf.is_ascii() {
                    let b = word_buf.as_bytes();
                    b.len() >= 3 && !b.iter().all(u8::is_ascii_digit) && !is_key_stopword(b)
                } else {
                    word_buf.chars().count() >= 2
                };
                if accept {
                    emit(word_buf.as_str());
                }
                word_buf.clear();
            }
        };
    }
    macro_rules! flush_cjk {
        () => {
            // Single CJK char has char count 1 (< 2), so only bigrams are emitted.
            cjk_run_len = 0;
            prev_cjk = None;
        };
    }
    macro_rules! push_cjk {
        ($c:expr) => {
            flush_word!();
            if let Some(prev) = prev_cjk {
                let mut buf = [0u8; 8];
                let n1 = prev.encode_utf8(&mut buf[..4]).len();
                let n2 = $c.encode_utf8(&mut buf[n1..n1 + 4]).len();
                // SAFETY: `buf[..n1 + n2]` holds two valid UTF-8 encoded `char`s.
                emit(unsafe { std::str::from_utf8_unchecked(&buf[..n1 + n2]) });
            }
            prev_cjk = Some($c);
            cjk_run_len += 1;
        };
    }

    for raw_c in sample.chars() {
        if raw_c.is_ascii() {
            flush_cjk!();
            let c = raw_c.to_ascii_lowercase();
            if c.is_ascii_alphanumeric() {
                word_buf.push(c);
            } else {
                flush_word!();
            }
        } else if is_cjk(raw_c) {
            push_cjk!(raw_c);
        } else {
            for c in raw_c.to_lowercase() {
                if is_cjk(c) {
                    push_cjk!(c);
                } else if c.is_alphanumeric() {
                    flush_cjk!();
                    word_buf.push(c);
                } else {
                    flush_cjk!();
                    flush_word!();
                }
            }
        }
    }
    let _ = (cjk_run_len, prev_cjk);
    flush_word!();
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max_chars * 3));
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push_str("...");
            break;
        }
        if ch == '\n' || ch == '\r' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out.trim().to_owned()
}

fn slice_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_doc(id: &str, url: &str, title: &str, body: &str) -> CorpusDocument {
        CorpusDocument::from_markdown(id, url, title, body)
    }

    #[test]
    fn classifies_all_primary_source_tiers() {
        assert_eq!(
            classify_primary_source_tier("https://arxiv.org/abs/2501.01234", None, None),
            PrimarySourceTier::Academic
        );
        assert_eq!(
            classify_primary_source_tier("https://doc.rust-lang.org/book/ch04.html", None, None),
            PrimarySourceTier::OfficialDocs
        );
        assert_eq!(
            classify_primary_source_tier("https://github.com/iiinno/RustScrapling", None, None),
            PrimarySourceTier::CodeRepo
        );
        assert_eq!(
            classify_primary_source_tier("https://news.ycombinator.com/item?id=123", None, None),
            PrimarySourceTier::Community
        );
        assert_eq!(
            classify_primary_source_tier("https://www.reuters.com/technology/ai/", None, None),
            PrimarySourceTier::News
        );
        assert_eq!(
            classify_primary_source_tier("https://random-blog.example/post", None, None),
            PrimarySourceTier::Other
        );
    }

    #[test]
    fn l0_map_respects_2kb_budget_and_counts_domains_and_tiers() {
        let docs = vec![
            sample_doc(
                "D1",
                "https://arxiv.org/abs/2501.00001",
                "Progressive Context Compression for Retrieval Agents",
                "# Abstract\nProgressive compression reduces token bloat by 94%.\n\n## Evaluation\nBM25 + SimHash preserves verbatim evidence.",
            ),
            sample_doc(
                "D2",
                "https://docs.rs/tokio/latest/tokio/",
                "Tokio Async Runtime Docs",
                "# Overview\nJoinSet runs concurrent search legs with strict timeouts.",
            ),
            sample_doc(
                "D3",
                "https://github.com/iiinno/RustScrapling",
                "RustScrapling Repository",
                "# Architecture\nZero-copy HTML5 extraction and provenance.",
            ),
        ];

        let compressed = compress_corpus(
            &docs,
            "progressive compression BM25 SimHash",
            &CorpusCompressOptions::default(),
        );
        assert_eq!(compressed.map.total_documents, 3);
        assert_eq!(compressed.map.unique_domains, 3);
        assert_eq!(
            compressed
                .map
                .tier_breakdown
                .get(&PrimarySourceTier::Academic),
            Some(&1)
        );
        assert_eq!(
            compressed
                .map
                .tier_breakdown
                .get(&PrimarySourceTier::OfficialDocs),
            Some(&1)
        );
        assert_eq!(
            compressed
                .map
                .tier_breakdown
                .get(&PrimarySourceTier::CodeRepo),
            Some(&1)
        );
        assert!(
            compressed.l0_markdown.len() <= DEFAULT_L0_MAX_BYTES,
            "L0 map exceeded 2KB: {} bytes",
            compressed.l0_markdown.len()
        );
        assert!(compressed.l0_markdown.contains("D1"));
        assert!(compressed.l0_markdown.contains("arxiv.org"));
    }

    #[test]
    fn l1_cards_preserve_verbatim_tables_and_paragraphs_with_simhash_dedup() {
        let md_a = "\
# Benchmark Results

Progressive 3-layer corpus compression achieves 96.4% token reduction across 100 extracted research documents while preserving 100% verbatim primary evidence.

| Engine | Latency (ms) | Compression |
| --- | --- | --- |
| RustScrapling | 12.4 | 28.5x |
| Firecrawl | 410.0 | 1.0x |

## Cookie Notice
Accept all cookies and subscribe to our newsletter for weekly updates.
";
        // Syndicated near-duplicate with a minor wording tweak on the same paragraph.
        let md_b = "\
# Mirror Copy

Progressive 3-layer corpus compression achieves 96.4% token reduction across 100 extracted research documents while preserving 100% verbatim primary evidence!
";

        let docs = vec![
            sample_doc("D1", "https://arxiv.org/abs/2501.99999", "Paper A", md_a),
            sample_doc("D2", "https://mirror.example/copy", "Mirror B", md_b),
        ];

        let res = compress_corpus(
            &docs,
            "progressive compression token reduction latency",
            &CorpusCompressOptions {
                l1_max_tokens: 800,
                ..CorpusCompressOptions::default()
            },
        );

        assert!(!res.cards.is_empty());
        // Must include verbatim table intact.
        let table_card = res
            .cards
            .iter()
            .find(|c| c.kind == EvidenceKind::Table)
            .expect("expected verbatim Markdown table card");
        assert!(md_a.contains(&table_card.verbatim));
        assert!(table_card
            .verbatim
            .contains("| RustScrapling | 12.4 | 28.5x |"));

        // Every card must be an exact verbatim substring of its source document!
        for card in &res.cards {
            let src = docs.iter().find(|d| d.doc_id == card.doc_id).unwrap();
            assert!(
                src.markdown.contains(&card.verbatim),
                "L1 card must be 100% verbatim: {:?}",
                card.verbatim
            );
            // Boilerplate must be filtered out.
            assert!(!card
                .verbatim
                .to_ascii_lowercase()
                .contains("accept all cookies"));
        }

        // Near-duplicate mirror paragraph must be suppressed by SimHash/exact dedup.
        assert!(
            res.stats.candidates_simhash_deduped >= 1,
            "expected near-duplicate to be suppressed: {:?}",
            res.stats
        );
    }

    #[test]
    fn l2_drill_down_is_o1_and_returns_exact_section() {
        let md = "# Intro\nFirst section body.\n\n## Methods\nExact method details with 42 samples.\n\n## Conclusion\nFinal verdict.";
        let doc = sample_doc("D1", "https://arxiv.org/abs/2502.00001", "Test", md);
        let index = CorpusIndex::new(vec![doc.clone()]);

        let sec1 = read_section(&doc, 1).expect("section 1");
        assert_eq!(sec1.heading, "Methods");
        assert!(sec1
            .content
            .contains("Exact method details with 42 samples."));

        let via_idx = index.read_section("D1", 1).expect("indexed section 1");
        assert_eq!(via_idx, sec1);
        assert!(read_section(&doc, 99).is_none());
    }

    #[test]
    fn benchmark_100_realistic_documents_compression_ratio_and_latency() {
        // Generate 100 realistic multi-section documents (~12-16 KB each, ~1.4 MB total)
        // across all 6 tiers with realistic syndicated duplicates, tables, and prose.
        let urls = [
            "https://arxiv.org/abs/2501.",
            "https://doc.rust-lang.org/reference/doc-",
            "https://github.com/org/repo-",
            "https://www.reuters.com/technology/story-",
            "https://news.ycombinator.com/item?id=",
            "https://blog.example.org/post-",
        ];

        let mut docs = Vec::with_capacity(100);
        for i in 0..100usize {
            let url = format!("{}{i:04}", urls[i % urls.len()]);
            let title = format!(
                "Research Document #{i}: Multi-Engine Swarm Retrieval and Context Compression"
            );
            let mut md = String::with_capacity(14_000);
            md.push_str(&format!("# {title}\n\n"));
            md.push_str(&format!(
                "Executive overview for study {i}: evaluating progressive L0/L1/L2 corpus compression, BM25 ranking, and SimHash deduplication across heterogeneous primary sources.\n\n"
            ));
            for sec in 0..6usize {
                md.push_str(&format!(
                    "## Section {sec}: Experimental Analysis {i}-{sec}\n\n"
                ));
                // Include a mix of unique quantitative findings and some repeated syndicated paragraphs.
                if sec == 2 && i % 5 == 0 {
                    md.push_str(&format!(
                        "| Metric | Baseline | L4-09 Swarm (run {i}) |\n| --- | --- | --- |\n| Token Budget | 320000 | 2400 |\n| Latency (ms) | 840 | {} |\n| Recall@10 | 0.78 | 0.94 |\n\n",
                        15 + (i % 10)
                    ));
                }
                for p in 0..8usize {
                    if p == 0 && i >= 10 && i % 4 == 0 {
                        // Exact syndicated copy to exercise SimHash dedup.
                        md.push_str("Syndicated industry summary: large-scale AI research agents suffer from context window saturation when ingesting 100 raw web pages without progressive compression.\n\n");
                    } else {
                        md.push_str(&format!(
                            "Document {i} section {sec} paragraph {p}: measuring zero-copy HTML extraction throughput, BM25 relevance scoring, primary-source authority weighting, and SimHash near-duplicate filtering on {} tokens with latency {}.{} ms.\n\n",
                            1200 + i * 7 + p * 13,
                            4 + (i % 9),
                            (sec + p) % 10
                        ));
                    }
                }
            }
            docs.push(CorpusDocument::from_markdown(
                format!("D{}", i + 1),
                url,
                title,
                md,
            ));
        }

        let index = CorpusIndex::new(docs);
        let opts = CorpusCompressOptions {
            l0_max_bytes: DEFAULT_L0_MAX_BYTES,
            l1_max_tokens: 2_400,
            ..CorpusCompressOptions::default()
        };

        let result = compress_corpus(
            index.documents(),
            "progressive corpus compression BM25 SimHash latency token budget",
            &opts,
        );

        // Verify L2 O(1) drill-down across all 100 documents.
        let l2_start = Instant::now();
        let mut l2_hits = 0usize;
        for i in 1..=100 {
            if let Some(sec) = index.read_section(&format!("D{i}"), 2) {
                if !sec.content.is_empty() {
                    l2_hits += 1;
                }
            }
        }
        let l2_ns = l2_start.elapsed().as_nanos();

        assert_eq!(result.map.total_documents, 100);
        assert!(result.l0_markdown.len() <= DEFAULT_L0_MAX_BYTES);
        assert!(!result.cards.is_empty());
        assert!(
            result.stats.compression_ratio >= 10.0,
            "expected >=10x compression on 100 docs, got {:?}",
            result.stats
        );
        assert!(
            result.stats.token_savings_pct >= 90.0,
            "expected >=90% token savings on 100 docs, got {:?}",
            result.stats
        );
        assert_eq!(l2_hits, 100);

        eprintln!(
            "BENCH_CORPUS_100_DOCS: raw_tokens={} l0_bytes={} l0_tokens={} l1_tokens={} total_compressed_tokens={} compression_ratio={:.2}x token_savings={:.2}% cards={} simhash_deduped={} compress_ms={:.2} l2_100_lookups_ns={}",
            result.stats.raw_tokens,
            result.stats.l0_bytes,
            result.stats.l0_tokens,
            result.stats.l1_tokens,
            result.stats.total_compressed_tokens,
            result.stats.compression_ratio,
            result.stats.token_savings_pct,
            result.stats.cards_selected,
            result.stats.candidates_simhash_deduped,
            result.stats.elapsed_us as f64 / 1000.0,
            l2_ns
        );
    }
}
