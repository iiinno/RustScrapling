//! Opt-in development replay cache. Each entry belongs to one requested URL;
//! it is not a shared HTTP cache, and does not cache failure/challenge pages.
//! The URL is hashed in the filename to avoid exposing query credentials.

use super::{FetchFuture, FetchPage, Fetcher, RequestFetchFuture, SpiderFetchError, SpiderRequest};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 12 * 1024 * 1024;
const MAX_MEM_ENTRIES: usize = 512;

#[derive(Serialize)]
struct CacheEntryRef<'a> {
    version: u8,
    request_hash: &'a str,
    page: &'a FetchPage,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CacheEntry {
    version: u8,
    request_hash: String,
    page: FetchPage,
}

#[derive(Clone)]
struct MemCached {
    file_len: u64,
    modified: Option<SystemTime>,
    page: FetchPage,
}

pub(super) struct CachingFetcher {
    upstream: Arc<dyn Fetcher>,
    root: PathBuf,
    /// Metadata-validated in-memory replay cache so repeated hits within the
    /// same process avoid re-reading and re-parsing JSON while still failing
    /// closed immediately if the on-disk file is modified or corrupted.
    mem: Arc<Mutex<HashMap<[u8; 32], MemCached>>>,
    /// Replays and upstream fetches, for upstream `cache_hits`/`cache_misses`.
    hits: AtomicUsize,
    misses: AtomicUsize,
}

impl CachingFetcher {
    pub fn new(upstream: Arc<dyn Fetcher>, root: PathBuf) -> Result<Self, String> {
        std::fs::create_dir_all(&root)
            .map_err(|e| format!("creating development cache directory: {e}"))?;
        let metadata = std::fs::symlink_metadata(&root)
            .map_err(|e| format!("checking development cache directory: {e}"))?;
        if !metadata.file_type().is_dir() {
            return Err("development cache must be a real directory, not a symlink".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("protecting development cache: {e}"))?;
            }
        }
        Ok(Self {
            upstream,
            root,
            mem: Arc::new(Mutex::new(HashMap::new())),
            hits: AtomicUsize::new(0),
            misses: AtomicUsize::new(0),
        })
    }

    /// `(hits, misses)` observed so far.
    pub(super) fn counters(&self) -> (usize, usize) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    async fn load(&self, hash: blake3::Hash) -> Result<Option<FetchPage>, String> {
        let root = self.root.clone();
        let mem = Arc::clone(&self.mem);
        let key = *hash.as_bytes();
        // Perform metadata verification, in-memory fast-path check, and on-disk
        // read+parse in a single blocking hop.
        tokio::task::spawn_blocking(move || {
            let hex = hash.to_hex();
            let path = entry_path(&root, hex.as_str());
            let mut open_opts = std::fs::OpenOptions::new();
            open_opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                open_opts.custom_flags(libc::O_NOFOLLOW);
            }
            let mut file = match open_opts.open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                #[cfg(unix)]
                Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
                    return Err("development cache entry is unsafe or oversized".into());
                }
                Err(error) => return Err(format!("checking development cache: {error}")),
            };
            let meta = file
                .metadata()
                .map_err(|e| format!("checking development cache: {e}"))?;
            if !meta.file_type().is_file() || meta.len() > MAX_FILE_BYTES {
                return Err("development cache entry is unsafe or oversized".into());
            }
            let file_len = meta.len();
            let modified = meta.modified().ok();
            if let Ok(guard) = mem.lock() {
                if let Some(cached) = guard.get(&key) {
                    if cached.file_len == file_len && cached.modified == modified {
                        return Ok(Some(cached.page.clone()));
                    }
                }
            }
            let mut bytes = Vec::with_capacity(file_len as usize);
            std::io::Read::read_to_end(&mut file, &mut bytes)
                .map_err(|e| format!("reading development cache: {e}"))?;
            let entry: CacheEntry = serde_json::from_slice(&bytes)
                .map_err(|_| "invalid development cache entry; remove it to refetch".to_owned())?;
            if entry.version != 1
                || entry.request_hash != hex.as_str()
                || entry.page.body.len() > MAX_BODY_BYTES
                || !(200..300).contains(&entry.page.status)
            {
                return Err("invalid development cache entry; remove it to refetch".into());
            }
            if let Ok(mut guard) = mem.lock() {
                if guard.len() >= MAX_MEM_ENTRIES {
                    guard.clear();
                }
                guard.insert(
                    key,
                    MemCached {
                        file_len,
                        modified,
                        page: entry.page.clone(),
                    },
                );
            }
            Ok(Some(entry.page))
        })
        .await
        .map_err(|e| format!("development cache task failed: {e}"))?
    }

    async fn store(&self, hash: blake3::Hash, page: FetchPage) -> Result<(), String> {
        let root = self.root.clone();
        let mem = Arc::clone(&self.mem);
        let hex = hash.to_hex();
        let bytes = serde_json::to_vec(&CacheEntryRef {
            version: 1,
            request_hash: hex.as_str(),
            page: &page,
        })
        .map_err(|e| format!("serializing development cache: {e}"))?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Ok(());
        }
        let key = *hash.as_bytes();
        tokio::task::spawn_blocking(move || {
            let final_path = write_entry(&root, hex.as_str(), &bytes)?;
            if let Ok(meta) = std::fs::symlink_metadata(&final_path) {
                if let Ok(mut guard) = mem.lock() {
                    if guard.len() >= MAX_MEM_ENTRIES {
                        guard.clear();
                    }
                    guard.insert(
                        key,
                        MemCached {
                            file_len: meta.len(),
                            modified: meta.modified().ok(),
                            page,
                        },
                    );
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("development cache task failed: {e}"))?
    }
}

#[inline]
fn entry_path(root: &Path, hash: &str) -> PathBuf {
    let mut file_name = String::with_capacity(hash.len() + 5);
    file_name.push_str(hash);
    file_name.push_str(".json");
    root.join(file_name)
}

fn write_entry(root: &Path, hash: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let final_path = entry_path(root, hash);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let pending = root.join(format!("{hash}.{}.{nonce}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&pending)
        .map_err(|e| format!("creating development cache entry: {e}"))?;
    let written = file
        .write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| format!("writing development cache entry: {e}"));
    drop(file);
    if written.is_ok() {
        // Linking is atomic and never overwrites an existing final path,
        // unlike a Unix rename. Readers see only a fully fsynced entry.
        let linked = std::fs::hard_link(&pending, &final_path);
        let _ = std::fs::remove_file(&pending);
        if let Err(error) = linked {
            if std::fs::symlink_metadata(&final_path).is_ok_and(|meta| meta.file_type().is_file()) {
                // Two processes cached the same URL concurrently.
                return Ok(final_path);
            }
            return Err(format!("saving development cache entry: {error}"));
        }
        Ok(final_path)
    } else {
        let _ = std::fs::remove_file(&pending);
        written.map(|()| final_path)
    }
}

#[inline]
fn contains_ascii_ignore_case(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    if haystack.len() < needle.len() {
        return false;
    }
    let first_lo = first.to_ascii_lowercase();
    let first_hi = first.to_ascii_uppercase();
    let limit = haystack.len() - needle.len();
    for i in 0..=limit {
        let b = haystack[i];
        if (b == first_lo || b == first_hi)
            && haystack[i + 1..i + needle.len()].eq_ignore_ascii_case(rest)
        {
            return true;
        }
    }
    false
}

fn is_cacheable(page: &FetchPage) -> bool {
    if !(200..300).contains(&page.status) || page.body.len() > MAX_BODY_BYTES {
        return false;
    }
    let end = if page.body.len() <= 8192 || page.body.is_ascii() {
        page.body.len().min(8192)
    } else {
        page.body
            .char_indices()
            .nth(8192)
            .map_or(page.body.len(), |(idx, _)| idx)
    };
    let prefix = &page.body.as_bytes()[..end];
    const CHALLENGE_MARKERS: [&[u8]; 4] = [
        b"cf-chl-",
        b"challenge-platform",
        b"cf-turnstile",
        b"captcha challenge",
    ];
    !CHALLENGE_MARKERS
        .iter()
        .any(|needle| contains_ascii_ignore_case(prefix, needle))
}

impl Fetcher for CachingFetcher {
    fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
        Box::pin(async move {
            // robots.txt must be checked against the current site policy;
            // saved pages may be replayed but permission is never replayed.
            let robots = url.contains("/robots.txt")
                && url::Url::parse(url)
                    .ok()
                    .is_some_and(|parsed| parsed.path() == "/robots.txt");
            if robots {
                return self.upstream.fetch(url).await;
            }
            let hash = blake3::hash(url.as_bytes());
            if let Some(page) = self.load(hash).await? {
                self.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(page);
            }
            self.misses.fetch_add(1, Ordering::Relaxed);
            let page = self.upstream.fetch(url).await?;
            if is_cacheable(&page) {
                self.store(hash, page.clone()).await?;
            }
            Ok(page)
        })
    }

    fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
        Box::pin(async move {
            if request.is_plain_get_transport() {
                return self
                    .fetch(&request.url)
                    .await
                    .map_err(SpiderFetchError::Backend);
            }
            // Development replay is URL-keyed. Never replay POST effects or
            // a customized GET response under an unrelated request identity.
            self.upstream.fetch_request(request).await
        })
    }
}

/// Default maximum Hamming distance for 64-bit SimHash near-duplicate pruning.
/// With `<= 3`, the 4-band 16-bit pigeonhole index guarantees 100% exact recall
/// in O(1) average time.
pub const DEFAULT_SIMHASH_MAX_DISTANCE: u32 = 3;

/// Fast multiplicative hasher for 16-bit SimHash band keys.
#[derive(Default)]
struct BandU16Hasher(u64);

impl std::hash::Hasher for BandU16Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut acc = 0u64;
        for &b in bytes {
            acc = (acc << 8) | u64::from(b);
        }
        self.0 = acc.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.0 = u64::from(i).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

#[inline]
fn simhash_mix64(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^= x >> 33;
    x
}

#[inline]
fn simhash_is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xAC00..=0xD7AF
    )
}

#[inline]
fn accumulate_simhash_feature(weights: &mut [i32; 64], hash: u64) {
    for (bit, weight) in weights.iter_mut().enumerate() {
        let sign = (((hash >> bit) & 1) as i32) * 2 - 1;
        *weight += sign;
    }
}

/// Compute the Hamming distance (number of differing bits) between two 64-bit
/// SimHash fingerprints.
#[inline]
pub fn hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Compute a 64-bit SimHash fingerprint for HTML or plain text in a single
/// zero-allocation streaming pass. HTML tags and `<script>`/`<style>` blocks
/// are skipped so boilerplate markup differences between syndicated mirrors do
/// not distort content fingerprints.
pub fn compute_simhash(text: &str) -> u64 {
    let mut weights = [0i32; 64];
    let mut prev_tok: Option<u64> = None;
    let mut token_count = 0usize;

    let mut push_token = |h: u64| {
        accumulate_simhash_feature(&mut weights, h);
        if let Some(prev) = prev_tok {
            let shingle =
                simhash_mix64(prev.rotate_left(17) ^ h.wrapping_mul(0x517c_c1b7_2722_0a95));
            accumulate_simhash_feature(&mut weights, shingle);
        }
        prev_tok = Some(h);
        token_count += 1;
    };

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Fast-skip HTML tags and boilerplate chrome/raw blocks
        // (<script>, <style>, <noscript>, <head>, <nav>, <footer>, <aside>).
        if bytes[i] == b'<' {
            let tag_start = i + 1;
            if tag_start < len
                && (bytes[tag_start].is_ascii_alphabetic()
                    || matches!(bytes[tag_start], b'/' | b'!' | b'?'))
            {
                let mut t = tag_start;
                while t < len
                    && !matches!(
                        bytes[t],
                        b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' | b'/' | b'>'
                    )
                {
                    t += 1;
                }
                let tag_name = &bytes[tag_start..t];
                let skip_end_tag: Option<&[u8]> = if tag_name.eq_ignore_ascii_case(b"script") {
                    Some(b"</script")
                } else if tag_name.eq_ignore_ascii_case(b"style") {
                    Some(b"</style")
                } else if tag_name.eq_ignore_ascii_case(b"noscript") {
                    Some(b"</noscript")
                } else if tag_name.eq_ignore_ascii_case(b"head") {
                    Some(b"</head")
                } else if tag_name.eq_ignore_ascii_case(b"nav") {
                    Some(b"</nav")
                } else if tag_name.eq_ignore_ascii_case(b"footer") {
                    Some(b"</footer")
                } else if tag_name.eq_ignore_ascii_case(b"aside") {
                    Some(b"</aside")
                } else {
                    None
                };
                if let Some(gt) = bytes[tag_start..].iter().position(|&b| b == b'>') {
                    i = tag_start + gt + 1;
                    if let Some(end_pat) = skip_end_tag {
                        if let Some(end) = find_end_tag_icase(&bytes[i..], end_pat) {
                            i += end;
                        } else {
                            break;
                        }
                    }
                    continue;
                }
            }
        }

        let b = bytes[i];
        if b < 0x80 {
            if b.is_ascii_alphanumeric() {
                let start = i;
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                while i < len && bytes[i] < 0x80 && bytes[i].is_ascii_alphanumeric() {
                    h = (h ^ u64::from(bytes[i].to_ascii_lowercase()))
                        .wrapping_mul(0x0000_0100_0000_01b3);
                    i += 1;
                }
                if i - start >= 2 {
                    push_token(simhash_mix64(h));
                }
            } else {
                i += 1;
            }
        } else {
            // Decode UTF-8 char sequence without heap allocation.
            let slice = &text[i..];
            let Some(ch) = slice.chars().next() else {
                break;
            };
            if simhash_is_cjk(ch) {
                let mut prev_cjk: Option<char> = None;
                let mut run_len = 0usize;
                let mut consumed = 0usize;
                for c in slice.chars() {
                    if !simhash_is_cjk(c) {
                        break;
                    }
                    consumed += c.len_utf8();
                    if let Some(p) = prev_cjk {
                        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                        h = (h ^ (p as u64)).wrapping_mul(0x0000_0100_0000_01b3);
                        h = (h ^ (c as u64)).wrapping_mul(0x0000_0100_0000_01b3);
                        push_token(simhash_mix64(h));
                    }
                    prev_cjk = Some(c);
                    run_len += 1;
                }
                if run_len == 1 {
                    if let Some(p) = prev_cjk {
                        push_token(simhash_mix64(
                            (0xcbf2_9ce4_8422_2325u64 ^ (p as u64))
                                .wrapping_mul(0x0000_0100_0000_01b3),
                        ));
                    }
                }
                i += consumed;
            } else if ch.is_alphanumeric() {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                let mut consumed = 0usize;
                let mut char_count = 0usize;
                let mut buf = [0u8; 4];
                for c in slice.chars() {
                    if !c.is_alphanumeric() || simhash_is_cjk(c) {
                        break;
                    }
                    consumed += c.len_utf8();
                    char_count += 1;
                    for lc in c.to_lowercase() {
                        for &ub in lc.encode_utf8(&mut buf).as_bytes() {
                            h = (h ^ u64::from(ub)).wrapping_mul(0x0000_0100_0000_01b3);
                        }
                    }
                }
                if char_count >= 2 {
                    push_token(simhash_mix64(h));
                }
                i += consumed;
            } else {
                i += ch.len_utf8();
            }
        }
    }

    if token_count == 0 {
        return 0;
    }
    let mut fp = 0u64;
    for (bit, &w) in weights.iter().enumerate() {
        if w > 0 {
            fp |= 1u64 << bit;
        }
    }
    fp
}

#[inline]
fn find_end_tag_icase(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if haystack.len() < needle.len() {
        return None;
    }
    let limit = haystack.len() - needle.len();
    for pos in 0..=limit {
        if haystack[pos] == b'<'
            && haystack[pos + 1] == b'/'
            && haystack[pos..pos + needle.len()].eq_ignore_ascii_case(needle)
        {
            let after = pos + needle.len();
            if let Some(gt) = haystack[after..].iter().position(|&b| b == b'>') {
                return Some(after + gt + 1);
            }
            return Some(haystack.len());
        }
    }
    None
}

/// Outcome of checking and conditionally inserting a fingerprint or document
/// into [`SimHashIndex`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SimHashCheck {
    pub fingerprint: u64,
    pub is_near_duplicate: bool,
    pub matched_fingerprint: Option<u64>,
    pub hamming_distance: Option<u32>,
}

/// Compact, low-overhead 64-bit SimHash near-duplicate index using 4-band
/// 16-bit multi-index hashing (Pigeonhole Principle).
///
/// For `max_distance <= 3` (default `3`), any two 64-bit fingerprints within
/// Hamming distance `<= 3` must share at least one identical 16-bit band,
/// guaranteeing 100% exact recall in O(1) average time with zero per-bucket
/// `Vec` allocations.
#[derive(Clone, Debug)]
pub struct SimHashIndex {
    fingerprints: Vec<u64>,
    heads: [HashMap<u16, u32, std::hash::BuildHasherDefault<BandU16Hasher>>; 4],
    nexts: [Vec<u32>; 4],
    max_distance: u32,
}

impl Default for SimHashIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl SimHashIndex {
    /// Create an empty index with the default Hamming threshold (`<= 3`).
    pub fn new() -> Self {
        Self::with_max_distance(DEFAULT_SIMHASH_MAX_DISTANCE)
    }

    /// Create an empty index with a custom Hamming distance threshold.
    pub fn with_max_distance(max_distance: u32) -> Self {
        Self {
            fingerprints: Vec::new(),
            heads: [
                HashMap::with_hasher(std::hash::BuildHasherDefault::default()),
                HashMap::with_hasher(std::hash::BuildHasherDefault::default()),
                HashMap::with_hasher(std::hash::BuildHasherDefault::default()),
                HashMap::with_hasher(std::hash::BuildHasherDefault::default()),
            ],
            nexts: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            max_distance,
        }
    }

    /// Create an empty index pre-sized for `capacity` fingerprints.
    pub fn with_capacity(capacity: usize, max_distance: u32) -> Self {
        let band_cap = capacity.min(65_536);
        Self {
            fingerprints: Vec::with_capacity(capacity),
            heads: [
                HashMap::with_capacity_and_hasher(
                    band_cap,
                    std::hash::BuildHasherDefault::default(),
                ),
                HashMap::with_capacity_and_hasher(
                    band_cap,
                    std::hash::BuildHasherDefault::default(),
                ),
                HashMap::with_capacity_and_hasher(
                    band_cap,
                    std::hash::BuildHasherDefault::default(),
                ),
                HashMap::with_capacity_and_hasher(
                    band_cap,
                    std::hash::BuildHasherDefault::default(),
                ),
            ],
            nexts: [
                Vec::with_capacity(capacity),
                Vec::with_capacity(capacity),
                Vec::with_capacity(capacity),
                Vec::with_capacity(capacity),
            ],
            max_distance,
        }
    }

    #[inline]
    pub fn max_distance(&self) -> u32 {
        self.max_distance
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.fingerprints.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.fingerprints.is_empty()
    }

    pub fn clear(&mut self) {
        self.fingerprints.clear();
        for band in 0..4 {
            self.heads[band].clear();
            self.nexts[band].clear();
        }
    }

    #[inline]
    fn bands(fp: u64) -> [u16; 4] {
        [
            (fp & 0xFFFF) as u16,
            ((fp >> 16) & 0xFFFF) as u16,
            ((fp >> 32) & 0xFFFF) as u16,
            ((fp >> 48) & 0xFFFF) as u16,
        ]
    }

    /// Find an existing fingerprint within `self.max_distance` Hamming bits of
    /// `fingerprint`, returning `(matched_fingerprint, distance)`.
    #[inline]
    pub fn find_near_duplicate(&self, fingerprint: u64) -> Option<(u64, u32)> {
        if self.fingerprints.is_empty() {
            return None;
        }
        if self.max_distance <= 3 {
            let keys = Self::bands(fingerprint);
            for band in 0..4 {
                let mut idx = match self.heads[band].get(&keys[band]) {
                    Some(&head) => head,
                    None => continue,
                };
                while idx != u32::MAX {
                    let candidate = self.fingerprints[idx as usize];
                    let dist = hamming_distance(fingerprint, candidate);
                    if dist <= self.max_distance {
                        return Some((candidate, dist));
                    }
                    idx = self.nexts[band][idx as usize];
                }
            }
            None
        } else {
            for &candidate in &self.fingerprints {
                let dist = hamming_distance(fingerprint, candidate);
                if dist <= self.max_distance {
                    return Some((candidate, dist));
                }
            }
            None
        }
    }

    /// Returns `true` if any stored fingerprint is within `max_distance` bits.
    #[inline]
    pub fn is_near_duplicate(&self, fingerprint: u64) -> bool {
        self.find_near_duplicate(fingerprint).is_some()
    }

    /// Insert `fingerprint` unconditionally into the index.
    #[inline]
    pub fn insert_unchecked(&mut self, fingerprint: u64) {
        let idx = self.fingerprints.len() as u32;
        self.fingerprints.push(fingerprint);
        let keys = Self::bands(fingerprint);
        for band in 0..4 {
            let prev = self.heads[band].insert(keys[band], idx).unwrap_or(u32::MAX);
            self.nexts[band].push(prev);
        }
    }

    /// Insert `fingerprint` only if no near-duplicate exists. Returns `true` if
    /// inserted (novel), or `false` if pruned as a near-duplicate.
    #[inline]
    pub fn insert(&mut self, fingerprint: u64) -> bool {
        if self.is_near_duplicate(fingerprint) {
            return false;
        }
        self.insert_unchecked(fingerprint);
        true
    }

    /// Check `fingerprint` against the index, inserting it if novel, and return
    /// full match details.
    #[inline]
    pub fn check_and_insert(&mut self, fingerprint: u64) -> SimHashCheck {
        if let Some((matched, dist)) = self.find_near_duplicate(fingerprint) {
            return SimHashCheck {
                fingerprint,
                is_near_duplicate: true,
                matched_fingerprint: Some(matched),
                hamming_distance: Some(dist),
            };
        }
        self.insert_unchecked(fingerprint);
        SimHashCheck {
            fingerprint,
            is_near_duplicate: false,
            matched_fingerprint: None,
            hamming_distance: None,
        }
    }

    /// Compute the 64-bit SimHash of `text`, check for near-duplicates, and
    /// insert if novel.
    #[inline]
    pub fn check_and_insert_text(&mut self, text: &str) -> SimHashCheck {
        let fp = compute_simhash(text);
        self.check_and_insert(fp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Source(AtomicUsize);

    impl Fetcher for Source {
        fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
            Box::pin(async move {
                let call = self.0.fetch_add(1, Ordering::SeqCst);
                if call > 0 && !url.ends_with("/robots.txt") {
                    return Err("upstream intentionally offline".into());
                }
                Ok(FetchPage {
                    headers: Default::default(),
                    status: 200,
                    url: url.to_owned(),
                    content_type: "text/html".into(),
                    body: "<h1>saved source</h1>".into(),
                })
            })
        }
    }

    #[tokio::test]
    async fn caches_successful_pages_and_fails_closed_on_corrupt_entry() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("private");
        let source = Arc::new(Source(AtomicUsize::new(0)));
        let fetcher = CachingFetcher::new(source.clone(), root.clone()).unwrap();
        let url = "https://example.org/article?token=privatevalue";
        assert_eq!(fetcher.fetch(url).await.unwrap().status, 200);
        assert_eq!(
            fetcher.fetch(url).await.unwrap().body,
            "<h1>saved source</h1>"
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 1);

        let entries = std::fs::read_dir(&root)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        let path = entries[0].path();
        assert!(!path.to_string_lossy().contains("privatevalue"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        std::fs::write(&path, "corrupt").unwrap();
        let error = fetcher.fetch(url).await.unwrap_err();
        assert!(error.contains("invalid development cache"));
        assert_eq!(source.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cache_does_not_replay_robots_or_rate_limit_pages() {
        struct ShiftingSource(AtomicUsize);
        impl Fetcher for ShiftingSource {
            fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
                Box::pin(async move {
                    let call = self.0.fetch_add(1, Ordering::SeqCst);
                    Ok(FetchPage {
                        headers: Default::default(),
                        status: if url.ends_with("/blocked") { 429 } else { 200 },
                        url: url.to_owned(),
                        content_type: "text/plain".into(),
                        body: format!("call {call}"),
                    })
                })
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let source = Arc::new(ShiftingSource(AtomicUsize::new(0)));
        let cache = CachingFetcher::new(source.clone(), temp.path().join("cache")).unwrap();
        for url in [
            "https://example.org/robots.txt",
            "https://example.org/blocked",
        ] {
            let first = cache.fetch(url).await.unwrap();
            let second = cache.fetch(url).await.unwrap();
            assert_ne!(first.body, second.body, "{url} must not be replayed");
        }
        assert_eq!(source.0.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn rich_requests_bypass_url_only_development_cache() {
        struct TraceSource(AtomicUsize);
        impl Fetcher for TraceSource {
            fn fetch<'a>(&'a self, url: &'a str) -> FetchFuture<'a> {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    Ok(FetchPage {
                        status: 200,
                        url: url.into(),
                        content_type: "text/plain".into(),
                        body: "plain GET".into(),
                        headers: Default::default(),
                    })
                })
            }

            fn fetch_request<'a>(&'a self, request: &'a SpiderRequest) -> RequestFetchFuture<'a> {
                Box::pin(async move {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    Ok(FetchPage {
                        status: 200,
                        url: request.url.clone(),
                        content_type: "text/plain".into(),
                        body: format!(
                            "{}:{}:{}",
                            request.method,
                            String::from_utf8_lossy(request.body.as_deref().unwrap_or_default()),
                            request
                                .headers
                                .get("x-test")
                                .map(String::as_str)
                                .unwrap_or("")
                        ),
                        headers: Default::default(),
                    })
                })
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("cache");
        let source = Arc::new(TraceSource(AtomicUsize::new(0)));
        let fetcher = CachingFetcher::new(source.clone(), root.clone()).unwrap();
        let url = "https://example.org/submit";
        let alpha = SpiderRequest::new(url)
            .method("POST")
            .body(b"alpha".to_vec());
        let beta = SpiderRequest::new(url)
            .method("POST")
            .body(b"beta".to_vec());
        let custom_get = SpiderRequest::new(url).header("x-test", "custom");
        assert_eq!(
            fetcher.fetch_request(&alpha).await.unwrap().body,
            "POST:alpha:"
        );
        assert_eq!(
            fetcher.fetch_request(&beta).await.unwrap().body,
            "POST:beta:"
        );
        assert_eq!(
            fetcher.fetch_request(&custom_get).await.unwrap().body,
            "GET::custom"
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 3);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        let plain = SpiderRequest::new(url);
        assert_eq!(
            fetcher.fetch_request(&plain).await.unwrap().body,
            "plain GET"
        );
        assert_eq!(
            fetcher.fetch_request(&plain).await.unwrap().body,
            "plain GET"
        );
        assert_eq!(source.0.load(Ordering::SeqCst), 4);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1);
    }
}
