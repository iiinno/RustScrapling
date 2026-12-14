//! Magic-byte verified image acquisition, content-hash storage, and provenance
//! (`rscr images <URL>`, Issue #388 / Roadmap #380 P3).
//!
//! Design invariants:
//! - NEVER trust URL file extensions or HTTP `Content-Type` headers. Format and
//!   dimensions are always verified directly from raw response magic bytes and
//!   binary headers.
//! - Rejects HTML error pages, JSON/plain-text error payloads, zero-byte bodies,
//!   tiny 1x1 tracking pixels / placeholders, and decompression-bomb dimensions
//!   with typed [`ImageDownloadError`] variants.
//! - Classifies SVGs explicitly as [`ImageFormat::Svg`] with static inspection
//!   for active content (`<script`, `on*=`, `javascript:`, `<foreignObject`)
//!   without ever executing or rendering SVG.
//! - Stores verified images by SHA-256 content hash (`<sha256_prefix>.<ext>`)
//!   using atomic `.part.<pid>.<seq>` writes + POSIX `hard_link` so partial
//!   files never appear at final paths and different existing files are never
//!   silently overwritten.
//! - Emits structured provenance metadata (`manifest.json`, optional per-image
//!   `.meta.json` sidecars, and optional ledger provenance JSONL).

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap::Args;
use rustscrapling_dom::html5_backend::{parse_html as parse_html5, Html5Options};
use rustscrapling_dom::NodeKind;
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use url::Url;

use crate::sources_common::{
    atomic_write_bytes, decode_response_text, now_unix_secs, typed_error, unix_secs_to_iso_utc,
    validate_base_url,
};

const DEFAULT_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub const DEFAULT_MAX_BYTES_PER_FILE: usize = 25 * 1024 * 1024; // 25 MiB
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 100 * 1024 * 1024; // 100 MiB
pub const DEFAULT_MAX_DIMENSION: u32 = 16_384;
pub const DEFAULT_MIN_DIMENSION: u32 = 2;
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;
pub const DEFAULT_MAX_IMAGES: usize = 20;
const CONTENT_HASH_PREFIX_LEN: usize = 16;

static PART_COUNTER: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// CLI Arguments
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Args)]
pub struct ImagesArgs {
    /// Page URL (extracts and ranks candidate images) or direct image URL.
    pub url: String,
    /// Download and magic-byte verify discovered images (enabled automatically when --out is set).
    #[arg(long)]
    pub download: bool,
    /// Output directory for content-addressed images and manifest.json (defaults to ./images with --download).
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Also write per-image `<filename>.meta.json` provenance sidecars.
    #[arg(long)]
    pub sidecar: bool,
    /// Append provenance records to the local ledger store (`media_provenance.jsonl`).
    #[arg(long)]
    pub record_ledger: bool,
    /// Override local ledger store directory (implies --record-ledger).
    #[arg(long)]
    pub ledger_store: Option<PathBuf>,
    /// Maximum number of candidate images to download from an HTML page.
    #[arg(long, default_value_t = DEFAULT_MAX_IMAGES)]
    pub max_images: usize,
    /// Maximum allowed size in bytes for a single image file (default: 25 MiB).
    #[arg(long, default_value_t = DEFAULT_MAX_BYTES_PER_FILE)]
    pub max_bytes: usize,
    /// Maximum cumulative bytes across all downloaded images in one run (default: 100 MiB).
    #[arg(long, default_value_t = DEFAULT_MAX_TOTAL_BYTES)]
    pub max_total_bytes: usize,
    /// Maximum allowed image width or height in pixels (blocks decompression bombs).
    #[arg(long, default_value_t = DEFAULT_MAX_DIMENSION)]
    pub max_dimension: u32,
    /// Minimum allowed image width and height in pixels (rejects 1x1 tracking pixels).
    #[arg(long, default_value_t = DEFAULT_MIN_DIMENSION)]
    pub min_dimension: u32,
    /// Maximum concurrent image downloads.
    #[arg(long, default_value_t = DEFAULT_MAX_CONCURRENCY)]
    pub concurrency: usize,
    /// Reject SVG files containing `<script>`, `on*=`, `javascript:`, or `<foreignObject>`.
    #[arg(long)]
    pub reject_svg_scripts: bool,
    /// HTTP timeout per request in seconds.
    #[arg(long, default_value_t = 20)]
    pub timeout: u64,
    /// Disable environment proxy lookup and all explicit proxies.
    #[arg(long, conflicts_with = "proxy")]
    pub direct: bool,
    /// Explicit HTTP(S)/SOCKS proxy URL.
    #[arg(long)]
    pub proxy: Option<String>,
    /// Custom PEM certificate authority bundle; TLS verification stays on.
    #[arg(long)]
    pub ca_bundle: Option<PathBuf>,
}

// ---------------------------------------------------------------------------
// Core Types & Typed Errors
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
    Avif,
    Bmp,
    Ico,
    Svg,
}

impl ImageFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Gif => "gif",
            Self::WebP => "webp",
            Self::Avif => "avif",
            Self::Bmp => "bmp",
            Self::Ico => "ico",
            Self::Svg => "svg",
        }
    }

    pub const fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::WebP => "webp",
            Self::Avif => "avif",
            Self::Bmp => "bmp",
            Self::Ico => "ico",
            Self::Svg => "svg",
        }
    }

    pub const fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::WebP => "image/webp",
            Self::Avif => "image/avif",
            Self::Bmp => "image/bmp",
            Self::Ico => "image/x-icon",
            Self::Svg => "image/svg+xml",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedImage {
    pub format: ImageFormat,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub contains_script: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImageDownloadError {
    EmptyBody,
    NotAnImage {
        reason: String,
        detected_hint: Option<String>,
    },
    PlaceholderImage {
        width: u32,
        height: u32,
        min_dimension: u32,
    },
    FileSizeLimitExceeded {
        bytes: usize,
        max_bytes: usize,
    },
    TotalSizeLimitExceeded {
        total_bytes: usize,
        max_total_bytes: usize,
    },
    DimensionLimitExceeded {
        width: u32,
        height: u32,
        max_dimension: u32,
    },
    SvgScriptRejected,
    PathConflict {
        path: PathBuf,
    },
    InvalidUrl {
        url: String,
        reason: String,
    },
    HttpStatus {
        url: String,
        status: u16,
    },
    Transport {
        url: String,
        message: String,
    },
    Io {
        path: PathBuf,
        message: String,
    },
}

impl ImageDownloadError {
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::EmptyBody => "empty_body",
            Self::NotAnImage { .. } => "not_an_image",
            Self::PlaceholderImage { .. } => "placeholder_image",
            Self::FileSizeLimitExceeded { .. } => "file_size_limit_exceeded",
            Self::TotalSizeLimitExceeded { .. } => "total_size_limit_exceeded",
            Self::DimensionLimitExceeded { .. } => "dimension_limit_exceeded",
            Self::SvgScriptRejected => "svg_script_rejected",
            Self::PathConflict { .. } => "path_conflict",
            Self::InvalidUrl { .. } => "invalid_url",
            Self::HttpStatus { .. } => "http_status",
            Self::Transport { .. } => "transport",
            Self::Io { .. } => "io_error",
        }
    }

    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("kind".to_owned(), json!(self.kind()));
        obj.insert("message".to_owned(), json!(self.to_string()));
        match self {
            Self::NotAnImage {
                detected_hint: Some(hint),
                ..
            } => {
                obj.insert("detected_hint".to_owned(), json!(hint));
            }
            Self::PlaceholderImage {
                width,
                height,
                min_dimension,
            } => {
                obj.insert("width".to_owned(), json!(width));
                obj.insert("height".to_owned(), json!(height));
                obj.insert("min_dimension".to_owned(), json!(min_dimension));
            }
            Self::FileSizeLimitExceeded { bytes, max_bytes } => {
                obj.insert("bytes".to_owned(), json!(bytes));
                obj.insert("max_bytes".to_owned(), json!(max_bytes));
            }
            Self::TotalSizeLimitExceeded {
                total_bytes,
                max_total_bytes,
            } => {
                obj.insert("total_bytes".to_owned(), json!(total_bytes));
                obj.insert("max_total_bytes".to_owned(), json!(max_total_bytes));
            }
            Self::DimensionLimitExceeded {
                width,
                height,
                max_dimension,
            } => {
                obj.insert("width".to_owned(), json!(width));
                obj.insert("height".to_owned(), json!(height));
                obj.insert("max_dimension".to_owned(), json!(max_dimension));
            }
            Self::PathConflict { path } => {
                obj.insert("path".to_owned(), json!(path.display().to_string()));
            }
            Self::HttpStatus { status, .. } => {
                obj.insert("status".to_owned(), json!(status));
            }
            _ => {}
        }
        Value::Object(obj)
    }
}

impl fmt::Display for ImageDownloadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyBody => write!(f, "response body is empty (0 bytes)"),
            Self::NotAnImage {
                reason,
                detected_hint,
            } => {
                if let Some(hint) = detected_hint {
                    write!(f, "not an image ({hint}): {reason}")
                } else {
                    write!(f, "not an image: {reason}")
                }
            }
            Self::PlaceholderImage {
                width,
                height,
                min_dimension,
            } => write!(
                f,
                "placeholder or tracking pixel rejected ({width}x{height} < min {min_dimension}px)"
            ),
            Self::FileSizeLimitExceeded { bytes, max_bytes } => {
                write!(f, "image size {bytes} bytes exceeds per-file limit {max_bytes} bytes")
            }
            Self::TotalSizeLimitExceeded {
                total_bytes,
                max_total_bytes,
            } => write!(
                f,
                "cumulative download size {total_bytes} bytes exceeds total limit {max_total_bytes} bytes"
            ),
            Self::DimensionLimitExceeded {
                width,
                height,
                max_dimension,
            } => write!(
                f,
                "image dimensions {width}x{height} exceed max_dimension {max_dimension}px"
            ),
            Self::SvgScriptRejected => {
                write!(f, "SVG rejected because it contains active script or event handler content")
            }
            Self::PathConflict { path } => write!(
                f,
                "refusing to overwrite existing different file at {}",
                path.display()
            ),
            Self::InvalidUrl { url, reason } => write!(f, "invalid URL '{url}': {reason}"),
            Self::HttpStatus { url, status } => write!(f, "HTTP {status} fetching {url}"),
            Self::Transport { url, message } => write!(f, "transport error fetching {url}: {message}"),
            Self::Io { path, message } => write!(f, "I/O error at {}: {message}", path.display()),
        }
    }
}

impl std::error::Error for ImageDownloadError {}

#[derive(Clone, Debug)]
pub struct DownloadLimits {
    pub max_bytes_per_file: usize,
    pub max_total_bytes: usize,
    pub max_dimension: u32,
    pub min_dimension: u32,
    pub max_concurrency: usize,
    pub max_images: usize,
    pub reject_svg_scripts: bool,
}

impl Default for DownloadLimits {
    fn default() -> Self {
        Self {
            max_bytes_per_file: DEFAULT_MAX_BYTES_PER_FILE,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_dimension: DEFAULT_MAX_DIMENSION,
            min_dimension: DEFAULT_MIN_DIMENSION,
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            max_images: DEFAULT_MAX_IMAGES,
            reject_svg_scripts: false,
        }
    }
}

impl DownloadLimits {
    #[allow(dead_code)]
    pub fn to_json(&self) -> Value {
        json!({
            "max_bytes_per_file": self.max_bytes_per_file,
            "max_total_bytes": self.max_total_bytes,
            "max_dimension": self.max_dimension,
            "min_dimension": self.min_dimension,
            "max_concurrency": self.max_concurrency,
            "max_images": self.max_images,
            "reject_svg_scripts": self.reject_svg_scripts,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateSource {
    Direct,
    Srcset,
    LazyAttr,
    OgImage,
    TwitterImage,
    ImgSrc,
}

impl CandidateSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Srcset => "srcset",
            Self::LazyAttr => "lazy_attr",
            Self::OgImage => "og:image",
            Self::TwitterImage => "twitter:image",
            Self::ImgSrc => "img_src",
        }
    }

    const fn base_score(self) -> u32 {
        match self {
            Self::Direct => 1000,
            Self::Srcset => 90,
            Self::LazyAttr => 85,
            Self::OgImage => 80,
            Self::TwitterImage => 75,
            Self::ImgSrc => 60,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImageCandidate {
    pub url: String,
    pub source: CandidateSource,
    pub score: u32,
    pub width_hint: Option<u32>,
    pub density_hint: Option<f32>,
    pub alt: Option<String>,
    /// Lower-resolution `srcset` fallback URLs tried in order if the primary `url` fails.
    pub fallback_urls: Vec<String>,
}

impl ImageCandidate {
    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::with_capacity(7);
        obj.insert("url".to_owned(), json!(self.url));
        obj.insert("source".to_owned(), json!(self.source.as_str()));
        obj.insert("score".to_owned(), json!(self.score));
        obj.insert("width_hint".to_owned(), json!(self.width_hint));
        obj.insert("density_hint".to_owned(), json!(self.density_hint));
        obj.insert("alt".to_owned(), json!(self.alt));
        if !self.fallback_urls.is_empty() {
            obj.insert("fallback_urls".to_owned(), json!(self.fallback_urls));
        }
        Value::Object(obj)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedImage {
    pub source_url: String,
    pub final_url: String,
    pub page_url: Option<String>,
    pub fetched_at: String,
    pub format: ImageFormat,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bytes: usize,
    pub sha256: String,
    pub path: PathBuf,
    pub deduplicated: bool,
    pub svg_has_script: bool,
}

impl DownloadedImage {
    pub fn to_json(&self) -> Value {
        json!({
            "source_url": self.source_url,
            "final_url": self.final_url,
            "page_url": self.page_url,
            "fetched_at": self.fetched_at,
            "format": self.format.as_str(),
            "mime_type": self.format.mime_type(),
            "width": self.width,
            "height": self.height,
            "bytes": self.bytes,
            "sha256": self.sha256,
            "path": self.path.display().to_string(),
            "deduplicated": self.deduplicated,
            "svg_has_script": self.svg_has_script,
        })
    }
}

#[derive(Clone, Debug)]
pub struct FailedImage {
    pub source_url: String,
    pub error: ImageDownloadError,
}

impl FailedImage {
    pub fn to_json(&self) -> Value {
        json!({
            "source_url": self.source_url,
            "error": self.error.to_json(),
        })
    }
}

// ---------------------------------------------------------------------------
// Source URL Resolution (srcset / lazy-load / OGP / Twitter / img src)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
struct SrcsetEntryRef<'a> {
    url: &'a str,
    width: Option<u32>,
    density: Option<f32>,
}

/// Zero-allocation iterator over an HTML `srcset` attribute, yielding borrowed
/// `(url, width, density)` slices while handling URLs containing commas.
struct SrcsetIter<'a> {
    raw: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SrcsetIter<'a> {
    #[inline]
    fn new(raw: &'a str) -> Self {
        Self {
            raw,
            bytes: raw.as_bytes(),
            pos: 0,
        }
    }
}

impl<'a> Iterator for SrcsetIter<'a> {
    type Item = SrcsetEntryRef<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.bytes;
        let len = bytes.len();
        let mut i = self.pos;

        while i < len {
            // Skip leading whitespace and stray commas.
            while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
                i += 1;
            }
            if i >= len {
                self.pos = len;
                return None;
            }

            // Read URL token (cannot contain ASCII whitespace; trailing comma ends entry if no descriptor).
            let url_start = i;
            while i < len && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            let mut url_token = &self.raw[url_start..i];
            let mut ended_with_comma = false;
            if let Some(stripped) = url_token.strip_suffix(',') {
                url_token = stripped;
                ended_with_comma = true;
            }

            let mut width: Option<u32> = None;
            let mut density: Option<f32> = None;

            if !ended_with_comma {
                while i < len && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < len && bytes[i] != b',' {
                    let desc_start = i;
                    while i < len && bytes[i] != b',' {
                        i += 1;
                    }
                    let desc = self.raw[desc_start..i].trim();
                    for part in desc.split_ascii_whitespace() {
                        if let Some(w_str) =
                            part.strip_suffix('w').or_else(|| part.strip_suffix('W'))
                        {
                            if let Ok(w) = w_str.parse::<u32>() {
                                width = Some(w);
                            }
                        } else if let Some(x_str) =
                            part.strip_suffix('x').or_else(|| part.strip_suffix('X'))
                        {
                            if let Ok(x) = x_str.parse::<f32>() {
                                if x.is_finite() && x > 0.0 {
                                    density = Some(x);
                                }
                            }
                        }
                    }
                }
                if i < len && bytes[i] == b',' {
                    i += 1;
                }
            }

            self.pos = i;
            let trimmed_url = url_token.trim();
            if !trimmed_url.is_empty() {
                return Some(SrcsetEntryRef {
                    url: trimmed_url,
                    width,
                    density,
                });
            }
        }

        self.pos = len;
        None
    }
}

const MAX_SRCSET_FALLBACKS: usize = 3;

#[inline]
fn srcset_rank_metric(width: Option<u32>, density: Option<f32>) -> f64 {
    if let Some(w) = width {
        f64::from(w)
    } else if let Some(x) = density {
        f64::from(x) * 1000.0
    } else {
        1.0
    }
}

/// Zero-allocation `srcset` selection: returns the highest-resolution entry and
/// up to `MAX_SRCSET_FALLBACKS` lower-resolution fallback URL slices in
/// descending resolution order.
fn pick_best_srcset_with_fallbacks<'a>(
    raw: &'a str,
) -> Option<(SrcsetEntryRef<'a>, [Option<&'a str>; MAX_SRCSET_FALLBACKS])> {
    let mut best: Option<(f64, SrcsetEntryRef<'a>)> = None;
    let mut fallbacks: [Option<(f64, &'a str)>; MAX_SRCSET_FALLBACKS] =
        [None; MAX_SRCSET_FALLBACKS];

    let insert_fallback = |fallbacks: &mut [Option<(f64, &'a str)>; MAX_SRCSET_FALLBACKS],
                           metric: f64,
                           url: &'a str| {
        if fallbacks
            .iter()
            .any(|slot| slot.is_some_and(|(_, u)| u == url))
        {
            return;
        }
        for idx in 0..MAX_SRCSET_FALLBACKS {
            match fallbacks[idx] {
                None => {
                    fallbacks[idx] = Some((metric, url));
                    return;
                }
                Some((existing_metric, _)) if metric > existing_metric => {
                    for shift in (idx + 1..MAX_SRCSET_FALLBACKS).rev() {
                        fallbacks[shift] = fallbacks[shift - 1];
                    }
                    fallbacks[idx] = Some((metric, url));
                    return;
                }
                _ => {}
            }
        }
    };

    for entry in SrcsetIter::new(raw) {
        let metric = srcset_rank_metric(entry.width, entry.density);
        match best {
            None => best = Some((metric, entry)),
            Some((best_metric, best_entry)) if metric >= best_metric => {
                // Match Iterator::max_by tie-breaking (later equal element wins).
                if best_entry.url != entry.url {
                    insert_fallback(&mut fallbacks, best_metric, best_entry.url);
                }
                best = Some((metric, entry));
            }
            Some((_, best_entry)) => {
                if entry.url != best_entry.url {
                    insert_fallback(&mut fallbacks, metric, entry.url);
                }
            }
        }
    }

    let (_, best_entry) = best?;
    let mut urls: [Option<&'a str>; MAX_SRCSET_FALLBACKS] = [None; MAX_SRCSET_FALLBACKS];
    let mut out_idx = 0;
    for (_, u) in fallbacks.into_iter().flatten() {
        if u != best_entry.url && out_idx < MAX_SRCSET_FALLBACKS {
            urls[out_idx] = Some(u);
            out_idx += 1;
        }
    }
    Some((best_entry, urls))
}

#[inline]
fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

#[inline]
fn is_simple_relative_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let mut prev_slash = true;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        // Reject scheme colons, queries, fragments, backslashes, percent-escapes,
        // whitespace, control chars, non-ASCII, and reserved URL delimiters.
        if !(b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'/' | b'-' | b'_' | b'.' | b'~' | b'@' | b'+' | b'=' | b','
            ))
        {
            return false;
        }
        // Reject dot segments (`/./`, `/../`, leading `./`, `../`, trailing `/.`, `/..`).
        if prev_slash && b == b'.' {
            let next = bytes.get(i + 1).copied();
            if matches!(next, None | Some(b'/')) {
                return false;
            }
            if next == Some(b'.') && matches!(bytes.get(i + 2).copied(), None | Some(b'/')) {
                return false;
            }
        }
        prev_slash = b == b'/';
        i += 1;
    }
    true
}

struct FastUrlBase {
    url: Url,
    origin_len: Option<usize>,
    dir_len: Option<usize>,
}

impl FastUrlBase {
    fn new(url: Url) -> Self {
        let is_http = matches!(url.scheme(), "http" | "https") && url.host_str().is_some();
        if !is_http {
            return Self {
                url,
                origin_len: None,
                dir_len: None,
            };
        }
        let s = url.as_str();
        let scheme_end = url.scheme().len() + 3; // "http://" or "https://"
        let path_start = s[scheme_end..].find('/').map(|rel| scheme_end + rel);
        let origin_len = path_start;
        let dir_len = if url.query().is_none() && url.fragment().is_none() {
            path_start.and_then(|ps| s[ps..].rfind('/').map(|rel| ps + rel + 1))
        } else {
            None
        };
        Self {
            url,
            origin_len,
            dir_len,
        }
    }

    fn resolve_http_url(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if starts_with_ignore_ascii_case(trimmed, "data:")
            || starts_with_ignore_ascii_case(trimmed, "javascript:")
            || starts_with_ignore_ascii_case(trimmed, "blob:")
            || starts_with_ignore_ascii_case(trimmed, "about:")
        {
            return None;
        }

        let bytes = trimmed.as_bytes();
        // Fast path 1: root-relative simple path (`/static/img.png`, not `//...`).
        if bytes[0] == b'/' && bytes.get(1) != Some(&b'/') {
            if let Some(origin_len) = self.origin_len {
                if is_simple_relative_path(&trimmed[1..]) {
                    let prefix = &self.url.as_str()[..origin_len];
                    let mut out = String::with_capacity(prefix.len() + trimmed.len());
                    out.push_str(prefix);
                    out.push_str(trimmed);
                    return Some(out);
                }
            }
        } else if !matches!(bytes[0], b'/' | b'.' | b'?' | b'#') {
            // Fast path 2: simple relative path (`img/42.avif`) without scheme/query/fragment/dot-segments.
            if let Some(dir_len) = self.dir_len {
                if is_simple_relative_path(trimmed) {
                    let prefix = &self.url.as_str()[..dir_len];
                    let mut out = String::with_capacity(prefix.len() + trimmed.len());
                    out.push_str(prefix);
                    out.push_str(trimmed);
                    return Some(out);
                }
            }
        }

        let resolved = self.url.join(trimmed).ok()?;
        if !matches!(resolved.scheme(), "http" | "https") || resolved.host_str().is_none() {
            return None;
        }
        Some(resolved.into())
    }
}

fn compute_candidate_score(
    source: CandidateSource,
    width_hint: Option<u32>,
    density_hint: Option<f32>,
) -> u32 {
    let mut score = source.base_score();
    if let Some(w) = width_hint {
        // Bonus up to +40 for higher width descriptors (e.g. 2000w -> +20, 4000w -> +40).
        score = score.saturating_add((w / 100).min(40));
    }
    if let Some(x) = density_hint {
        let bonus = ((x * 10.0) as u32).min(30);
        score = score.saturating_add(bonus);
    }
    score
}

/// Extract, resolve, deduplicate, and rank candidate image URLs from an HTML page.
///
/// Ranking prioritizes:
/// 1. Highest-resolution `srcset` / `data-srcset` descriptors (`<picture><source>` and `<img>`)
/// 2. Lazy-load original attributes (`data-original`, `data-hi-res-src`, `data-full-src`, `data-src`, `data-lazy-src`)
/// 3. OpenGraph `<meta property="og:image">` / `og:image:secure_url`
/// 4. Twitter Card `<meta name="twitter:image">` / `twitter:image:src`
/// 5. Standard `<img src>`
pub fn extract_image_candidates_from_html(
    html: &str,
    page_url: &str,
) -> Result<Vec<ImageCandidate>, ImageDownloadError> {
    let page_base = Url::parse(page_url).map_err(|e| ImageDownloadError::InvalidUrl {
        url: page_url.to_owned(),
        reason: e.to_string(),
    })?;

    let dom = parse_html5(html, &Html5Options::default()).map_err(|reason| {
        ImageDownloadError::NotAnImage {
            reason: format!("failed to parse HTML document: {reason}"),
            detected_hint: Some("html".to_owned()),
        }
    })?;

    let mut effective_base = FastUrlBase::new(page_base.clone());
    let mut base_seen = false;
    let init_cap = (dom.nodes.len() / 6).clamp(16, 4096);
    let mut dedup: HashMap<String, (usize, ImageCandidate)> = HashMap::with_capacity(init_cap);
    let mut order_counter = 0usize;

    // Single-pass DOM scan; only restarts in the rare case where `<base href>`
    // appears after an earlier candidate (e.g., `<meta og:image>` before `<base>`).
    let mut pass = 0u8;
    while pass < 2 {
        let mut restart_for_late_base = false;

        for node in &dom.nodes {
            if node.kind != NodeKind::Element {
                continue;
            }
            let tag = node.tag.as_ref();
            match tag {
                "base" if !base_seen => {
                    if let Some((_, href)) = node
                        .attrs
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("href"))
                    {
                        if let Ok(joined) = page_base.join(href.trim()) {
                            effective_base = FastUrlBase::new(joined);
                            base_seen = true;
                            if order_counter > 0 && pass == 0 {
                                dedup.clear();
                                order_counter = 0;
                                restart_for_late_base = true;
                                break;
                            }
                        }
                    }
                }
                "meta" => {
                    let mut prop_or_name: Option<&str> = None;
                    let mut content: Option<&str> = None;
                    for (k, v) in &node.attrs {
                        if k.eq_ignore_ascii_case("property") || k.eq_ignore_ascii_case("name") {
                            prop_or_name = Some(v.as_ref());
                        } else if k.eq_ignore_ascii_case("content") {
                            content = Some(v.as_ref());
                        }
                    }
                    if let (Some(key), Some(val)) = (prop_or_name, content) {
                        let k_trim = key.trim();
                        if k_trim.eq_ignore_ascii_case("og:image")
                            || k_trim.eq_ignore_ascii_case("og:image:secure_url")
                            || k_trim.eq_ignore_ascii_case("og:image:url")
                        {
                            record_candidate(
                                &effective_base,
                                &mut dedup,
                                &mut order_counter,
                                val,
                                CandidateSource::OgImage,
                                None,
                                None,
                                None,
                                &[None; MAX_SRCSET_FALLBACKS],
                            );
                        } else if k_trim.eq_ignore_ascii_case("twitter:image")
                            || k_trim.eq_ignore_ascii_case("twitter:image:src")
                        {
                            record_candidate(
                                &effective_base,
                                &mut dedup,
                                &mut order_counter,
                                val,
                                CandidateSource::TwitterImage,
                                None,
                                None,
                                None,
                                &[None; MAX_SRCSET_FALLBACKS],
                            );
                        }
                    }
                }
                "source" => {
                    // `<picture><source srcset="...">`
                    for (k, v) in &node.attrs {
                        if k.eq_ignore_ascii_case("srcset") || k.eq_ignore_ascii_case("data-srcset")
                        {
                            if let Some((best, fallbacks)) =
                                pick_best_srcset_with_fallbacks(v.as_ref())
                            {
                                record_candidate(
                                    &effective_base,
                                    &mut dedup,
                                    &mut order_counter,
                                    best.url,
                                    CandidateSource::Srcset,
                                    best.width,
                                    best.density,
                                    None,
                                    &fallbacks,
                                );
                            }
                        }
                    }
                }
                "img" => {
                    let mut alt: Option<&str> = None;
                    let mut src: Option<&str> = None;
                    let mut srcset: Option<&str> = None;
                    let mut srcset_is_primary = false;
                    let mut lazy: Option<&str> = None;
                    let mut width_attr: Option<u32> = None;

                    for (k, v) in &node.attrs {
                        let k_str = k.as_ref();
                        if k_str.eq_ignore_ascii_case("src") {
                            src = Some(v.as_ref());
                        } else if k_str.eq_ignore_ascii_case("srcset") {
                            srcset = Some(v.as_ref());
                            srcset_is_primary = true;
                        } else if k_str.eq_ignore_ascii_case("data-srcset") {
                            if !srcset_is_primary {
                                srcset = Some(v.as_ref());
                            }
                        } else if k_str.eq_ignore_ascii_case("alt") {
                            let t = v.trim();
                            if !t.is_empty() {
                                alt = Some(t);
                            }
                        } else if k_str.eq_ignore_ascii_case("width") {
                            if let Ok(w) = v.trim().trim_end_matches("px").parse::<u32>() {
                                width_attr = Some(w);
                            }
                        } else if lazy.is_none()
                            && (k_str.eq_ignore_ascii_case("data-original")
                                || k_str.eq_ignore_ascii_case("data-hi-res-src")
                                || k_str.eq_ignore_ascii_case("data-full-src")
                                || k_str.eq_ignore_ascii_case("data-src")
                                || k_str.eq_ignore_ascii_case("data-lazy-src")
                                || k_str.eq_ignore_ascii_case("data-url"))
                        {
                            let trimmed = v.trim();
                            if !trimmed.is_empty() {
                                lazy = Some(trimmed);
                            }
                        }
                    }

                    let mut added_higher = false;
                    if let Some(ss) = srcset {
                        if let Some((best, fallbacks)) = pick_best_srcset_with_fallbacks(ss) {
                            record_candidate(
                                &effective_base,
                                &mut dedup,
                                &mut order_counter,
                                best.url,
                                CandidateSource::Srcset,
                                best.width.or(width_attr),
                                best.density,
                                alt,
                                &fallbacks,
                            );
                            added_higher = true;
                        }
                    }
                    if let Some(lazy_url) = lazy {
                        record_candidate(
                            &effective_base,
                            &mut dedup,
                            &mut order_counter,
                            lazy_url,
                            CandidateSource::LazyAttr,
                            width_attr,
                            None,
                            alt,
                            &[None; MAX_SRCSET_FALLBACKS],
                        );
                        added_higher = true;
                    }
                    if let Some(src_url) = src {
                        let src_w = if added_higher { None } else { width_attr };
                        record_candidate(
                            &effective_base,
                            &mut dedup,
                            &mut order_counter,
                            src_url,
                            CandidateSource::ImgSrc,
                            src_w,
                            None,
                            alt,
                            &[None; MAX_SRCSET_FALLBACKS],
                        );
                    }
                }
                _ => {}
            }
        }

        if !restart_for_late_base {
            break;
        }
        pass += 1;
    }

    let mut ranked: Vec<(usize, ImageCandidate)> = dedup.into_values().collect();
    ranked.sort_by(|(idx_a, a), (idx_b, b)| b.score.cmp(&a.score).then_with(|| idx_a.cmp(idx_b)));
    Ok(ranked.into_iter().map(|(_, c)| c).collect())
}

#[allow(clippy::too_many_arguments)]
fn record_candidate(
    effective_base: &FastUrlBase,
    dedup: &mut HashMap<String, (usize, ImageCandidate)>,
    order_counter: &mut usize,
    raw_url: &str,
    source: CandidateSource,
    width_hint: Option<u32>,
    density_hint: Option<f32>,
    alt: Option<&str>,
    raw_fallbacks: &[Option<&str>; MAX_SRCSET_FALLBACKS],
) {
    let Some(resolved) = effective_base.resolve_http_url(raw_url) else {
        return;
    };
    let score = compute_candidate_score(source, width_hint, density_hint);

    if let Some((_, existing)) = dedup.get_mut(&resolved) {
        if score > existing.score {
            existing.source = source;
            existing.score = score;
            existing.width_hint = width_hint;
            existing.density_hint = density_hint;
            if let Some(a) = alt {
                existing.alt = Some(a.to_owned());
            }
            if raw_fallbacks[0].is_some() {
                let mut fbs = Vec::new();
                for fb in raw_fallbacks.iter().flatten() {
                    if let Some(fb_url) = effective_base.resolve_http_url(fb) {
                        if fb_url != existing.url && !fbs.contains(&fb_url) {
                            fbs.push(fb_url);
                        }
                    }
                }
                if !fbs.is_empty() {
                    existing.fallback_urls = fbs;
                }
            }
        } else {
            if existing.alt.is_none() {
                if let Some(a) = alt {
                    existing.alt = Some(a.to_owned());
                }
            }
            if existing.fallback_urls.is_empty() && raw_fallbacks[0].is_some() {
                for fb in raw_fallbacks.iter().flatten() {
                    if let Some(fb_url) = effective_base.resolve_http_url(fb) {
                        if fb_url != existing.url && !existing.fallback_urls.contains(&fb_url) {
                            existing.fallback_urls.push(fb_url);
                        }
                    }
                }
            }
        }
        return;
    }

    let mut fallback_urls = Vec::new();
    if raw_fallbacks[0].is_some() {
        fallback_urls.reserve(MAX_SRCSET_FALLBACKS);
        for fb in raw_fallbacks.iter().flatten() {
            if let Some(fb_url) = effective_base.resolve_http_url(fb) {
                if fb_url != resolved && !fallback_urls.contains(&fb_url) {
                    fallback_urls.push(fb_url);
                }
            }
        }
    }

    let idx = *order_counter;
    *order_counter += 1;
    let candidate = ImageCandidate {
        url: resolved.clone(),
        source,
        score,
        width_hint,
        density_hint,
        alt: alt.map(str::to_owned),
        fallback_urls,
    };
    dedup.insert(resolved, (idx, candidate));
}

// ---------------------------------------------------------------------------
// Magic-Byte Format & Dimension Detection
// ---------------------------------------------------------------------------

/// Inspect raw bytes to determine the actual image format and pixel dimensions.
///
/// NEVER trusts file extensions or `Content-Type` headers.
pub fn detect_image_format(bytes: &[u8]) -> Result<DetectedImage, ImageDownloadError> {
    if bytes.is_empty() {
        return Err(ImageDownloadError::EmptyBody);
    }

    // 1. PNG: 89 50 4E 47 0D 0A 1A 0A
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        let (width, height) = parse_png_dimensions(bytes);
        return Ok(DetectedImage {
            format: ImageFormat::Png,
            width,
            height,
            contains_script: false,
        });
    }

    // 2. JPEG: FF D8 FF
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        let (width, height) = parse_jpeg_dimensions(bytes);
        return Ok(DetectedImage {
            format: ImageFormat::Jpeg,
            width,
            height,
            contains_script: false,
        });
    }

    // 3. GIF: GIF87a / GIF89a
    if bytes.len() >= 6 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        let (width, height) = parse_gif_dimensions(bytes);
        return Ok(DetectedImage {
            format: ImageFormat::Gif,
            width,
            height,
            contains_script: false,
        });
    }

    // 4. WebP: RIFF....WEBP
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let (width, height) = parse_webp_dimensions(bytes);
        return Ok(DetectedImage {
            format: ImageFormat::WebP,
            width,
            height,
            contains_script: false,
        });
    }

    // 5. AVIF: ISO BMFF ftyp box with avif / avis brand
    if is_avif_magic(bytes) {
        let (width, height) = parse_avif_dimensions(bytes);
        return Ok(DetectedImage {
            format: ImageFormat::Avif,
            width,
            height,
            contains_script: false,
        });
    }

    // 6. BMP: BM + valid DIB header size
    if bytes.len() >= 26 && &bytes[0..2] == b"BM" {
        let dib_size = u32::from_le_bytes([bytes[14], bytes[15], bytes[16], bytes[17]]);
        if matches!(dib_size, 12 | 40 | 52 | 56 | 108 | 124) {
            let (width, height) = parse_bmp_dimensions(bytes, dib_size);
            return Ok(DetectedImage {
                format: ImageFormat::Bmp,
                width,
                height,
                contains_script: false,
            });
        }
    }

    // 7. ICO: 00 00 01 00 + non-zero count
    if bytes.len() >= 22 && &bytes[0..4] == b"\x00\x00\x01\x00" {
        let count = u16::from_le_bytes([bytes[4], bytes[5]]);
        if count >= 1 {
            let (width, height) = parse_ico_dimensions(bytes, count as usize);
            return Ok(DetectedImage {
                format: ImageFormat::Ico,
                width,
                height,
                contains_script: false,
            });
        }
    }

    // 8. Text-based inspection: distinguish SVG from HTML/JSON/plain-text errors
    //    using a stack-allocated lowercase prefix buffer (zero heap allocation).
    let trimmed_bytes = trim_leading_bom_and_ws(bytes);
    if !trimmed_bytes.is_empty() {
        let prefix_len = trimmed_bytes.len().min(512);
        let mut lower_buf = [0u8; 512];
        for (dst, &src) in lower_buf[..prefix_len]
            .iter_mut()
            .zip(&trimmed_bytes[..prefix_len])
        {
            *dst = src.to_ascii_lowercase();
        }
        let lower_prefix = &lower_buf[..prefix_len];

        if looks_like_html_bytes(lower_prefix) && std::str::from_utf8(trimmed_bytes).is_ok() {
            return Err(ImageDownloadError::NotAnImage {
                reason: "response body is HTML (likely an error, login, or interstitial page)"
                    .to_owned(),
                detected_hint: Some("html".to_owned()),
            });
        }

        if looks_like_svg_bytes(lower_prefix) {
            if let Ok(trimmed) = std::str::from_utf8(trimmed_bytes) {
                let contains_script = svg_contains_script(trimmed);
                let (width, height) = parse_svg_dimensions(trimmed);
                return Ok(DetectedImage {
                    format: ImageFormat::Svg,
                    width,
                    height,
                    contains_script,
                });
            }
        }

        if std::str::from_utf8(trimmed_bytes).is_ok() {
            if lower_prefix[0] == b'{' || lower_prefix[0] == b'[' {
                return Err(ImageDownloadError::NotAnImage {
                    reason: "response body is JSON, not an image".to_owned(),
                    detected_hint: Some("json".to_owned()),
                });
            }

            return Err(ImageDownloadError::NotAnImage {
                reason: "response body is plain text, not an image".to_owned(),
                detected_hint: Some("text".to_owned()),
            });
        }
    } else if std::str::from_utf8(bytes).is_ok() {
        return Err(ImageDownloadError::NotAnImage {
            reason: "response body is plain text, not an image".to_owned(),
            detected_hint: Some("text".to_owned()),
        });
    }

    Err(ImageDownloadError::NotAnImage {
        reason: "unrecognized binary payload (magic bytes do not match any supported image format)"
            .to_owned(),
        detected_hint: None,
    })
}

/// Validate a raw image payload against size, magic-byte, placeholder,
/// decompression-bomb dimension, and SVG script limits.
pub fn verify_image_bytes(
    bytes: &[u8],
    limits: &DownloadLimits,
) -> Result<DetectedImage, ImageDownloadError> {
    if bytes.is_empty() {
        return Err(ImageDownloadError::EmptyBody);
    }
    if bytes.len() > limits.max_bytes_per_file {
        return Err(ImageDownloadError::FileSizeLimitExceeded {
            bytes: bytes.len(),
            max_bytes: limits.max_bytes_per_file,
        });
    }

    let detected = detect_image_format(bytes)?;

    if detected.format == ImageFormat::Svg && detected.contains_script && limits.reject_svg_scripts
    {
        return Err(ImageDownloadError::SvgScriptRejected);
    }

    if let (Some(w), Some(h)) = (detected.width, detected.height) {
        if w < limits.min_dimension || h < limits.min_dimension {
            return Err(ImageDownloadError::PlaceholderImage {
                width: w,
                height: h,
                min_dimension: limits.min_dimension,
            });
        }
        if w > limits.max_dimension || h > limits.max_dimension {
            return Err(ImageDownloadError::DimensionLimitExceeded {
                width: w,
                height: h,
                max_dimension: limits.max_dimension,
            });
        }
    }

    Ok(detected)
}

fn parse_png_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        (Some(w), Some(h))
    } else {
        (None, None)
    }
}

fn parse_gif_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    if bytes.len() >= 10 {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        (Some(w), Some(h))
    } else {
        (None, None)
    }
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    let mut i = 2usize;
    let len = bytes.len();
    while i < len {
        // Find next 0xFF marker prefix via slice search.
        let Some(rel) = bytes[i..].iter().position(|&b| b == 0xFF) else {
            break;
        };
        i += rel;
        // Skip fill 0xFF bytes.
        while i < len && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= len {
            break;
        }
        let marker = bytes[i];
        i += 1;

        // EOI or SOS: stop scanning frame headers.
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        // Standalone markers without length.
        if marker == 0x00 || marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
            continue;
        }

        if i + 2 > len {
            break;
        }
        let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
        if seg_len < 2 || i + seg_len > len {
            break;
        }

        // SOF0..SOF15 excluding DHT (0xC4), JPG (0xC8), DAC (0xCC).
        if matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        ) && seg_len >= 7
        {
            let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
            let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
            return (Some(w), Some(h));
        }

        i += seg_len;
    }
    (None, None)
}

fn parse_webp_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    if bytes.len() < 16 {
        return (None, None);
    }
    match &bytes[12..16] {
        b"VP8 " => {
            if bytes.len() >= 30 && bytes[23] == 0x9D && bytes[24] == 0x01 && bytes[25] == 0x2A {
                let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
                let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
                (Some(w), Some(h))
            } else {
                (None, None)
            }
        }
        b"VP8L" => {
            if bytes.len() >= 25 && bytes[20] == 0x2F {
                let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                (Some(w), Some(h))
            } else {
                (None, None)
            }
        }
        b"VP8X" => {
            if bytes.len() >= 30 {
                let w = (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16))
                    + 1;
                let h = (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16))
                    + 1;
                (Some(w), Some(h))
            } else {
                (None, None)
            }
        }
        _ => (None, None),
    }
}

fn is_avif_magic(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let major = &bytes[8..12];
    if major == b"avif" || major == b"avis" {
        return true;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = box_size.min(bytes.len());
    let mut pos = 16usize;
    while pos + 4 <= end {
        let brand = &bytes[pos..pos + 4];
        if brand == b"avif" || brand == b"avis" {
            return true;
        }
        pos += 4;
    }
    false
}

fn find_ispe_in_iso_bmff(bytes: &[u8], start: usize, end: usize, depth: u8) -> Option<(u32, u32)> {
    if depth > 4 {
        return None;
    }
    let mut pos = start;
    while pos + 8 <= end {
        let raw_size =
            u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let box_type = &bytes[pos + 4..pos + 8];
        let (header_len, box_size) = if raw_size == 1 {
            if pos + 16 > end {
                break;
            }
            let ext = u64::from_be_bytes([
                bytes[pos + 8],
                bytes[pos + 9],
                bytes[pos + 10],
                bytes[pos + 11],
                bytes[pos + 12],
                bytes[pos + 13],
                bytes[pos + 14],
                bytes[pos + 15],
            ]);
            let Ok(sz) = usize::try_from(ext) else {
                break;
            };
            (16usize, sz)
        } else if raw_size == 0 {
            (8usize, end - pos)
        } else {
            (8usize, raw_size)
        };

        if box_size < header_len || pos.saturating_add(box_size) > end {
            break;
        }
        let box_end = pos + box_size;

        if box_type == b"ispe" && box_size == 20 && header_len == 8 {
            let w = u32::from_be_bytes([
                bytes[pos + 12],
                bytes[pos + 13],
                bytes[pos + 14],
                bytes[pos + 15],
            ]);
            let h = u32::from_be_bytes([
                bytes[pos + 16],
                bytes[pos + 17],
                bytes[pos + 18],
                bytes[pos + 19],
            ]);
            return Some((w, h));
        }

        // Recurse into ISO BMFF container boxes (`meta` is a FullBox with 4B version/flags).
        if box_type == b"meta" && pos + header_len + 4 <= box_end {
            if let Some(dims) =
                find_ispe_in_iso_bmff(bytes, pos + header_len + 4, box_end, depth + 1)
            {
                return Some(dims);
            }
        } else if matches!(box_type, b"iprp" | b"ipco") {
            if let Some(dims) = find_ispe_in_iso_bmff(bytes, pos + header_len, box_end, depth + 1) {
                return Some(dims);
            }
        }

        pos = box_end;
    }
    None
}

fn parse_avif_dimensions(bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    // Fast path: walk ISO BMFF box headers directly (O(boxes) instead of byte-by-byte).
    let scan_limit = bytes.len().min(65_536);
    if scan_limit < 20 {
        return (None, None);
    }
    if let Some((w, h)) = find_ispe_in_iso_bmff(bytes, 0, scan_limit, 0) {
        return (Some(w), Some(h));
    }

    // Fallback scan for non-standard/truncated container wrappers:
    // [4B size]["ispe"][4B version/flags][4B width BE][4B height BE]
    let limit = scan_limit.saturating_sub(16);
    let mut i = 4usize;
    while i <= limit {
        let Some(rel) = bytes[i..=limit].iter().position(|&b| b == b'i') else {
            break;
        };
        i += rel;
        if &bytes[i..i + 4] == b"ispe" {
            let box_size =
                u32::from_be_bytes([bytes[i - 4], bytes[i - 3], bytes[i - 2], bytes[i - 1]]);
            if box_size == 20 && i + 16 <= bytes.len() {
                let w =
                    u32::from_be_bytes([bytes[i + 8], bytes[i + 9], bytes[i + 10], bytes[i + 11]]);
                let h = u32::from_be_bytes([
                    bytes[i + 12],
                    bytes[i + 13],
                    bytes[i + 14],
                    bytes[i + 15],
                ]);
                return (Some(w), Some(h));
            }
        }
        i += 1;
    }
    (None, None)
}

fn parse_bmp_dimensions(bytes: &[u8], dib_size: u32) -> (Option<u32>, Option<u32>) {
    if dib_size == 12 && bytes.len() >= 22 {
        let w = u32::from(u16::from_le_bytes([bytes[18], bytes[19]]));
        let h = u32::from(u16::from_le_bytes([bytes[20], bytes[21]]));
        (Some(w), Some(h))
    } else if dib_size >= 40 && bytes.len() >= 26 {
        let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]).unsigned_abs();
        let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]).unsigned_abs();
        (Some(w), Some(h))
    } else {
        (None, None)
    }
}

fn parse_ico_dimensions(bytes: &[u8], count: usize) -> (Option<u32>, Option<u32>) {
    let available = (bytes.len().saturating_sub(6)) / 16;
    let entries = count.min(available);
    let mut best_w = 0u32;
    let mut best_h = 0u32;
    for idx in 0..entries {
        let base = 6 + idx * 16;
        let w = if bytes[base] == 0 {
            256
        } else {
            u32::from(bytes[base])
        };
        let h = if bytes[base + 1] == 0 {
            256
        } else {
            u32::from(bytes[base + 1])
        };
        if w.saturating_mul(h) > best_w.saturating_mul(best_h) {
            best_w = w;
            best_h = h;
        }
    }
    if best_w > 0 && best_h > 0 {
        (Some(best_w), Some(best_h))
    } else {
        (None, None)
    }
}

#[inline]
fn trim_leading_bom_and_ws(mut bytes: &[u8]) -> &[u8] {
    while let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        bytes = rest;
    }
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    &bytes[start..]
}

#[inline]
fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn looks_like_html_bytes(lower_prefix: &[u8]) -> bool {
    lower_prefix.starts_with(b"<!doctype html")
        || lower_prefix.starts_with(b"<html")
        || lower_prefix.starts_with(b"<head")
        || lower_prefix.starts_with(b"<body")
        || lower_prefix.starts_with(b"<title")
        || lower_prefix.starts_with(b"<script")
        || (bytes_contains(lower_prefix, b"<html")
            && !lower_prefix.starts_with(b"<svg")
            && !lower_prefix.starts_with(b"<!doctype svg"))
}

fn looks_like_svg_bytes(lower_prefix: &[u8]) -> bool {
    if let Some(rest) = lower_prefix.strip_prefix(b"<svg") {
        return rest
            .first()
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/');
    }
    if lower_prefix.starts_with(b"<?xml")
        || lower_prefix.starts_with(b"<!doctype svg")
        || lower_prefix.starts_with(b"<!--")
    {
        return bytes_contains(lower_prefix, b"<svg");
    }
    false
}

#[inline]
fn starts_with_bytes_ignore_ascii_case(haystack: &[u8], lower_needle: &[u8]) -> bool {
    haystack.len() >= lower_needle.len()
        && haystack[..lower_needle.len()].eq_ignore_ascii_case(lower_needle)
}

/// Lookup table marking only the 5 trigger bytes for `svg_contains_script`:
/// `1` = `<`, `2` = `j`/`J`, `3` = `o`/`O`.
const SVG_SCAN_TRIGGER: [u8; 256] = {
    let mut t = [0u8; 256];
    t[b'<' as usize] = 1;
    t[b'j' as usize] = 2;
    t[b'J' as usize] = 2;
    t[b'o' as usize] = 3;
    t[b'O' as usize] = 3;
    t
};

/// Single-pass, zero-allocation static inspection for active/executable content
/// in SVG payloads.
///
/// Checks case-insensitively for `<script`, `<foreignObject`, `javascript:`,
/// and inline `on*=` event handler attributes (`onload=`, `onerror=`, etc.).
pub fn svg_contains_script(svg: &str) -> bool {
    let bytes = svg.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let kind = SVG_SCAN_TRIGGER[bytes[i] as usize];
        if kind != 0 {
            match kind {
                1 => {
                    let tail = &bytes[i + 1..];
                    if starts_with_bytes_ignore_ascii_case(tail, b"script") {
                        let next = tail.get(6).copied();
                        if matches!(
                            next,
                            None | Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')
                        ) {
                            return true;
                        }
                    } else if starts_with_bytes_ignore_ascii_case(tail, b"foreignobject") {
                        let next = tail.get(13).copied();
                        if matches!(
                            next,
                            None | Some(b' ' | b'\t' | b'\n' | b'\r' | b'>' | b'/')
                        ) {
                            return true;
                        }
                    }
                }
                2 => {
                    if starts_with_bytes_ignore_ascii_case(&bytes[i + 1..], b"avascript:") {
                        return true;
                    }
                }
                _ => {
                    // `o`/`O` preceded by ASCII whitespace or `/` and followed by `n[a-zA-Z]+\s*=`.
                    if i > 0
                        && i + 3 < len
                        && (bytes[i - 1].is_ascii_whitespace() || bytes[i - 1] == b'/')
                        && (bytes[i + 1] | 0x20) == b'n'
                    {
                        let mut j = i + 2;
                        while j < len && bytes[j].is_ascii_alphabetic() {
                            j += 1;
                        }
                        if j > i + 2 {
                            while j < len && bytes[j].is_ascii_whitespace() {
                                j += 1;
                            }
                            if j < len && bytes[j] == b'=' {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }
    false
}

fn find_ascii_case_insensitive(haystack: &[u8], lower_needle: &[u8]) -> Option<usize> {
    if lower_needle.is_empty() || haystack.len() < lower_needle.len() {
        return None;
    }
    let first = lower_needle[0];
    let first_upper = first.to_ascii_uppercase();
    let last_start = haystack.len() - lower_needle.len();
    let mut i = 0usize;
    while i <= last_start {
        let b = haystack[i];
        if (b == first || b == first_upper)
            && haystack[i..i + lower_needle.len()].eq_ignore_ascii_case(lower_needle)
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_svg_dimensions(svg: &str) -> (Option<u32>, Option<u32>) {
    let Some(svg_start) = find_ascii_case_insensitive(svg.as_bytes(), b"<svg") else {
        return (None, None);
    };
    let rest = &svg[svg_start..];
    let Some(tag_end) = rest.find('>') else {
        return (None, None);
    };
    let open_tag = &rest[..tag_end];
    let w = extract_svg_attr(open_tag, b"width").and_then(parse_svg_len);
    let h = extract_svg_attr(open_tag, b"height").and_then(parse_svg_len);
    if w.is_some() && h.is_some() {
        return (w, h);
    }
    if let Some(vb) = extract_svg_attr(open_tag, b"viewbox") {
        let mut parts = [0.0f64; 4];
        let mut count = 0usize;
        for token in vb.split(|c: char| c.is_ascii_whitespace() || c == ',') {
            if token.is_empty() {
                continue;
            }
            if let Ok(v) = token.parse::<f64>() {
                if count < 4 {
                    parts[count] = v;
                }
                count += 1;
            }
        }
        if count == 4 && parts[2] > 0.0 && parts[3] > 0.0 {
            return (Some(parts[2].round() as u32), Some(parts[3].round() as u32));
        }
    }
    (w, h)
}

fn extract_svg_attr<'a>(open_tag: &'a str, lower_name: &[u8]) -> Option<&'a str> {
    let bytes = open_tag.as_bytes();
    let nlen = lower_name.len();
    let mut i = 0usize;
    while i + nlen + 1 < bytes.len() {
        if bytes[i].is_ascii_whitespace()
            && bytes[i + 1..i + 1 + nlen].eq_ignore_ascii_case(lower_name)
        {
            let mut j = i + 1 + nlen;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let quote = bytes[j];
                    let val_start = j + 1;
                    if let Some(rel_end) = bytes[val_start..].iter().position(|&b| b == quote) {
                        return Some(&open_tag[val_start..val_start + rel_end]);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_svg_len(raw: &str) -> Option<u32> {
    let trimmed = raw.trim().trim_end_matches("px").trim();
    if trimmed.ends_with('%') {
        return None;
    }
    let val: f64 = trimmed.parse().ok()?;
    if val.is_finite() && val >= 0.0 {
        Some(val.round() as u32)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Content-Hash Storage & Atomic No-Overwrite Persistence
// ---------------------------------------------------------------------------

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

#[inline]
fn encode_sha256_hex_buf(digest: &[u8; 32]) -> [u8; 64] {
    let mut buf = [0u8; 64];
    for (i, &b) in digest.iter().enumerate() {
        buf[i * 2] = HEX_LOWER[(b >> 4) as usize];
        buf[i * 2 + 1] = HEX_LOWER[(b & 0x0F) as usize];
    }
    buf
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest: [u8; 32] = hasher.finalize().into();
    let hex_buf = encode_sha256_hex_buf(&digest);
    String::from_utf8(hex_buf.to_vec()).expect("hex digits are valid ASCII")
}

/// Verify whether an existing file at `dest` matches `expected_len` and
/// `expected_sha256` without loading the entire file into heap memory.
fn verify_existing_file_matches(
    dest: &Path,
    expected_len: usize,
    expected_sha256: &str,
) -> Result<bool, ImageDownloadError> {
    let meta = fs::metadata(dest).map_err(|e| ImageDownloadError::Io {
        path: dest.to_path_buf(),
        message: e.to_string(),
    })?;
    if meta.len() != expected_len as u64 {
        return Ok(false);
    }

    let mut file = File::open(dest).map_err(|e| ImageDownloadError::Io {
        path: dest.to_path_buf(),
        message: e.to_string(),
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| ImageDownloadError::Io {
            path: dest.to_path_buf(),
            message: e.to_string(),
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let hex_buf = encode_sha256_hex_buf(&digest);
    Ok(hex_buf.as_slice() == expected_sha256.as_bytes())
}

/// Atomically write `bytes` to `dest` via a sibling `.part.<pid>.<seq>` file
/// and `hard_link` without ever silently overwriting a different existing file.
///
/// Returns:
/// - `Ok(false)` when newly written
/// - `Ok(true)` when `dest` already existed with identical `expected_sha256` (deduplicated)
/// - `Err(ImageDownloadError::PathConflict)` when `dest` already existed with different content
pub fn atomic_write_no_overwrite(
    dest: &Path,
    bytes: &[u8],
    expected_sha256: &str,
) -> Result<bool, ImageDownloadError> {
    if let Some(parent) = dest.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            fs::create_dir_all(parent).map_err(|e| ImageDownloadError::Io {
                path: parent.to_path_buf(),
                message: e.to_string(),
            })?;
        }
    }

    // Fast path: if destination already exists, check length first and stream-hash
    // without allocating a temp file or reading the full file into memory.
    if dest.exists() {
        if verify_existing_file_matches(dest, bytes.len(), expected_sha256)? {
            return Ok(true);
        }
        return Err(ImageDownloadError::PathConflict {
            path: dest.to_path_buf(),
        });
    }

    let file_name = dest.file_name().and_then(|s| s.to_str()).unwrap_or("image");
    let seq = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!("{file_name}.part.{}.{seq}", std::process::id());
    let tmp_path = dest.with_file_name(tmp_name);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(ImageDownloadError::Io {
            path: tmp_path,
            message: e.to_string(),
        });
    }

    match fs::hard_link(&tmp_path, dest) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp_path);
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp_path);
            if verify_existing_file_matches(dest, bytes.len(), expected_sha256)? {
                Ok(true)
            } else {
                Err(ImageDownloadError::PathConflict {
                    path: dest.to_path_buf(),
                })
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            // Fallback for filesystems without hard links: re-check existence before rename.
            if dest.exists() {
                let _ = fs::remove_file(&tmp_path);
                if verify_existing_file_matches(dest, bytes.len(), expected_sha256)? {
                    Ok(true)
                } else {
                    Err(ImageDownloadError::PathConflict {
                        path: dest.to_path_buf(),
                    })
                }
            } else {
                fs::rename(&tmp_path, dest).map_err(|io_err| {
                    let _ = fs::remove_file(&tmp_path);
                    ImageDownloadError::Io {
                        path: dest.to_path_buf(),
                        message: io_err.to_string(),
                    }
                })?;
                Ok(false)
            }
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp_path);
            Err(ImageDownloadError::Io {
                path: dest.to_path_buf(),
                message: e.to_string(),
            })
        }
    }
}

/// Store verified image bytes in `out_dir` under `<sha256_prefix>.<ext>` with
/// automatic SHA-256 deduplication and full-hash collision fallback.
pub fn store_content_hashed_image(
    out_dir: &Path,
    bytes: &[u8],
    sha256: &str,
    format: ImageFormat,
) -> Result<(PathBuf, bool), ImageDownloadError> {
    let ext = format.extension();
    let prefix = &sha256[..sha256.len().min(CONTENT_HASH_PREFIX_LEN)];
    let primary = out_dir.join(format!("{prefix}.{ext}"));

    match atomic_write_no_overwrite(&primary, bytes, sha256) {
        Ok(deduplicated) => Ok((primary, deduplicated)),
        Err(ImageDownloadError::PathConflict { .. }) => {
            // Prefix collision with a different file: try full 64-char SHA-256 name
            // rather than overwriting the existing file.
            let full = out_dir.join(format!("{sha256}.{ext}"));
            let deduplicated = atomic_write_no_overwrite(&full, bytes, sha256)?;
            Ok((full, deduplicated))
        }
        Err(other) => Err(other),
    }
}

/// Verify and store raw image bytes into `out_dir`, enforcing per-file and
/// cumulative `total_bytes_budget` limits.
#[allow(clippy::too_many_arguments)]
pub fn verify_and_store_image(
    out_dir: &Path,
    bytes: &[u8],
    source_url: &str,
    final_url: &str,
    page_url: Option<&str>,
    limits: &DownloadLimits,
    total_bytes_used: &AtomicUsize,
) -> Result<DownloadedImage, ImageDownloadError> {
    let detected = verify_image_bytes(bytes, limits)?;
    let size = bytes.len();

    // Reserve against cumulative total-bytes budget atomically.
    let mut prev = total_bytes_used.load(Ordering::Acquire);
    loop {
        let next = prev.saturating_add(size);
        if next > limits.max_total_bytes {
            return Err(ImageDownloadError::TotalSizeLimitExceeded {
                total_bytes: next,
                max_total_bytes: limits.max_total_bytes,
            });
        }
        match total_bytes_used.compare_exchange_weak(
            prev,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }

    let sha256 = sha256_hex(bytes);
    let (path, deduplicated) =
        match store_content_hashed_image(out_dir, bytes, &sha256, detected.format) {
            Ok(res) => res,
            Err(err) => {
                total_bytes_used.fetch_sub(size, Ordering::AcqRel);
                return Err(err);
            }
        };

    let fetched_at = unix_secs_to_iso_utc(now_unix_secs() as i64);
    Ok(DownloadedImage {
        source_url: source_url.to_owned(),
        final_url: final_url.to_owned(),
        page_url: page_url.map(str::to_owned),
        fetched_at,
        format: detected.format,
        width: detected.width,
        height: detected.height,
        bytes: size,
        sha256,
        path,
        deduplicated,
        svg_has_script: detected.contains_script,
    })
}

// ---------------------------------------------------------------------------
// Manifest, Sidecar & Ledger Provenance Persistence
// ---------------------------------------------------------------------------

#[inline]
fn write_json_str<W: std::io::Write>(w: &mut W, s: &str) -> std::io::Result<()> {
    serde_json::to_writer(w, s).map_err(std::io::Error::other)
}

#[inline]
fn write_json_opt_str<W: std::io::Write>(w: &mut W, s: Option<&str>) -> std::io::Result<()> {
    match s {
        Some(v) => write_json_str(w, v),
        None => w.write_all(b"null"),
    }
}

#[inline]
fn write_json_opt_u32<W: std::io::Write>(w: &mut W, v: Option<u32>) -> std::io::Result<()> {
    match v {
        Some(n) => write!(w, "{n}"),
        None => w.write_all(b"null"),
    }
}

fn write_downloaded_image_pretty<W: std::io::Write>(
    w: &mut W,
    img: &DownloadedImage,
    indent: &str,
) -> std::io::Result<()> {
    let inner = format!("{indent}  ");
    writeln!(w, "{{")?;
    write!(w, "{inner}\"source_url\": ")?;
    write_json_str(w, &img.source_url)?;
    writeln!(w, ",")?;
    write!(w, "{inner}\"final_url\": ")?;
    write_json_str(w, &img.final_url)?;
    writeln!(w, ",")?;
    write!(w, "{inner}\"page_url\": ")?;
    write_json_opt_str(w, img.page_url.as_deref())?;
    writeln!(w, ",")?;
    write!(w, "{inner}\"fetched_at\": ")?;
    write_json_str(w, &img.fetched_at)?;
    writeln!(w, ",")?;
    write!(w, "{inner}\"format\": ")?;
    write_json_str(w, img.format.as_str())?;
    writeln!(w, ",")?;
    write!(w, "{inner}\"mime_type\": ")?;
    write_json_str(w, img.format.mime_type())?;
    writeln!(w, ",")?;
    write!(w, "{inner}\"width\": ")?;
    write_json_opt_u32(w, img.width)?;
    writeln!(w, ",")?;
    write!(w, "{inner}\"height\": ")?;
    write_json_opt_u32(w, img.height)?;
    writeln!(w, ",")?;
    writeln!(w, "{inner}\"bytes\": {},", img.bytes)?;
    write!(w, "{inner}\"sha256\": ")?;
    write_json_str(w, &img.sha256)?;
    writeln!(w, ",")?;
    write!(w, "{inner}\"path\": ")?;
    let path_str = img.path.to_string_lossy();
    write_json_str(w, &path_str)?;
    writeln!(w, ",")?;
    writeln!(w, "{inner}\"deduplicated\": {},", img.deduplicated)?;
    writeln!(w, "{inner}\"svg_has_script\": {}", img.svg_has_script)?;
    write!(w, "{indent}}}")
}

pub fn write_image_sidecar(img: &DownloadedImage) -> Result<PathBuf, ImageDownloadError> {
    let file_name = img
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let sidecar_path = img.path.with_file_name(format!("{file_name}.meta.json"));
    let mut payload = Vec::with_capacity(512);
    write_downloaded_image_pretty(&mut payload, img, "").map_err(|e| ImageDownloadError::Io {
        path: sidecar_path.clone(),
        message: e.to_string(),
    })?;
    atomic_write_bytes(&sidecar_path, &payload).map_err(|e| ImageDownloadError::Io {
        path: sidecar_path.clone(),
        message: e.to_string(),
    })?;
    Ok(sidecar_path)
}

pub fn write_manifest(
    out_dir: &Path,
    page_url: &str,
    limits: &DownloadLimits,
    images: &[DownloadedImage],
    errors: &[FailedImage],
) -> Result<PathBuf, ImageDownloadError> {
    let manifest_path = out_dir.join("manifest.json");
    let deduplicated_count = images.iter().filter(|i| i.deduplicated).count();
    let total_bytes: usize = images.iter().map(|i| i.bytes).sum();
    let fetched_at = unix_secs_to_iso_utc(now_unix_secs() as i64);

    let mut payload = Vec::with_capacity(512 + images.len() * 420 + errors.len() * 200);
    let ser_res = (|| -> std::io::Result<()> {
        writeln!(&mut payload, "{{")?;
        writeln!(&mut payload, "  \"schema_version\": 1,")?;
        write!(&mut payload, "  \"page_url\": ")?;
        write_json_str(&mut payload, page_url)?;
        writeln!(&mut payload, ",")?;
        write!(&mut payload, "  \"fetched_at\": ")?;
        write_json_str(&mut payload, &fetched_at)?;
        writeln!(&mut payload, ",")?;
        writeln!(&mut payload, "  \"limits\": {{")?;
        writeln!(
            &mut payload,
            "    \"max_bytes_per_file\": {},",
            limits.max_bytes_per_file
        )?;
        writeln!(
            &mut payload,
            "    \"max_total_bytes\": {},",
            limits.max_total_bytes
        )?;
        writeln!(
            &mut payload,
            "    \"max_dimension\": {},",
            limits.max_dimension
        )?;
        writeln!(
            &mut payload,
            "    \"min_dimension\": {},",
            limits.min_dimension
        )?;
        writeln!(
            &mut payload,
            "    \"max_concurrency\": {},",
            limits.max_concurrency
        )?;
        writeln!(&mut payload, "    \"max_images\": {},", limits.max_images)?;
        writeln!(
            &mut payload,
            "    \"reject_svg_scripts\": {}",
            limits.reject_svg_scripts
        )?;
        writeln!(&mut payload, "  }},")?;
        writeln!(&mut payload, "  \"summary\": {{")?;
        writeln!(&mut payload, "    \"downloaded\": {},", images.len())?;
        writeln!(
            &mut payload,
            "    \"deduplicated\": {},",
            deduplicated_count
        )?;
        writeln!(&mut payload, "    \"failed\": {},", errors.len())?;
        writeln!(&mut payload, "    \"total_bytes\": {}", total_bytes)?;
        writeln!(&mut payload, "  }},")?;

        if images.is_empty() {
            writeln!(&mut payload, "  \"images\": [],")?;
        } else {
            writeln!(&mut payload, "  \"images\": [")?;
            for (idx, img) in images.iter().enumerate() {
                payload.extend_from_slice(b"    ");
                write_downloaded_image_pretty(&mut payload, img, "    ")?;
                if idx + 1 < images.len() {
                    writeln!(&mut payload, ",")?;
                } else {
                    writeln!(&mut payload)?;
                }
            }
            writeln!(&mut payload, "  ],")?;
        }

        if errors.is_empty() {
            writeln!(&mut payload, "  \"errors\": []")?;
        } else {
            write!(&mut payload, "  \"errors\": ")?;
            let err_vals: Vec<Value> = errors.iter().map(FailedImage::to_json).collect();
            serde_json::to_writer_pretty(&mut payload, &err_vals).map_err(std::io::Error::other)?;
            writeln!(&mut payload)?;
        }
        write!(&mut payload, "}}")
    })();

    if let Err(e) = ser_res {
        return Err(ImageDownloadError::Io {
            path: manifest_path,
            message: e.to_string(),
        });
    }

    atomic_write_bytes(&manifest_path, &payload).map_err(|e| ImageDownloadError::Io {
        path: manifest_path.clone(),
        message: e.to_string(),
    })?;
    Ok(manifest_path)
}

pub fn append_ledger_provenance(
    ledger_dir: &Path,
    images: &[DownloadedImage],
) -> Result<PathBuf, ImageDownloadError> {
    if !ledger_dir.is_dir() {
        fs::create_dir_all(ledger_dir).map_err(|e| ImageDownloadError::Io {
            path: ledger_dir.to_path_buf(),
            message: e.to_string(),
        })?;
    }
    let log_path = ledger_dir.join("media_provenance.jsonl");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|e| ImageDownloadError::Io {
            path: log_path.clone(),
            message: e.to_string(),
        })?;
    let mut writer = BufWriter::with_capacity(16 * 1024, file);
    for img in images {
        let write_line = (|| -> std::io::Result<()> {
            writer
                .write_all(b"{\"schema_version\":1,\"kind\":\"image_download\",\"fetched_at\":")?;
            write_json_str(&mut writer, &img.fetched_at)?;
            writer.write_all(b",\"page_url\":")?;
            write_json_opt_str(&mut writer, img.page_url.as_deref())?;
            writer.write_all(b",\"source_url\":")?;
            write_json_str(&mut writer, &img.source_url)?;
            writer.write_all(b",\"final_url\":")?;
            write_json_str(&mut writer, &img.final_url)?;
            writer.write_all(b",\"sha256\":\"sha256:")?;
            writer.write_all(img.sha256.as_bytes())?;
            writer.write_all(b"\",\"format\":")?;
            write_json_str(&mut writer, img.format.as_str())?;
            writer.write_all(b",\"width\":")?;
            write_json_opt_u32(&mut writer, img.width)?;
            writer.write_all(b",\"height\":")?;
            write_json_opt_u32(&mut writer, img.height)?;
            write!(writer, ",\"bytes\":{},\"path\":", img.bytes)?;
            let path_str = img.path.to_string_lossy();
            write_json_str(&mut writer, &path_str)?;
            writeln!(
                writer,
                ",\"deduplicated\":{},\"svg_has_script\":{}}}",
                img.deduplicated, img.svg_has_script
            )
        })();
        if let Err(e) = write_line {
            return Err(ImageDownloadError::Io {
                path: log_path,
                message: e.to_string(),
            });
        }
    }
    writer.flush().map_err(|e| ImageDownloadError::Io {
        path: log_path.clone(),
        message: e.to_string(),
    })?;
    Ok(log_path)
}

// ---------------------------------------------------------------------------
// Async Download Execution & CLI Entrypoint
// ---------------------------------------------------------------------------

async fn try_fetch_url(
    client: &HttpClient,
    source_url: &str,
    page_url: Option<&str>,
    out_dir: &Path,
    limits: &DownloadLimits,
    total_bytes_used: &AtomicUsize,
    write_sidecar: bool,
) -> Result<DownloadedImage, FailedImage> {
    let mut req = HttpRequest::new("GET", source_url)
        .header("User-Agent", DEFAULT_USER_AGENT)
        .header(
            "Accept",
            "image/avif,image/webp,image/png,image/jpeg,image/gif,image/svg+xml,*/*;q=0.5",
        );
    if let Some(referer) = page_url {
        req = req.header("Referer", referer);
    }

    let resp = client.request(req).await.map_err(|err| FailedImage {
        source_url: source_url.to_owned(),
        error: ImageDownloadError::Transport {
            url: source_url.to_owned(),
            message: err.message,
        },
    })?;

    if !(200..300).contains(&resp.status) {
        return Err(FailedImage {
            source_url: source_url.to_owned(),
            error: ImageDownloadError::HttpStatus {
                url: source_url.to_owned(),
                status: resp.status,
            },
        });
    }

    let downloaded = verify_and_store_image(
        out_dir,
        &resp.body,
        source_url,
        &resp.final_url,
        page_url,
        limits,
        total_bytes_used,
    )
    .map_err(|error| FailedImage {
        source_url: source_url.to_owned(),
        error,
    })?;

    if write_sidecar {
        write_image_sidecar(&downloaded).map_err(|error| FailedImage {
            source_url: source_url.to_owned(),
            error,
        })?;
    }

    Ok(downloaded)
}

#[allow(clippy::too_many_arguments)]
async fn fetch_single_image(
    client: Arc<HttpClient>,
    source_url: String,
    fallback_urls: Vec<String>,
    page_url: Arc<Option<String>>,
    out_dir: Arc<PathBuf>,
    limits: Arc<DownloadLimits>,
    total_bytes_used: Arc<AtomicUsize>,
    write_sidecar: bool,
) -> Result<DownloadedImage, FailedImage> {
    let primary_err = match try_fetch_url(
        &client,
        &source_url,
        page_url.as_deref(),
        &out_dir,
        &limits,
        &total_bytes_used,
        write_sidecar,
    )
    .await
    {
        Ok(img) => return Ok(img),
        Err(err) => err,
    };

    // Never bypass hard policy/budget errors with fallbacks.
    if matches!(
        primary_err.error,
        ImageDownloadError::TotalSizeLimitExceeded { .. }
            | ImageDownloadError::SvgScriptRejected
            | ImageDownloadError::PathConflict { .. }
    ) {
        return Err(primary_err);
    }

    for fb_url in &fallback_urls {
        if let Ok(img) = try_fetch_url(
            &client,
            fb_url,
            page_url.as_deref(),
            &out_dir,
            &limits,
            &total_bytes_used,
            write_sidecar,
        )
        .await
        {
            return Ok(img);
        }
    }

    Err(primary_err)
}

/// Entry point for `rscr images <URL>`.
pub fn run(args: ImagesArgs) -> Result<(), String> {
    validate_base_url(&args.url, "url")?;
    if args.timeout == 0 {
        return Err(typed_error(
            "invalid_request",
            "timeout must be positive",
            "Set --timeout to a positive number of seconds",
        ));
    }
    if args.concurrency == 0 {
        return Err(typed_error(
            "invalid_request",
            "concurrency must be at least 1",
            "Set --concurrency to a positive integer",
        ));
    }
    if args.max_bytes == 0 || args.max_total_bytes == 0 || args.max_dimension == 0 {
        return Err(typed_error(
            "invalid_request",
            "size and dimension limits must be positive",
            "Pass positive values for --max-bytes, --max-total-bytes, and --max-dimension",
        ));
    }

    let limits = Arc::new(DownloadLimits {
        max_bytes_per_file: args.max_bytes,
        max_total_bytes: args.max_total_bytes,
        max_dimension: args.max_dimension,
        min_dimension: args.min_dimension,
        max_concurrency: args.concurrency,
        max_images: args.max_images,
        reject_svg_scripts: args.reject_svg_scripts,
    });

    let should_download = args.download || args.out.is_some();
    let out_dir = args.out.unwrap_or_else(|| PathBuf::from("images"));
    let should_record_ledger = args.record_ledger || args.ledger_store.is_some();

    let mut http_opts = HttpOptions {
        direct: args.direct,
        proxy: args.proxy.clone(),
        ca_bundle: args.ca_bundle.clone(),
        timeout: Duration::from_secs(args.timeout),
        // Allow 1 extra byte so oversized payloads trigger FileSizeLimitExceeded cleanly.
        max_body_bytes: limits.max_bytes_per_file.saturating_add(1),
        ..Default::default()
    };
    crate::policy::guard_http(&mut http_opts);

    let client = Arc::new(HttpClient::new(http_opts).map_err(|err| {
        typed_error(
            err.kind.as_str(),
            &err.message,
            "Check network/proxy/TLS settings",
        )
    })?);

    let rt = if limits.max_concurrency > 1 && should_download {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(limits.max_concurrency.clamp(2, 4))
            .enable_all()
            .build()
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    }
    .map_err(|e| typed_error("transport", e.to_string(), "Check async runtime"))?;

    let output = rt.block_on(async {
        let req = HttpRequest::new("GET", &args.url)
            .header("User-Agent", DEFAULT_USER_AGENT)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,image/avif,image/webp,image/png,image/jpeg,image/gif,image/svg+xml,*/*;q=0.8",
            );
        let resp = client.request(req).await.map_err(|err| {
            typed_error(
                err.kind.as_str(),
                &err.message,
                "Verify the target URL is reachable",
            )
        })?;

        if !(200..300).contains(&resp.status) {
            return Err(typed_error(
                "http_status",
                format!("target URL returned HTTP {}", resp.status),
                "Verify the URL is public and reachable",
            ));
        }

        // Case 1: Target URL itself returned a verified image directly.
        if let Ok(detected) = detect_image_format(&resp.body) {
            if !should_download {
                return Ok(json!({
                    "schema_version": 1,
                    "url": resp.final_url,
                    "mode": "discover",
                    "direct_image": true,
                    "format": detected.format.as_str(),
                    "width": detected.width,
                    "height": detected.height,
                    "bytes": resp.body.len(),
                    "svg_has_script": detected.contains_script,
                    "candidates": [
                        ImageCandidate {
                            url: resp.final_url.clone(),
                            source: CandidateSource::Direct,
                            score: CandidateSource::Direct.base_score(),
                            width_hint: detected.width,
                            density_hint: None,
                            alt: None,
                            fallback_urls: Vec::new(),
                        }.to_json()
                    ]
                }));
            }

            let total_bytes = Arc::new(AtomicUsize::new(0));
            let img = verify_and_store_image(
                &out_dir,
                &resp.body,
                &args.url,
                &resp.final_url,
                None,
                &limits,
                &total_bytes,
            )
            .map_err(|e| {
                typed_error(
                    e.kind(),
                    e.to_string(),
                    "Check image format, dimensions, and configured limits",
                )
            })?;
            if args.sidecar {
                write_image_sidecar(&img)
                    .map_err(|e| typed_error(e.kind(), e.to_string(), "Check output directory"))?;
            }
            let images = vec![img];
            let errors = Vec::new();
            let manifest_path = write_manifest(&out_dir, &resp.final_url, &limits, &images, &errors)
                .map_err(|e| typed_error(e.kind(), e.to_string(), "Check output directory"))?;
            let ledger_path = if should_record_ledger {
                let dir = crate::ledger::resolve_store_dir(args.ledger_store.clone());
                Some(
                    append_ledger_provenance(&dir, &images)
                        .map_err(|e| typed_error(e.kind(), e.to_string(), "Check ledger directory"))?,
                )
            } else {
                None
            };
            return Ok(json!({
                "schema_version": 1,
                "url": resp.final_url,
                "mode": "download",
                "out_dir": out_dir.display().to_string(),
                "manifest": manifest_path.display().to_string(),
                "ledger_provenance": ledger_path.map(|p| p.display().to_string()),
                "summary": {
                    "downloaded": images.len(),
                    "deduplicated": images.iter().filter(|i| i.deduplicated).count(),
                    "failed": 0,
                    "total_bytes": images.iter().map(|i| i.bytes).sum::<usize>(),
                },
                "images": images.iter().map(DownloadedImage::to_json).collect::<Vec<_>>(),
                "errors": [],
            }));
        }

        // Case 2: HTML page -> extract and rank candidate image URLs.
        let html = decode_response_text(&resp);
        let candidates = extract_image_candidates_from_html(&html, &resp.final_url).map_err(|e| {
            typed_error(
                e.kind(),
                e.to_string(),
                "Provide a valid HTTP(S) webpage or direct image URL",
            )
        })?;

        if !should_download {
            return Ok(json!({
                "schema_version": 1,
                "url": resp.final_url,
                "mode": "discover",
                "direct_image": false,
                "count": candidates.len(),
                "candidates": candidates.iter().map(ImageCandidate::to_json).collect::<Vec<_>>(),
            }));
        }

        if !out_dir.is_dir() {
            fs::create_dir_all(&out_dir)
                .map_err(|e| typed_error("io_error", e.to_string(), "Check output directory"))?;
        }

        let selected: Vec<ImageCandidate> = candidates.into_iter().take(limits.max_images).collect();
        let semaphore = Arc::new(Semaphore::new(limits.max_concurrency));
        let total_bytes = Arc::new(AtomicUsize::new(0));
        let shared_out_dir = Arc::new(out_dir.clone());
        let shared_page_url = Arc::new(Some(resp.final_url.clone()));
        let mut handles = Vec::with_capacity(selected.len());

        for cand in selected {
            let sem = Arc::clone(&semaphore);
            let client = Arc::clone(&client);
            let limits = Arc::clone(&limits);
            let total_bytes = Arc::clone(&total_bytes);
            let out_dir = Arc::clone(&shared_out_dir);
            let page_url = Arc::clone(&shared_page_url);
            let write_sidecar = args.sidecar;

            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.expect("semaphore closed");
                fetch_single_image(
                    client,
                    cand.url,
                    cand.fallback_urls,
                    page_url,
                    out_dir,
                    limits,
                    total_bytes,
                    write_sidecar,
                )
                .await
            }));
        }

        let mut images = Vec::new();
        let mut errors = Vec::new();
        for handle in handles {
            match handle.await {
                Ok(Ok(img)) => images.push(img),
                Ok(Err(failed)) => errors.push(failed),
                Err(join_err) => errors.push(FailedImage {
                    source_url: String::new(),
                    error: ImageDownloadError::Transport {
                        url: String::new(),
                        message: join_err.to_string(),
                    },
                }),
            }
        }

        let manifest_path = write_manifest(&out_dir, &resp.final_url, &limits, &images, &errors)
            .map_err(|e| typed_error(e.kind(), e.to_string(), "Check output directory"))?;
        let ledger_path = if should_record_ledger && !images.is_empty() {
            let dir = crate::ledger::resolve_store_dir(args.ledger_store.clone());
            Some(
                append_ledger_provenance(&dir, &images)
                    .map_err(|e| typed_error(e.kind(), e.to_string(), "Check ledger directory"))?,
            )
        } else {
            None
        };

        Ok(json!({
            "schema_version": 1,
            "url": resp.final_url,
            "mode": "download",
            "out_dir": out_dir.display().to_string(),
            "manifest": manifest_path.display().to_string(),
            "ledger_provenance": ledger_path.map(|p| p.display().to_string()),
            "summary": {
                "downloaded": images.len(),
                "deduplicated": images.iter().filter(|i| i.deduplicated).count(),
                "failed": errors.len(),
                "total_bytes": images.iter().map(|i| i.bytes).sum::<usize>(),
            },
            "images": images.iter().map(DownloadedImage::to_json).collect::<Vec<_>>(),
            "errors": errors.iter().map(FailedImage::to_json).collect::<Vec<_>>(),
        }))
    })?;

    println!(
        "{}",
        serde_json::to_string_pretty(&output).unwrap_or_else(|_| output.to_string())
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_png(width: u32, height: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        buf.extend_from_slice(&13u32.to_be_bytes()); // IHDR length
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf.extend_from_slice(&[8, 2, 0, 0, 0]); // bit depth, color type, etc.
        buf.extend_from_slice(&[0, 0, 0, 0]); // dummy CRC
        buf
    }

    fn make_jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut buf = vec![0xFF, 0xD8]; // SOI
                                        // APP0 segment (length 16)
        buf.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        buf.extend_from_slice(b"JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00");
        // SOF0 segment (length 11: 2 len + 1 precision + 2 height + 2 width + 4 rest)
        buf.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        buf.extend_from_slice(&height.to_be_bytes());
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&[0x01, 0x01, 0x11, 0x00]);
        // EOI
        buf.extend_from_slice(&[0xFF, 0xD9]);
        buf
    }

    fn make_gif(width: u16, height: u16) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"GIF89a");
        buf.extend_from_slice(&width.to_le_bytes());
        buf.extend_from_slice(&height.to_le_bytes());
        buf.extend_from_slice(&[0x00, 0x00, 0x00, 0x3B]);
        buf
    }

    fn make_webp_vp8x(width: u32, height: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&22u32.to_le_bytes());
        buf.extend_from_slice(b"WEBP");
        buf.extend_from_slice(b"VP8X");
        buf.extend_from_slice(&10u32.to_le_bytes());
        buf.extend_from_slice(&[0, 0, 0, 0]); // flags
        let wm1 = width - 1;
        let hm1 = height - 1;
        buf.extend_from_slice(&[
            (wm1 & 0xFF) as u8,
            ((wm1 >> 8) & 0xFF) as u8,
            ((wm1 >> 16) & 0xFF) as u8,
        ]);
        buf.extend_from_slice(&[
            (hm1 & 0xFF) as u8,
            ((hm1 >> 8) & 0xFF) as u8,
            ((hm1 >> 16) & 0xFF) as u8,
        ]);
        buf
    }

    fn make_webp_vp8l(width: u32, height: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&17u32.to_le_bytes());
        buf.extend_from_slice(b"WEBP");
        buf.extend_from_slice(b"VP8L");
        buf.extend_from_slice(&5u32.to_le_bytes());
        buf.push(0x2F);
        let bits = (width - 1) | ((height - 1) << 14);
        buf.extend_from_slice(&bits.to_le_bytes());
        buf
    }

    fn make_bmp(width: i32, height: i32) -> Vec<u8> {
        let mut buf = vec![0u8; 54];
        buf[0..2].copy_from_slice(b"BM");
        buf[2..6].copy_from_slice(&54u32.to_le_bytes());
        buf[14..18].copy_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
        buf[18..22].copy_from_slice(&width.to_le_bytes());
        buf[22..26].copy_from_slice(&height.to_le_bytes());
        buf
    }

    fn make_webp_vp8_lossy(width: u16, height: u16) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&22u32.to_le_bytes());
        buf.extend_from_slice(b"WEBP");
        buf.extend_from_slice(b"VP8 ");
        buf.extend_from_slice(&10u32.to_le_bytes());
        buf.extend_from_slice(&[0x00, 0x00, 0x00]); // 3-byte frame tag
        buf.extend_from_slice(&[0x9D, 0x01, 0x2A]); // VP8 start code
        buf.extend_from_slice(&(width & 0x3FFF).to_le_bytes());
        buf.extend_from_slice(&(height & 0x3FFF).to_le_bytes());
        buf
    }

    fn make_ico(width: u8, height: u8) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0x00, 0x00, 0x01, 0x00]); // ICONDIR reserved + type=1
        buf.extend_from_slice(&1u16.to_le_bytes()); // count = 1
                                                    // 16-byte ICONDIRENTRY
        buf.push(width);
        buf.push(height);
        buf.extend_from_slice(&[0u8; 14]);
        buf
    }

    fn make_avif(width: u32, height: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        // ftyp box (24 bytes): major = avif, minor = 0, compatible = mif1
        buf.extend_from_slice(&24u32.to_be_bytes());
        buf.extend_from_slice(b"ftyp");
        buf.extend_from_slice(b"avif");
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.extend_from_slice(b"mif1");
        buf.extend_from_slice(b"miaf");
        // ispe box (20 bytes)
        buf.extend_from_slice(&20u32.to_be_bytes());
        buf.extend_from_slice(b"ispe");
        buf.extend_from_slice(&0u32.to_be_bytes()); // version + flags
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let seq = PART_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling_media_download_{label}_{}_{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn detects_magic_bytes_and_dimensions_across_formats() {
        let png = detect_image_format(&make_png(640, 480)).unwrap();
        assert_eq!(png.format, ImageFormat::Png);
        assert_eq!((png.width, png.height), (Some(640), Some(480)));
        assert!(!png.contains_script);

        let jpg = detect_image_format(&make_jpeg(1920, 1080)).unwrap();
        assert_eq!(jpg.format, ImageFormat::Jpeg);
        assert_eq!((jpg.width, jpg.height), (Some(1920), Some(1080)));

        let gif = detect_image_format(&make_gif(320, 240)).unwrap();
        assert_eq!(gif.format, ImageFormat::Gif);
        assert_eq!((gif.width, gif.height), (Some(320), Some(240)));

        let webp_x = detect_image_format(&make_webp_vp8x(800, 600)).unwrap();
        assert_eq!(webp_x.format, ImageFormat::WebP);
        assert_eq!((webp_x.width, webp_x.height), (Some(800), Some(600)));

        let webp_l = detect_image_format(&make_webp_vp8l(256, 128)).unwrap();
        assert_eq!(webp_l.format, ImageFormat::WebP);
        assert_eq!((webp_l.width, webp_l.height), (Some(256), Some(128)));

        let webp_lossy = detect_image_format(&make_webp_vp8_lossy(1024, 768)).unwrap();
        assert_eq!(webp_lossy.format, ImageFormat::WebP);
        assert_eq!(
            (webp_lossy.width, webp_lossy.height),
            (Some(1024), Some(768))
        );

        let ico = detect_image_format(&make_ico(0, 0)).unwrap();
        assert_eq!(ico.format, ImageFormat::Ico);
        assert_eq!((ico.width, ico.height), (Some(256), Some(256)));

        let bmp = detect_image_format(&make_bmp(512, -384)).unwrap();
        assert_eq!(bmp.format, ImageFormat::Bmp);
        assert_eq!((bmp.width, bmp.height), (Some(512), Some(384)));

        let avif = detect_image_format(&make_avif(1280, 720)).unwrap();
        assert_eq!(avif.format, ImageFormat::Avif);
        assert_eq!((avif.width, avif.height), (Some(1280), Some(720)));

        let svg = detect_image_format(
            br#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="80"><rect width="120" height="80"/></svg>"#,
        )
        .unwrap();
        assert_eq!(svg.format, ImageFormat::Svg);
        assert_eq!((svg.width, svg.height), (Some(120), Some(80)));
        assert!(!svg.contains_script);
    }

    #[test]
    fn rejects_html_json_text_and_empty_bodies_masquerading_as_images() {
        assert_eq!(detect_image_format(b""), Err(ImageDownloadError::EmptyBody));

        let html_err =
            detect_image_format(b"<!DOCTYPE html><html><head><title>403 Forbidden</title></head><body>Denied</body></html>");
        assert!(matches!(
            html_err,
            Err(ImageDownloadError::NotAnImage {
                detected_hint: Some(ref hint),
                ..
            }) if hint == "html"
        ));

        let json_err = detect_image_format(br#"{"error":"rate_limited"}"#);
        assert!(matches!(
            json_err,
            Err(ImageDownloadError::NotAnImage {
                detected_hint: Some(ref hint),
                ..
            }) if hint == "json"
        ));

        let text_err = detect_image_format(b"404 Not Found");
        assert!(matches!(
            text_err,
            Err(ImageDownloadError::NotAnImage {
                detected_hint: Some(ref hint),
                ..
            }) if hint == "text"
        ));
    }

    #[test]
    fn rejects_1x1_tracking_pixel_placeholder() {
        let pixel = make_gif(1, 1);
        let limits = DownloadLimits::default();
        let err = verify_image_bytes(&pixel, &limits).unwrap_err();
        assert_eq!(
            err,
            ImageDownloadError::PlaceholderImage {
                width: 1,
                height: 1,
                min_dimension: DEFAULT_MIN_DIMENSION,
            }
        );
    }

    #[test]
    fn detects_svg_active_script_vectors_without_false_positives() {
        assert!(svg_contains_script(
            r#"<svg><script>alert(1)</script></svg>"#
        ));
        assert!(svg_contains_script(
            r#"<svg onload="alert(1)"><circle r="10"/></svg>"#
        ));
        assert!(svg_contains_script(
            r#"<svg><a xlink:href="javascript:alert(1)"><text>x</text></a></svg>"#
        ));
        assert!(svg_contains_script(
            r#"<svg><foreignObject width="100" height="100"><div>x</div></foreignObject></svg>"#
        ));
        // Benign SVG containing words like `version=` or `polygon` must NOT false-positive.
        assert!(!svg_contains_script(
            r#"<svg xmlns="http://www.w3.org/2000/svg" version="1.1" viewBox="0 0 64 64"><polygon points="0,0 64,0 32,64"/></svg>"#
        ));

        let dangerous =
            br#"<svg width="64" height="64" onerror="x()"><rect width="64" height="64"/></svg>"#;
        let detected = detect_image_format(dangerous).unwrap();
        assert_eq!(detected.format, ImageFormat::Svg);
        assert!(detected.contains_script);

        let strict = DownloadLimits {
            reject_svg_scripts: true,
            ..Default::default()
        };
        assert_eq!(
            verify_image_bytes(dangerous, &strict),
            Err(ImageDownloadError::SvgScriptRejected)
        );
    }

    #[test]
    fn enforces_file_size_dimension_and_total_bytes_limits() {
        let png = make_png(300, 200);
        let tiny_file_limit = DownloadLimits {
            max_bytes_per_file: 16,
            ..Default::default()
        };
        assert!(matches!(
            verify_image_bytes(&png, &tiny_file_limit),
            Err(ImageDownloadError::FileSizeLimitExceeded { .. })
        ));

        let bomb = make_png(20_000, 20_000);
        assert!(matches!(
            verify_image_bytes(&bomb, &DownloadLimits::default()),
            Err(ImageDownloadError::DimensionLimitExceeded {
                width: 20_000,
                height: 20_000,
                max_dimension: DEFAULT_MAX_DIMENSION,
            })
        ));

        let dir = unique_temp_dir("total_limit");
        let limits = DownloadLimits {
            max_total_bytes: png.len() + 5,
            ..Default::default()
        };
        let used = AtomicUsize::new(0);
        let first = verify_and_store_image(
            &dir,
            &png,
            "https://example.com/a.png",
            "https://example.com/a.png",
            None,
            &limits,
            &used,
        )
        .unwrap();
        assert!(!first.deduplicated);

        let second = verify_and_store_image(
            &dir,
            &png,
            "https://example.com/b.png",
            "https://example.com/b.png",
            None,
            &limits,
            &used,
        );
        assert!(matches!(
            second,
            Err(ImageDownloadError::TotalSizeLimitExceeded { .. })
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_deduplication_and_atomic_no_overwrite_safety() {
        let dir = unique_temp_dir("dedup_and_conflict");
        let png = make_png(120, 90);
        let sha = sha256_hex(&png);
        let used = AtomicUsize::new(0);
        let limits = DownloadLimits::default();

        let first = verify_and_store_image(
            &dir,
            &png,
            "https://example.com/1.png",
            "https://example.com/1.png",
            Some("https://example.com/page"),
            &limits,
            &used,
        )
        .unwrap();
        assert!(!first.deduplicated);
        assert_eq!(first.sha256, sha);
        assert!(first.path.exists());

        let second = verify_and_store_image(
            &dir,
            &png,
            "https://example.com/2.png",
            "https://example.com/2.png",
            Some("https://example.com/page"),
            &limits,
            &used,
        )
        .unwrap();
        assert!(second.deduplicated);
        assert_eq!(second.path, first.path);

        // Atomic no-overwrite: pre-existing different file at exact target path must NOT be overwritten.
        let conflict_path = dir.join("occupied.png");
        fs::write(&conflict_path, b"different-existing-content").unwrap();
        let conflict = atomic_write_no_overwrite(&conflict_path, &png, &sha);
        assert_eq!(
            conflict,
            Err(ImageDownloadError::PathConflict {
                path: conflict_path.clone()
            })
        );
        assert_eq!(
            fs::read(&conflict_path).unwrap(),
            b"different-existing-content"
        );

        // Ensure no leftover `.part.*` files remain in the directory.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".part."))
            .collect();
        assert!(leftovers.is_empty(), "leftover part files: {leftovers:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_and_ranks_srcset_lazy_load_ogp_and_relative_urls() {
        let html = r#"<!DOCTYPE html>
        <html>
        <head>
            <meta property="og:image" content="/meta/og-hero.jpg">
            <meta name="twitter:image" content="https://cdn.example.com/tw-card.png">
        </head>
        <body>
            <picture>
                <source srcset="https://cdn.example.com/photo-400.webp 400w, https://cdn.example.com/photo-1600.webp 1600w">
                <img src="data:image/gif;base64,R0lGODlhAQABAAAAACw=" data-original="/images/lazy-full.png" alt="Hero">
            </picture>
            <img src="relative/thumb.jpg" srcset="relative/small.jpg 1x, relative/retina.jpg 2x">
            <img src="/meta/og-hero.jpg">
        </body>
        </html>"#;

        let candidates =
            extract_image_candidates_from_html(html, "https://example.com/blog/post/").unwrap();
        let urls: Vec<&str> = candidates.iter().map(|c| c.url.as_str()).collect();

        // Highest-resolution srcset entries selected (1600w over 400w; 2x over 1x).
        assert!(urls.contains(&"https://cdn.example.com/photo-1600.webp"));
        assert!(!urls.contains(&"https://cdn.example.com/photo-400.webp"));
        assert!(urls.contains(&"https://example.com/blog/post/relative/retina.jpg"));
        assert!(!urls.contains(&"https://example.com/blog/post/relative/small.jpg"));

        // Lazy-load original, OGP, and Twitter images resolved against page URL.
        assert!(urls.contains(&"https://example.com/images/lazy-full.png"));
        assert!(urls.contains(&"https://example.com/meta/og-hero.jpg"));
        assert!(urls.contains(&"https://cdn.example.com/tw-card.png"));

        // `data:` URIs filtered out.
        assert!(!urls.iter().any(|u| u.starts_with("data:")));

        // Deduplicated: `/meta/og-hero.jpg` appears once and keeps higher-priority OgImage source.
        let og_entries: Vec<_> = candidates
            .iter()
            .filter(|c| c.url == "https://example.com/meta/og-hero.jpg")
            .collect();
        assert_eq!(og_entries.len(), 1);
        assert_eq!(og_entries[0].source, CandidateSource::OgImage);

        // Highest-res srcset (1600w) ranks ahead of plain `<img src>`.
        let pos_srcset = urls
            .iter()
            .position(|u| *u == "https://cdn.example.com/photo-1600.webp")
            .unwrap();
        let pos_thumb = urls
            .iter()
            .position(|u| *u == "https://example.com/blog/post/relative/thumb.jpg")
            .unwrap();
        assert!(pos_srcset < pos_thumb);
    }

    #[test]
    fn writes_manifest_sidecar_and_ledger_provenance() {
        let dir = unique_temp_dir("provenance");
        let ledger_dir = unique_temp_dir("ledger_prov");
        let png = make_png(256, 256);
        let used = AtomicUsize::new(0);
        let limits = DownloadLimits::default();

        let img = verify_and_store_image(
            &dir,
            &png,
            "https://example.com/pic.png",
            "https://cdn.example.com/pic.png",
            Some("https://example.com/article"),
            &limits,
            &used,
        )
        .unwrap();

        let sidecar = write_image_sidecar(&img).unwrap();
        assert!(sidecar.exists());
        let sidecar_val: Value =
            serde_json::from_str(&fs::read_to_string(&sidecar).unwrap()).unwrap();
        assert_eq!(sidecar_val["sha256"], img.sha256);
        assert_eq!(sidecar_val["format"], "png");

        let manifest = write_manifest(
            &dir,
            "https://example.com/article",
            &limits,
            std::slice::from_ref(&img),
            &[],
        )
        .unwrap();
        let manifest_val: Value =
            serde_json::from_str(&fs::read_to_string(&manifest).unwrap()).unwrap();
        assert_eq!(manifest_val["schema_version"], 1);
        assert_eq!(manifest_val["summary"]["downloaded"], 1);
        assert_eq!(manifest_val["images"][0]["sha256"], img.sha256);

        let log_path = append_ledger_provenance(&ledger_dir, std::slice::from_ref(&img)).unwrap();
        let log_raw = fs::read_to_string(&log_path).unwrap();
        let entry: Value = serde_json::from_str(log_raw.trim()).unwrap();
        assert_eq!(entry["kind"], "image_download");
        assert_eq!(entry["sha256"], format!("sha256:{}", img.sha256));

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&ledger_dir);
    }

    #[test]
    fn mock_http_download_verifies_magic_bytes_dedup_and_rejects_html_masquerading_as_jpg() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let png_bytes = make_png(320, 200);
        let pixel_bytes = make_gif(1, 1);
        let png_for_server = png_bytes.clone();
        let pixel_for_server = pixel_bytes.clone();

        let server = thread::spawn(move || {
            // Handle 5 requests: page + 4 image candidates.
            for _ in 0..5 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 2048];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let path = req_str
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let (content_type, body): (&str, Vec<u8>) = match path {
                    "/gallery" => (
                        "text/html; charset=utf-8",
                        br#"<!DOCTYPE html><html><body>
                            <img src="/real.png" alt="Real">
                            <img data-src="/dup.png" alt="Dup">
                            <img src="/fake.jpg" alt="Fake">
                            <img src="/pixel.gif" alt="Pixel">
                        </body></html>"#
                            .to_vec(),
                    ),
                    "/real.png" | "/dup.png" => {
                        ("application/octet-stream", png_for_server.clone())
                    }
                    "/fake.jpg" => (
                        "image/jpeg",
                        b"<!DOCTYPE html><html><body>403 Access Denied</body></html>".to_vec(),
                    ),
                    "/pixel.gif" => ("image/gif", pixel_for_server.clone()),
                    _ => ("text/plain", b"not found".to_vec()),
                };

                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });

        let out_dir = unique_temp_dir("mock_http_e2e");
        let ledger_dir = unique_temp_dir("mock_http_ledger");
        let url = format!("http://{addr}/gallery");

        let args = ImagesArgs {
            url,
            download: true,
            out: Some(out_dir.clone()),
            sidecar: true,
            record_ledger: true,
            ledger_store: Some(ledger_dir.clone()),
            max_images: 10,
            max_bytes: DEFAULT_MAX_BYTES_PER_FILE,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_dimension: DEFAULT_MAX_DIMENSION,
            min_dimension: DEFAULT_MIN_DIMENSION,
            concurrency: 2,
            reject_svg_scripts: false,
            timeout: 10,
            direct: true,
            proxy: None,
            ca_bundle: None,
        };

        run(args).expect("rscr images mock run succeeds");
        let _ = server.join();

        let manifest_raw = fs::read_to_string(out_dir.join("manifest.json")).unwrap();
        let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
        assert_eq!(manifest["summary"]["downloaded"], 2);
        assert_eq!(manifest["summary"]["deduplicated"], 1);
        assert_eq!(manifest["summary"]["failed"], 2);

        let error_kinds: Vec<&str> = manifest["errors"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["error"]["kind"].as_str())
            .collect();
        assert!(error_kinds.contains(&"not_an_image"));
        assert!(error_kinds.contains(&"placeholder_image"));

        // Verify SHA-256 file exists and matches png_bytes.
        let expected_sha = sha256_hex(&png_bytes);
        let stored_path = out_dir.join(format!("{}.png", &expected_sha[..CONTENT_HASH_PREFIX_LEN]));
        assert_eq!(fs::read(&stored_path).unwrap(), png_bytes);

        // Verify ledger provenance file was appended.
        let ledger_log = fs::read_to_string(ledger_dir.join("media_provenance.jsonl")).unwrap();
        assert_eq!(ledger_log.lines().count(), 2);

        let _ = fs::remove_dir_all(&out_dir);
        let _ = fs::remove_dir_all(&ledger_dir);
    }

    #[test]
    fn srcset_retains_fallback_urls_and_downloads_fallback_when_primary_fails() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let html_extract = r#"
            <html><body>
              <img srcset="https://cdn.example.com/img-400.png 400w,
                           https://cdn.example.com/img-1600.png 1600w,
                           https://cdn.example.com/img-800.png 800w"
                   alt="Hero">
            </body></html>
        "#;
        let cands =
            extract_image_candidates_from_html(html_extract, "https://example.com/post").unwrap();
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].url, "https://cdn.example.com/img-1600.png");
        assert_eq!(
            cands[0].fallback_urls,
            vec![
                "https://cdn.example.com/img-800.png".to_owned(),
                "https://cdn.example.com/img-400.png".to_owned(),
            ]
        );

        // End-to-end mock HTTP: primary 1600w URL returns 404, 800w fallback succeeds.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let fallback_png = make_png(800, 600);
        let fallback_png_srv = fallback_png.clone();

        let server = thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let path = req_str
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let (status, content_type, body): (&str, &str, Vec<u8>) = match path {
                    "/page" => (
                        "200 OK",
                        "text/html; charset=utf-8",
                        b"<html><body><img srcset=\"/hi.png 1600w, /med.png 800w\"></body></html>"
                            .to_vec(),
                    ),
                    "/hi.png" => ("404 Not Found", "text/plain", b"missing".to_vec()),
                    "/med.png" => ("200 OK", "image/png", fallback_png_srv.clone()),
                    _ => ("404 Not Found", "text/plain", b"not found".to_vec()),
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });

        let out_dir = unique_temp_dir("srcset_fallback_e2e");
        let args = ImagesArgs {
            url: format!("http://{addr}/page"),
            download: true,
            out: Some(out_dir.clone()),
            sidecar: false,
            record_ledger: false,
            ledger_store: None,
            max_images: 5,
            max_bytes: DEFAULT_MAX_BYTES_PER_FILE,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_dimension: DEFAULT_MAX_DIMENSION,
            min_dimension: DEFAULT_MIN_DIMENSION,
            concurrency: 2,
            reject_svg_scripts: false,
            timeout: 10,
            direct: true,
            proxy: None,
            ca_bundle: None,
        };

        run(args).expect("fallback download succeeds");
        let _ = server.join();

        let manifest_raw = fs::read_to_string(out_dir.join("manifest.json")).unwrap();
        let manifest: Value = serde_json::from_str(&manifest_raw).unwrap();
        assert_eq!(manifest["summary"]["downloaded"], 1);
        assert_eq!(manifest["summary"]["failed"], 0);
        assert_eq!(
            manifest["images"][0]["source_url"],
            format!("http://{addr}/med.png")
        );

        let _ = fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn single_pass_handles_late_base_tag_and_fast_path_urls() {
        let html = r#"
            <html>
              <head>
                <meta property="OG:IMAGE" content="og/card.png">
                <base href="https://assets.example.com/v2/">
              </head>
              <body>
                <img src="/root/logo.png" alt="Logo">
                <img src="gallery/pic.jpg" alt="Pic">
                <img src="../up/other.jpg" alt="Up">
                <img src="DATA:image/png;base64,AAAA">
              </body>
            </html>
        "#;
        let cands = extract_image_candidates_from_html(html, "https://example.com/blog/index.html")
            .unwrap();
        let urls: Vec<&str> = cands.iter().map(|c| c.url.as_str()).collect();
        assert!(urls.contains(&"https://assets.example.com/v2/og/card.png"));
        assert!(urls.contains(&"https://assets.example.com/root/logo.png"));
        assert!(urls.contains(&"https://assets.example.com/v2/gallery/pic.jpg"));
        assert!(urls.contains(&"https://assets.example.com/up/other.jpg"));
        assert_eq!(urls.len(), 4);
    }

    #[test]
    fn svg_single_pass_scanner_edge_cases_and_atomic_length_mismatch_conflict() {
        assert!(svg_contains_script("<svg><SCRIPT>alert(1)</SCRIPT></svg>"));
        assert!(svg_contains_script(
            "<svg><FoReIgNoBjEcT></FoReIgNoBjEcT></svg>"
        ));
        assert!(svg_contains_script(
            "<svg><a href=\"JaVaScRiPt:alert(1)\"/></svg>"
        ));
        assert!(svg_contains_script("<svg/OnLoad = \"alert(1)\"/>"));
        assert!(!svg_contains_script(
            "<svg width=\"100\" height=\"50\"><g class=\"icon-layer\"><rect fill=\"orange\" stroke-linejoin=\"round\"/></g></svg>"
        ));

        let dir = unique_temp_dir("atomic_len_conflict");
        let target = dir.join("conflict.png");
        let a = make_png(32, 32);
        let mut b = make_png(64, 64);
        b.extend_from_slice(&[0u8; 128]);
        let sha_a = sha256_hex(&a);
        let sha_b = sha256_hex(&b);

        assert!(!atomic_write_no_overwrite(&target, &a, &sha_a).unwrap());
        assert!(atomic_write_no_overwrite(&target, &a, &sha_a).unwrap());
        let err = atomic_write_no_overwrite(&target, &b, &sha_b).unwrap_err();
        assert!(matches!(err, ImageDownloadError::PathConflict { .. }));

        let _ = fs::remove_dir_all(&dir);
    }
}
