use crate::persistence::{
    safe_request, safe_response, Persistence, Restored, MAX_CACHE_BODY, MAX_CACHE_ENTRIES,
};
use crate::pool::{SlotFactory, WarmBrowserPool};
use crate::protocol::{
    encode_ipc_frame_into, DaemonError, DaemonRequest, DaemonResponse, FetchRequest, FetchResult,
    FetchTier, LimitBreakInfo, NetworkRecord, Status, WarmPoolStatus,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as SyncMutex, RwLock as SyncRwLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Mutex, OnceCell};
use tokio::time::{sleep_until, timeout, timeout_at, Instant};
use url::Url;

const MAX_POOLED_CONNS: usize = 8;
const MAX_POOLED_CONN_BUFS: usize = 16;
const IO_BUF_SIZE: usize = 64 * 1024;
const MAX_RETAINED_BUF: usize = 256 * 1024;
/// Tight connect timeout for fast-fail daemon auto-probing (dead loopback
/// ports fail immediately with ECONNREFUSED in <0.1ms; stalled sockets fail
/// within this budget instead of blocking for 3s).
const FAST_PROBE_CONNECT_TIMEOUT: Duration = Duration::from_millis(50);
/// Tight status reply timeout for fast-fail daemon auto-probing.
const FAST_PROBE_REPLY_TIMEOUT: Duration = Duration::from_millis(250);

#[inline]
fn lock_sync<T>(m: &SyncMutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[inline]
fn read_sync<T>(rw: &SyncRwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[inline]
fn write_sync<T>(rw: &SyncRwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    rw.write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Cap on a request a client sends to the daemon.
const MAX_REQUEST_FRAME: usize = 16 * 1024 * 1024;
/// Cap on a reply. A fetched body may be up to 32 MiB (the HTTP body limit)
/// and travels base64-encoded, which takes 4/3 of it plus the headers.
const MAX_REPLY_FRAME: usize = 48 * 1024 * 1024;
const MAX_NETWORK_RECORDS: usize = 128;
const MAX_NETWORK_RESULTS: usize = 100;

pub type FetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<FetchResult, DaemonError>> + Send + 'a>>;

/// Backend for the daemon's shared scheduler. `FetcherBackend` adapts the
/// real Fetcher when the `fetch-integration` feature is enabled.
pub trait FetchBackend: Send + Sync + 'static {
    fn fetch<'a>(&'a self, request: FetchRequest) -> FetchFuture<'a>;
}

pub type ToolFuture<'a> =
    Pin<Box<dyn Future<Output = Result<serde_json::Value, DaemonError>> + Send + 'a>>;

/// Executor for MCP tool calls hosted by the daemon (the same
/// `RustScraplingMcp` core the MCP server uses), so browser sessions outlive
/// the CLI process that opened them.
pub trait ToolHost: Send + Sync + 'static {
    fn call<'a>(
        &'a self,
        name: &'a str,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> ToolFuture<'a>;
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub state_file: PathBuf,
    pub site_interval: Duration,
    pub learning_ttl: Duration,
    /// Budget of one fetch, learned-route retry included, and of reading an
    /// IPC request frame.
    pub request_timeout: Duration,
    /// Whether the process fetches only public destinations
    /// (`RUSTSCRAPLING_PUBLIC_ONLY`, D-042). The daemon does not enforce it
    /// itself — the fetcher and tool host it is given do — but it reports it in
    /// [`Status`], so a client under the same policy never hands its request
    /// to a daemon without it.
    pub public_only: bool,
    /// LimitBreak mode and selected profile reported in [`Status`] (D-060).
    pub limitbreak: LimitBreakInfo,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        let dir = if cfg!(windows) {
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
        } else {
            std::env::var_os("HOME").map(PathBuf::from)
        }
        .unwrap_or_else(std::env::temp_dir);
        Self {
            state_file: dir.join("rustscrapling").join("daemon.json"),
            site_interval: Duration::from_millis(200),
            learning_ttl: Duration::from_secs(86400),
            // The CLI hands the daemon only requests with its default 30 s
            // total budget, and stops waiting when that runs out.
            request_timeout: Duration::from_secs(30),
            public_only: false,
            limitbreak: LimitBreakInfo::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StateFile {
    version: u8,
    address: String,
    token: String,
    pid: u32,
}

#[derive(Clone)]
struct Cached {
    response: FetchResult,
    created: Instant,
}

struct Learned {
    tier: FetchTier,
    cloudflare_chrome: bool,
    expires: Instant,
    /// When an `auto` request for the host last ran the ladder from its
    /// cheapest tier; `None` not since this daemon started (#42).
    probed: Option<Instant>,
}

/// How often a host learned on a browser tier is tried from HTTP again. A
/// page that once needed a browser (a transient block, a since-fixed
/// misjudgement) otherwise stays on it until the route expires (#42).
const REPROBE_INTERVAL: Duration = Duration::from_secs(10 * 60);

type Inflight = OnceCell<Result<FetchResult, DaemonError>>;

struct ConnBuffers {
    reader: FrameReader,
    frame_buf: Vec<u8>,
    write_buf: Vec<u8>,
}

impl ConnBuffers {
    fn new() -> Self {
        Self {
            reader: FrameReader::new(),
            frame_buf: Vec::with_capacity(512),
            write_buf: Vec::with_capacity(1024),
        }
    }

    fn reset_for_pool(&mut self) {
        self.reader.reset();
        self.frame_buf.clear();
        self.write_buf.clear();
        if self.frame_buf.capacity() > MAX_RETAINED_BUF {
            self.frame_buf = Vec::with_capacity(512);
        }
        if self.write_buf.capacity() > MAX_RETAINED_BUF {
            self.write_buf = Vec::with_capacity(1024);
        }
    }
}

struct PooledBuffersGuard {
    pool: Arc<SyncMutex<Vec<ConnBuffers>>>,
    bufs: Option<ConnBuffers>,
}

impl PooledBuffersGuard {
    fn acquire(pool: &Arc<SyncMutex<Vec<ConnBuffers>>>) -> Self {
        let bufs = lock_sync(pool).pop().unwrap_or_else(ConnBuffers::new);
        Self {
            pool: Arc::clone(pool),
            bufs: Some(bufs),
        }
    }

    fn get_mut(&mut self) -> &mut ConnBuffers {
        self.bufs.as_mut().expect("conn buffers present")
    }
}

impl Drop for PooledBuffersGuard {
    fn drop(&mut self) {
        if let Some(mut bufs) = self.bufs.take() {
            bufs.reset_for_pool();
            let mut pool = lock_sync(&self.pool);
            if pool.len() < MAX_POOLED_CONN_BUFS {
                pool.push(bufs);
            }
        }
    }
}

struct Shared {
    backend: Arc<dyn FetchBackend>,
    tools: Option<Arc<dyn ToolHost>>,
    browser_idle_stats: SyncRwLock<Option<IdleStatsFn>>,
    warm_pool_stats: SyncRwLock<Option<WarmPoolStatsFn>>,
    warm_pool_evictor: SyncRwLock<Option<WarmPoolEvictorFn>>,
    conn_bufs: Arc<SyncMutex<Vec<ConnBuffers>>>,
    config: DaemonConfig,
    persistence: Persistence,
    inflight: SyncMutex<HashMap<String, Arc<Inflight>>>,
    hosts: SyncRwLock<HashMap<String, Arc<Mutex<Instant>>>>,
    cache: SyncRwLock<HashMap<String, Cached>>,
    learning: SyncRwLock<HashMap<String, Learned>>,
    network: SyncMutex<VecDeque<NetworkRecord>>,
    requests: AtomicU64,
    upstream: AtomicU64,
    coalesced: AtomicU64,
    fetch_errors: AtomicU64,
    session_http: AtomicU64,
    session_http_errors: AtomicU64,
    session_browser: AtomicU64,
    session_browser_errors: AtomicU64,
}

impl Shared {
    fn new(
        backend: Arc<dyn FetchBackend>,
        config: DaemonConfig,
        persistence: Persistence,
        restored: Restored,
    ) -> Self {
        let now = Instant::now();
        Self {
            backend,
            tools: None,
            browser_idle_stats: SyncRwLock::new(None),
            warm_pool_stats: SyncRwLock::new(None),
            warm_pool_evictor: SyncRwLock::new(None),
            conn_bufs: Arc::new(SyncMutex::new(Vec::with_capacity(4))),
            config,
            persistence,
            inflight: SyncMutex::new(HashMap::new()),
            hosts: SyncRwLock::new(HashMap::new()),
            cache: SyncRwLock::new(
                restored
                    .cache
                    .into_iter()
                    .filter_map(|(key, response, age)| {
                        now.checked_sub(age)
                            .map(|created| (key, Cached { response, created }))
                    })
                    .collect(),
            ),
            learning: SyncRwLock::new(
                restored
                    .learning
                    .into_iter()
                    .filter_map(|entry| {
                        now.checked_add(entry.remaining).map(|expires| {
                            (
                                entry.host,
                                Learned {
                                    tier: entry.tier,
                                    cloudflare_chrome: entry.cloudflare_chrome,
                                    expires,
                                    probed: None,
                                },
                            )
                        })
                    })
                    .collect(),
            ),
            network: SyncMutex::new(VecDeque::new()),
            requests: AtomicU64::new(0),
            upstream: AtomicU64::new(0),
            coalesced: AtomicU64::new(0),
            fetch_errors: AtomicU64::new(0),
            session_http: AtomicU64::new(0),
            session_http_errors: AtomicU64::new(0),
            session_browser: AtomicU64::new(0),
            session_browser_errors: AtomicU64::new(0),
        }
    }

    async fn fetch(&self, request: FetchRequest) -> Result<FetchResult, DaemonError> {
        let result = self.fetch_inner(request).await;
        if result.is_err() {
            self.fetch_errors.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    async fn fetch_inner(&self, request: FetchRequest) -> Result<FetchResult, DaemonError> {
        let url = Url::parse(&request.url)
            .map_err(|e| DaemonError::new("invalid_request", e.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(DaemonError::new(
                "invalid_request",
                "only absolute HTTP(S) URLs are allowed",
            ));
        }
        if !matches!(
            request.method.as_str(),
            "GET" | "HEAD" | "POST" | "PUT" | "DELETE"
        ) {
            return Err(DaemonError::new(
                "invalid_request",
                "unsupported HTTP method",
            ));
        }
        let key = request_cache_key(&request)?;
        self.requests.fetch_add(1, Ordering::Relaxed);
        // Never merge mutating requests. Repeating an identical POST may be
        // intentional and must reach the upstream for each invocation.
        if request.method != "GET" && request.method != "HEAD" {
            return self.fetch_once(request, &key, &url).await;
        }
        let cell = {
            let mut flights = lock_sync(&self.inflight);
            if let Some(cell) = flights.get(&key) {
                self.coalesced.fetch_add(1, Ordering::Relaxed);
                cell.clone()
            } else {
                let cell = Arc::new(Inflight::new());
                flights.insert(key.clone(), cell.clone());
                cell
            }
        };
        let answer = cell
            .get_or_init(|| async { self.fetch_once(request, &key, &url).await })
            .await
            .clone();
        let mut flights = lock_sync(&self.inflight);
        if flights
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, &cell))
        {
            flights.remove(&key);
        }
        answer
    }

    async fn fetch_once(
        &self,
        mut request: FetchRequest,
        key: &str,
        url: &Url,
    ) -> Result<FetchResult, DaemonError> {
        let persistable = safe_request(&request);
        let raw_host = url.host_str().expect("validated in fetch");
        let host = if raw_host.bytes().any(|b| b.is_ascii_uppercase()) {
            raw_host.to_ascii_lowercase()
        } else {
            raw_host.to_owned()
        };
        let original_tier = request.tier;
        // One deadline covers the learned-route attempt and its retry through
        // `auto`. Work that outlives the caller's budget only holds the
        // browser the next request is waiting for.
        let now = Instant::now();
        let deadline = now + self.config.request_timeout;
        if original_tier == FetchTier::Auto {
            let mut needs_write = false;
            {
                let learned = read_sync(&self.learning);
                if let Some(record) = learned.get(&host) {
                    if record.expires <= now {
                        needs_write = true;
                    } else {
                        let due = record.tier != FetchTier::Http
                            && record
                                .probed
                                .is_none_or(|at| at.elapsed() >= REPROBE_INTERVAL);
                        if due {
                            needs_write = true;
                        } else {
                            request.tier = record.tier;
                            request.learned_route = true;
                            request.hedge_browser = false;
                        }
                    }
                }
            }
            if needs_write {
                let mut learned = write_sync(&self.learning);
                let now_w = Instant::now();
                if let Some(record) = learned.get_mut(&host) {
                    if record.expires <= now_w {
                        learned.remove(&host);
                    } else {
                        let due = record.tier != FetchTier::Http
                            && record
                                .probed
                                .is_none_or(|at| at.elapsed() >= REPROBE_INTERVAL);
                        // Re-probe due routes from HTTP with speculative browser hedge (#42, #93).
                        request.tier = if due {
                            record.probed = Some(now_w);
                            FetchTier::Http
                        } else {
                            record.tier
                        };
                        request.learned_route = true;
                        request.hedge_browser = due;
                    }
                }
            }
        }
        let cached = if request.method == "GET" {
            read_sync(&self.cache)
                .get(key)
                .filter(|e| e.created.elapsed() < self.config.learning_ttl)
                .cloned()
        } else {
            None
        };
        if let Some(cache) = &cached {
            if !request
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("if-none-match"))
            {
                if let Some(etag) = header(&cache.response.headers, "etag") {
                    request
                        .headers
                        .insert("If-None-Match".into(), etag.to_owned());
                }
            }
            if !request
                .headers
                .keys()
                .any(|name| name.eq_ignore_ascii_case("if-modified-since"))
            {
                if let Some(modified) = header(&cache.response.headers, "last-modified") {
                    request
                        .headers
                        .insert("If-Modified-Since".into(), modified.to_owned());
                }
            }
        }
        let existing_limiter = read_sync(&self.hosts).get(&host).cloned();
        let limiter = if let Some(existing) = existing_limiter {
            existing
        } else {
            let mut map = write_sync(&self.hosts);
            map.entry(host.clone())
                .or_insert_with(|| Arc::new(Mutex::new(Instant::now())))
                .clone()
        };
        {
            let mut next = limiter.lock().await;
            if !self.config.site_interval.is_zero() {
                sleep_until(*next).await;
                *next = Instant::now() + self.config.site_interval;
            }
        }
        self.upstream.fetch_add(1, Ordering::Relaxed);
        let mut result = timeout_at(deadline, self.backend.fetch(request.clone()))
            .await
            .map_err(|_| DaemonError::new("timeout", "upstream fetch exceeded deadline"))?;
        // Retry a stale learned route through `auto` on retryable errors.
        if result.as_ref().err().is_some_and(retryable_backend_error)
            && request.tier != original_tier
            && original_tier == FetchTier::Auto
        {
            request.tier = FetchTier::Auto;
            request.learned_route = false;
            request.hedge_browser = false;
            tokio::time::sleep(self.config.site_interval).await;
            self.upstream.fetch_add(1, Ordering::Relaxed);
            result = timeout_at(deadline, self.backend.fetch(request.clone()))
                .await
                .map_err(|_| DaemonError::new("timeout", "fallback fetch exceeded deadline"))?;
        }
        let result = result?;
        self.record_network(&request, url, &result);
        if result.status == 304 {
            if let Some(cache) = cached {
                // Keep fresh validators if the server provided replacements.
                let mut restored = cache.response;
                for (name, value) in result.headers {
                    if let Some(entry) = restored
                        .headers
                        .iter_mut()
                        .find(|(key, _)| key.eq_ignore_ascii_case(&name))
                    {
                        *entry = (name, value);
                    } else {
                        restored.headers.push((name, value));
                    }
                }
                if cacheable(&restored) {
                    self.store_cache(key, restored.clone(), persistable).await;
                } else {
                    self.evict_cache(key).await;
                }
                return Ok(restored);
            }
            // 304 without matching cached body cannot be represented as 200.
            return Err(DaemonError::new(
                "cache_miss",
                "received 304 without a cached response",
            ));
        }
        if learnable(&result) {
            let now_learn = Instant::now();
            let half_ttl = self.config.learning_ttl / 2;
            let (cloudflare_chrome, should_persist) = {
                let mut learning = write_sync(&self.learning);
                let prev = learning.get(&host);
                // The route's own successes do not postpone its next probe.
                let probed = prev.and_then(|record| record.probed).or(Some(now_learn));
                // Keep the Cloudflare-Chrome flag across HTTP clearance replays
                // (D-049): clearances live only in memory, so after a restart this
                // host still needs Chrome. A non-fallback browser success (Obscura)
                // clears it.
                let cloudflare_chrome = used_chrome_cloudflare(&result)
                    || (result.tier == FetchTier::Http
                        && prev.is_some_and(|record| record.cloudflare_chrome));
                let already_fresh = prev.is_some_and(|record| {
                    record.tier == result.tier
                        && record.cloudflare_chrome == cloudflare_chrome
                        && record.expires.saturating_duration_since(now_learn) > half_ttl
                });
                learning.insert(
                    host.clone(),
                    Learned {
                        tier: result.tier,
                        cloudflare_chrome,
                        expires: now_learn + self.config.learning_ttl,
                        probed,
                    },
                );
                (cloudflare_chrome, !already_fresh)
            };
            if should_persist {
                self.persistence
                    .save_learning(
                        host,
                        result.tier,
                        cloudflare_chrome,
                        self.config.learning_ttl,
                    )
                    .await;
            }
            if request.method == "GET" && cacheable(&result) {
                self.store_cache(key, result.clone(), persistable).await;
            } else if request.method == "GET" {
                self.evict_cache(key).await;
            }
        }
        Ok(result)
    }

    async fn store_cache(&self, key: &str, response: FetchResult, persistable: bool) {
        if response.body.len() > MAX_CACHE_BODY {
            self.evict_cache(key).await;
            return;
        }
        let now = Instant::now();
        let half_ttl = self.config.learning_ttl / 2;
        let already_fresh = {
            let mut cache = write_sync(&self.cache);
            let unchanged = cache.get(key).is_some_and(|existing| {
                existing.response == response && existing.created.elapsed() < half_ttl
            });
            if cache.len() >= MAX_CACHE_ENTRIES && !cache.contains_key(key) {
                if let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, value)| value.created)
                    .map(|(k, _)| k.clone())
                {
                    cache.remove(&oldest);
                }
            }
            cache.insert(
                key.into(),
                Cached {
                    response: response.clone(),
                    created: now,
                },
            );
            unchanged
        };
        if persistable && !already_fresh {
            if safe_response(&response) {
                self.persistence
                    .save_cache(key.to_owned(), response, self.config.learning_ttl)
                    .await;
            } else {
                self.persistence.evict_cache(key.to_owned()).await;
            }
        }
    }

    async fn evict_cache(&self, key: &str) {
        let existed = write_sync(&self.cache).remove(key).is_some();
        if existed {
            self.persistence.evict_cache(key.to_owned()).await;
        }
    }

    fn record_network(&self, request: &FetchRequest, parsed_url: &Url, result: &FetchResult) {
        let mut url = parsed_url.clone();
        // Metadata is kept only in daemon memory. Never expose request headers,
        // query parameters, URL credentials or response bodies in search results.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        url.set_query(None);
        url.set_fragment(None);
        if url.as_str().len() > 2048 {
            // Keep history bounded even when a client supplies a huge URL.
            return;
        }
        let record = NetworkRecord {
            url: String::from(url),
            method: request.method.clone(),
            status: result.status,
            tier: result.tier,
        };
        let mut network = lock_sync(&self.network);
        if network.len() == MAX_NETWORK_RECORDS {
            network.pop_front();
        }
        network.push_back(record);
    }

    fn network_search(
        &self,
        url_contains: &str,
        limit: usize,
    ) -> Result<Vec<NetworkRecord>, DaemonError> {
        if !(1..=MAX_NETWORK_RESULTS).contains(&limit) || url_contains.len() > 1024 {
            return Err(DaemonError::new(
                "invalid_request",
                "network search requires limit 1..100 and filter up to 1024 bytes",
            ));
        }
        let records = lock_sync(&self.network);
        Ok(records
            .iter()
            .rev()
            .filter(|record| record.url.contains(url_contains))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn tool(
        &self,
        name: &str,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, DaemonError> {
        let route = classify_tool_route(name);
        match route {
            Some(ToolRoute::SessionHttp) => {
                self.session_http.fetch_add(1, Ordering::Relaxed);
            }
            Some(ToolRoute::SessionBrowser) => {
                self.session_browser.fetch_add(1, Ordering::Relaxed);
            }
            None => {}
        }
        let result = match &self.tools {
            Some(tools) => tools.call(name, arguments).await,
            None => Err(DaemonError::new(
                "unsupported",
                "this daemon does not host browser/HTTP sessions",
            )),
        };
        let failed = match &result {
            Ok(value) => is_tool_error(value),
            Err(_) => true,
        };
        if failed {
            match route {
                Some(ToolRoute::SessionHttp) => {
                    self.session_http_errors.fetch_add(1, Ordering::Relaxed);
                }
                Some(ToolRoute::SessionBrowser) => {
                    self.session_browser_errors.fetch_add(1, Ordering::Relaxed);
                }
                None => {}
            }
        }
        result
    }

    fn status(&self, address: &str) -> Status {
        let (browsers_closed_idle, browser_idle_relaunches) = self.read_browser_idle_stats();
        let warm_pool = self.read_warm_pool_stats();
        Status {
            pid: std::process::id(),
            address: address.into(),
            requests: self.requests.load(Ordering::Relaxed),
            upstream_requests: self.upstream.load(Ordering::Relaxed),
            coalesced_requests: self.coalesced.load(Ordering::Relaxed),
            cache_entries: read_sync(&self.cache).len(),
            learned_sites: self.active_learned_sites(),
            public_only: self.config.public_only,
            limitbreak: self.config.limitbreak.clone(),
            browsers_closed_idle,
            browser_idle_relaunches,
            fetch_errors: self.fetch_errors.load(Ordering::Relaxed),
            session_http: self.session_http.load(Ordering::Relaxed),
            session_http_errors: self.session_http_errors.load(Ordering::Relaxed),
            session_browser: self.session_browser.load(Ordering::Relaxed),
            session_browser_errors: self.session_browser_errors.load(Ordering::Relaxed),
            warm_pool,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolRoute {
    SessionHttp,
    SessionBrowser,
}

fn classify_tool_route(name: &str) -> Option<ToolRoute> {
    match name {
        "session_make_request" | "make_request" => Some(ToolRoute::SessionHttp),
        "browser_fetch" | "browser_fetch_once" => Some(ToolRoute::SessionBrowser),
        _ => None,
    }
}

fn is_tool_error(result: &serde_json::Value) -> bool {
    result
        .get("isError")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Build the canonical JSON cache/inflight key for `FetchRequest`.
/// Fast-paths the common case (no headers, no body, URL without JSON escape
/// characters) to produce byte-for-byte identical output to
/// `serde_json::to_string(&request)` without invoking the JSON serializer.
fn request_cache_key(request: &FetchRequest) -> Result<String, DaemonError> {
    if request.headers.is_empty()
        && request.body.is_none()
        && !request
            .url
            .bytes()
            .any(|b| b == b'"' || b == b'\\' || b < 0x20)
    {
        let tier = match request.tier {
            FetchTier::Auto => "auto",
            FetchTier::Http => "http",
            FetchTier::Browser => "browser",
            FetchTier::Headed => "headed",
        };
        let mut out = String::with_capacity(request.url.len() + request.method.len() + 64);
        out.push_str("{\"url\":\"");
        out.push_str(&request.url);
        out.push_str("\",\"method\":\"");
        out.push_str(&request.method);
        out.push_str("\",\"headers\":{},\"body\":null,\"tier\":\"");
        out.push_str(tier);
        out.push_str("\"}");
        return Ok(out);
    }
    serde_json::to_string(request).map_err(|e| DaemonError::new("parse", e.to_string()))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn used_chrome_cloudflare(result: &FetchResult) -> bool {
    if result.tier == FetchTier::Headed {
        return true;
    }
    let Some(protocol) = result.protocol.as_deref() else {
        return false;
    };
    let mut chrome_fallback = false;
    let mut blocked_reason = false;
    for part in protocol.split("; ") {
        if let Some(value) = part.strip_prefix("fallback=") {
            chrome_fallback = value == "chrome";
        } else if let Some(value) = part.strip_prefix("reason=") {
            blocked_reason = value == "blocked";
        }
    }
    chrome_fallback && blocked_reason
}

fn learnable(result: &FetchResult) -> bool {
    #[cfg(feature = "fetch-integration")]
    {
        let tier = match result.tier {
            FetchTier::Http => rustscrapling_fetch::FetchTier::Http,
            FetchTier::Browser | FetchTier::Headed | FetchTier::Auto => {
                rustscrapling_fetch::FetchTier::Browser
            }
        };
        rustscrapling_fetch::content_defect(
            result.status,
            &result.headers,
            &result.body,
            tier,
            &result.final_url,
        )
        .is_none()
    }
    #[cfg(not(feature = "fetch-integration"))]
    {
        (200..300).contains(&result.status)
            && !challenge(&result.body)
            && !result.body.iter().all(|byte| byte.is_ascii_whitespace())
    }
}

fn retryable_backend_error(error: &DaemonError) -> bool {
    // A refusal is not a success, but it is not the end of the route either:
    // another tier may still serve the page (D-026/D-028). Only an error the
    // other tier cannot affect (a definitive 4xx status, a bad request) is
    // returned as it is.
    match error.kind.as_str() {
        "transport"
        | "stage_timeout"
        | "timeout"
        | "dns"
        | "proxy"
        | "browser"
        | "unavailable"
        | "browser_unavailable"
        | "empty"
        | "needs_rendering"
        | "decode_failed"
        | "source_refused"
        | "blocked" => true,
        "source_http" | "http_status" => error
            .status
            .is_some_and(|status| (500..600).contains(&status)),
        _ => false,
    }
}

fn cacheable(result: &FetchResult) -> bool {
    (200..300).contains(&result.status)
        && (header(&result.headers, "etag").is_some()
            || header(&result.headers, "last-modified").is_some())
        && !header(&result.headers, "cache-control").is_some_and(|value| {
            let lower = value.to_ascii_lowercase();
            lower.contains("no-store") || lower.contains("private")
        })
        && header(&result.headers, "set-cookie").is_none()
        && !result
            .headers
            .iter()
            .any(|(name, value)| name.eq_ignore_ascii_case("vary") && value.trim() == "*")
}

/// Remove `rustscrapling-cdp-*` profiles left behind by a process that died or
/// whose directory could not be deleted in time. A directory renamed to
/// `.abandoned` has no live owner, so it goes immediately; a plain profile is
/// only eligible once six hours have passed, because a live Chrome keeps
/// rewriting its own directory and a short window would delete an active one.
/// Remove the throwaway Chrome profiles this process created. Used on the way
/// out, where the six-hour staleness window would be pointless because no other
/// owner can exist for them.
fn sweep_own_profiles() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let marker = format!("rustscrapling-cdp-{}-", std::process::id());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&marker) {
            continue;
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
}

pub fn sweep_stale_profiles() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    let cutoff = Duration::from_secs(6 * 60 * 60);
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with("rustscrapling-cdp-") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_dir() {
            continue;
        }
        let abandoned = name.ends_with(".abandoned");
        if !abandoned
            && metadata
                .modified()
                .map(|modified| modified.elapsed().unwrap_or_default() < cutoff)
                .unwrap_or(true)
        {
            continue;
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
}

#[cfg(not(feature = "fetch-integration"))]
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

#[cfg(not(feature = "fetch-integration"))]
fn challenge(body: &[u8]) -> bool {
    let prefix = &body[..body.len().min(16 * 1024)];
    contains_ascii_ignore_case(prefix, b"cf-chl-")
        || contains_ascii_ignore_case(prefix, b"/cdn-cgi/challenge-platform/")
        || (contains_ascii_ignore_case(prefix, b"<title>just a moment")
            && contains_ascii_ignore_case(prefix, b"cloudflare"))
}

#[derive(Deserialize)]
struct WireRequest<'a> {
    #[serde(borrow)]
    token: Cow<'a, str>,
    request: DaemonRequest,
}

#[derive(Serialize)]
struct WireRequestRef<'a> {
    token: &'a str,
    request: &'a DaemonRequest,
}

pub struct DaemonServer {
    state_file: PathBuf,
    address: String,
    has_cloudflare_chrome_hosts: bool,
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl DaemonServer {
    /// Start an authenticated background TCP service bound only to loopback.
    /// The state file is create-new (0600 on Unix); an existing state file
    /// is never overwritten, to avoid hijacking an already running daemon.
    pub async fn start(
        config: DaemonConfig,
        backend: Arc<dyn FetchBackend>,
    ) -> Result<Self, DaemonError> {
        Self::start_with_tools(config, backend, None).await
    }

    /// Start a daemon that also hosts MCP tool calls (`DaemonRequest::Tool`).
    pub async fn start_with_tools(
        config: DaemonConfig,
        backend: Arc<dyn FetchBackend>,
        tools: Option<Arc<dyn ToolHost>>,
    ) -> Result<Self, DaemonError> {
        sweep_stale_profiles();
        reclaim_stale_state(&config.state_file).await?;
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(io_err)?;
        let address = listener.local_addr().map_err(io_err)?.to_string();
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).map_err(|e| DaemonError::new("entropy", e.to_string()))?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let state = StateFile {
            version: 1,
            address: address.clone(),
            token,
            pid: std::process::id(),
        };
        write_state(&config.state_file, &state)?;
        let (stop, stop_rx) = watch::channel(false);
        let path = config.state_file.clone();
        let (persistence, restored) =
            match Persistence::open(&config.state_file, config.learning_ttl) {
                Ok(value) => value,
                Err(error) => {
                    let _ = std::fs::remove_file(&config.state_file);
                    return Err(error);
                }
            };
        let has_cloudflare_chrome_hosts = restored
            .learning
            .iter()
            .any(|entry| entry.cloudflare_chrome);
        let mut shared = Shared::new(backend, config, persistence, restored);
        shared.tools = tools;
        let shared = Arc::new(shared);
        let task = tokio::spawn(serve(
            listener,
            Arc::new(state),
            Arc::clone(&shared),
            stop.clone(),
            stop_rx,
            path.clone(),
        ));
        Ok(Self {
            state_file: path,
            address,
            has_cloudflare_chrome_hosts,
            shared,
            stop,
            task,
        })
    }

    pub fn address(&self) -> &str {
        &self.address
    }
    pub fn state_file(&self) -> &Path {
        &self.state_file
    }
    /// Whether the restored daemon learning state contains at least one
    /// non-expired host that needed Chrome for Cloudflare (D-041, D-059).
    pub fn has_cloudflare_chrome_hosts(&self) -> bool {
        self.has_cloudflare_chrome_hosts
    }

    pub fn request_shutdown(&self) {
        let _ = self.stop.send(true);
    }

    pub async fn wait(self) -> Result<(), DaemonError> {
        self.task
            .await
            .map_err(|e| DaemonError::new("task", e.to_string()))
    }

    /// [`Self::wait`], but SIGTERM/SIGINT (Ctrl-C on Windows) stop the daemon
    /// the same way an authenticated `Stop` does. A service manager stops a
    /// daemon with a signal; without this the state file outlives the process
    /// and every later start has to reclaim it.
    pub async fn wait_or_terminate(mut self) -> Result<(), DaemonError> {
        tokio::select! {
            finished = &mut self.task => {
                return finished.map_err(|e| DaemonError::new("task", e.to_string()));
            }
            received = terminate_signal() => received?,
        }
        sweep_own_profiles();
        let _ = self.stop.send(true);
        self.wait().await
    }
}

#[cfg(unix)]
async fn terminate_signal() -> Result<(), DaemonError> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut terminate = signal(SignalKind::terminate()).map_err(io_err)?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(io_err)?;
    tokio::select! {
        _ = terminate.recv() => {}
        _ = interrupt.recv() => {}
    }
    Ok(())
}

#[cfg(not(unix))]
async fn terminate_signal() -> Result<(), DaemonError> {
    tokio::signal::ctrl_c().await.map_err(io_err)
}

/// Removes a state file whose daemon is provably gone, so a crash, an OOM kill
/// or a reboot does not leave the daemon unable to start until somebody deletes
/// the file by hand. A live daemon is never replaced: when it answers this is
/// `already_running`, and when it cannot be ruled out the file is kept and the
/// start is refused with `stale_state`.
pub async fn reclaim_stale_state(path: &Path) -> Result<(), DaemonError> {
    if std::fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    let client = DaemonClient::from_state_file(path)?;
    let answered = timeout(Duration::from_secs(5), client.status()).await;
    if matches!(answered, Ok(Ok(_))) {
        return Err(DaemonError::new(
            "already_running",
            "a daemon is already serving this state file",
        ));
    }
    if holder_may_be_alive(&client.state).await {
        return Err(DaemonError::new(
            "stale_state",
            "an inactive daemon state file exists and its process may still be running",
        ));
    }
    std::fs::remove_file(path).map_err(io_err)
}

/// Linux names the process behind the recorded pid. Anything other than a
/// running RustScrapling binary cannot be the daemon, including a pid reused
/// after a reboot. A replaced binary shows as `... (deleted)`, which still
/// counts as RustScrapling.
#[cfg(target_os = "linux")]
async fn holder_may_be_alive(state: &StateFile) -> bool {
    match std::fs::read_link(format!("/proc/{}/exe", state.pid)) {
        Ok(exe) => exe
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("rustscrapling")),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Without a process table to consult, only a refused connection proves that
/// nothing serves the recorded loopback port: a live daemon keeps listening
/// until it removes its own state file.
#[cfg(not(target_os = "linux"))]
async fn holder_may_be_alive(state: &StateFile) -> bool {
    !matches!(
        timeout(Duration::from_secs(3), TcpStream::connect(&state.address)).await,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused
    )
}

async fn serve(
    listener: TcpListener,
    state: Arc<StateFile>,
    shared: Arc<Shared>,
    shutdown: watch::Sender<bool>,
    mut stop: watch::Receiver<bool>,
    state_file: PathBuf,
) {
    loop {
        tokio::select! {
            incoming = listener.accept() => {
                if let Ok((socket, peer)) = incoming {
                    if !peer.ip().is_loopback() { continue; }
                    let _ = socket.set_nodelay(true);
                    let state = Arc::clone(&state);
                    let shared = Arc::clone(&shared);
                    let shutdown = shutdown.clone();
                    tokio::spawn(async move { let _ = handle(socket, state, shared, shutdown).await; });
                }
            }
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() { break; }
            }
        }
    }
    let _ = std::fs::remove_file(state_file);
}

async fn handle(
    mut socket: TcpStream,
    state: Arc<StateFile>,
    shared: Arc<Shared>,
    shutdown: watch::Sender<bool>,
) -> Result<(), DaemonError> {
    let mut bufs_guard = PooledBuffersGuard::acquire(&shared.conn_bufs);
    let bufs = bufs_guard.get_mut();

    loop {
        let Some(frame) = timeout(
            shared.config.request_timeout,
            bufs.reader
                .read_frame_slice(&mut socket, &mut bufs.frame_buf, MAX_REQUEST_FRAME),
        )
        .await
        .map_err(|_| DaemonError::new("timeout", "IPC request timed out"))??
        else {
            return Ok(());
        };
        let mut stop_after_reply = false;
        let mut close_after_reply = false;
        let parsed = serde_json::from_slice::<WireRequest<'_>>(frame);
        let response = match parsed {
            Ok(wire) if constant_time_eq(wire.token.as_bytes(), state.token.as_bytes()) => {
                match wire.request {
                    DaemonRequest::Status => DaemonResponse::Status(shared.status(&state.address)),
                    DaemonRequest::Stop => {
                        // Sessions still open here are dropped when the process exits,
                        // after the runtime is gone, so their throwaway Chrome profiles
                        // never reach BrowserClient::shutdown. Remove this process's
                        // profiles before replying, while the paths are still valid.
                        sweep_own_profiles();
                        stop_after_reply = true;
                        close_after_reply = true;
                        DaemonResponse::Stopping
                    }
                    DaemonRequest::Fetch { request } => match shared.fetch(request).await {
                        Ok(reply) => DaemonResponse::Fetch(reply),
                        Err(err) => DaemonResponse::Error(err),
                    },
                    DaemonRequest::NetworkSearch {
                        url_contains,
                        limit,
                    } => match shared.network_search(&url_contains, limit) {
                        Ok(records) => DaemonResponse::NetworkSearch(records),
                        Err(err) => DaemonResponse::Error(err),
                    },
                    DaemonRequest::Tool { name, arguments } => {
                        match shared.tool(&name, arguments).await {
                            Ok(result) => DaemonResponse::Tool(result),
                            Err(err) => DaemonResponse::Error(err),
                        }
                    }
                    DaemonRequest::AuthRelease { session } => {
                        shared.evict_warm_pool_profile(&session);
                        DaemonResponse::AuthReleased {
                            session,
                            released: true,
                        }
                    }
                }
            }
            Ok(_) => {
                close_after_reply = true;
                DaemonResponse::Error(DaemonError::new("unauthorized", "invalid local token"))
            }
            Err(_) => {
                close_after_reply = true;
                DaemonResponse::Error(DaemonError::new("parse", "invalid IPC request"))
            }
        };
        let result =
            match write_frame_into(&mut socket, &response, &mut bufs.write_buf, MAX_REPLY_FRAME)
                .await
            {
                Err(err) if err.kind == "size" => {
                    close_after_reply = true;
                    write_frame_into(
                        &mut socket,
                        &DaemonResponse::Error(err),
                        &mut bufs.write_buf,
                        MAX_REPLY_FRAME,
                    )
                    .await
                }
                result => result,
            };
        if stop_after_reply && result.is_ok() {
            let _ = shutdown.send(true);
        }
        result?;
        if close_after_reply {
            return Ok(());
        }
        if bufs.frame_buf.capacity() > MAX_RETAINED_BUF {
            bufs.frame_buf = Vec::with_capacity(512);
        }
        if bufs.write_buf.capacity() > MAX_RETAINED_BUF {
            bufs.write_buf = Vec::with_capacity(1024);
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

fn io_err(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::new("io", error.to_string())
}

fn write_state(path: &Path, state: &StateFile) -> Result<(), DaemonError> {
    let parent = path
        .parent()
        .ok_or_else(|| DaemonError::new("state", "state file needs a directory"))?;
    let existed = parent.exists();
    std::fs::create_dir_all(parent).map_err(io_err)?;
    if std::fs::symlink_metadata(parent)
        .map_err(io_err)?
        .file_type()
        .is_symlink()
    {
        return Err(DaemonError::new(
            "permission",
            "daemon state directory cannot be a symlink",
        ));
    }
    if existed {
        check_directory(parent)?;
    } else {
        restrict_directory(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(io_err)?;
    let serialized = serde_json::to_vec(state).map_err(io_err)?;
    file.write_all(&serialized).map_err(io_err)?;
    file.sync_all().map_err(io_err)?;
    Ok(())
}

#[cfg(unix)]
fn restrict_directory(path: &Path) -> Result<(), DaemonError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(io_err)
}

#[cfg(unix)]
fn check_directory(path: &Path) -> Result<(), DaemonError> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(io_err)?;
    let mode = meta.permissions().mode();
    // Do not chmod an arbitrary existing directory (e.g. /tmp), even if the
    // caller accidentally supplied it. This can lock other users out.
    if mode & 0o077 != 0 {
        return Err(DaemonError::new(
            "permission",
            "existing state directory must have mode 0700 (or stricter)",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn check_directory(path: &Path) -> Result<(), DaemonError> {
    // Do not rewrite ACLs on arbitrary existing directories (for example a
    // user's home directory supplied accidentally via --state-file).
    let default_dir = DaemonConfig::default().state_file;
    let is_default = default_dir.parent().is_some_and(|parent| parent == path);
    if !is_default && !path.join(".rustscrapling-private").is_file() {
        return Err(DaemonError::new(
            "permission",
            "existing state directory is not managed by RustScrapling",
        ));
    }
    restrict_directory(path)
}

#[cfg(windows)]
fn restrict_directory(path: &Path) -> Result<(), DaemonError> {
    let username = std::process::Command::new("whoami")
        .output()
        .map_err(io_err)?;
    if !username.status.success() {
        return Err(DaemonError::new(
            "permission",
            "cannot determine Windows account",
        ));
    }
    let account = String::from_utf8_lossy(&username.stdout).trim().to_owned();
    let grant = format!("{account}:(OI)(CI)F");
    let result = std::process::Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(grant)
        .output()
        .map_err(io_err)?;
    if !result.status.success() {
        return Err(DaemonError::new(
            "permission",
            "could not restrict Windows daemon state directory ACL",
        ));
    }
    std::fs::write(
        path.join(".rustscrapling-private"),
        b"rustscrapling-managed-v1\n",
    )
    .map_err(io_err)?;
    Ok(())
}

struct PooledConn {
    stream: TcpStream,
    reader: FrameReader,
    frame_buf: Vec<u8>,
    write_buf: Vec<u8>,
}

pub struct DaemonClient {
    state: StateFile,
    addr: std::net::SocketAddr,
    pool: SyncMutex<Vec<PooledConn>>,
}

impl DaemonClient {
    pub fn from_state_file(path: impl AsRef<Path>) -> Result<Self, DaemonError> {
        let path = path.as_ref();
        let meta = std::fs::symlink_metadata(path).map_err(io_err)?;
        Self::from_state_file_with_meta(path, &meta)
    }

    /// Single-`lstat` fast-fail loader: returns `Ok(None)` immediately when the
    /// state file does not exist instead of issuing a separate `exists()` stat.
    fn try_from_state_file(path: &Path) -> Result<Option<Self>, DaemonError> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(io_err(err)),
        };
        Self::from_state_file_with_meta(path, &meta).map(Some)
    }

    fn from_state_file_with_meta(
        path: &Path,
        meta: &std::fs::Metadata,
    ) -> Result<Self, DaemonError> {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(DaemonError::new(
                "permission",
                "daemon state must be a regular file",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(DaemonError::new(
                    "permission",
                    "daemon state file must be private (0600)",
                ));
            }
        }
        let content = std::fs::read(path).map_err(io_err)?;
        let state: StateFile = serde_json::from_slice(&content).map_err(io_err)?;
        if state.version != 1 || state.token.len() != 64 {
            return Err(DaemonError::new("state", "unsupported daemon state file"));
        }
        let addr = state
            .address
            .parse::<std::net::SocketAddr>()
            .map_err(io_err)?;
        if !addr.ip().is_loopback() {
            return Err(DaemonError::new(
                "state",
                "refusing non-loopback daemon address",
            ));
        }
        Ok(Self {
            state,
            addr,
            pool: SyncMutex::new(Vec::new()),
        })
    }

    /// Fast-fail daemon discovery returning both the warm-pooled [`DaemonClient`]
    /// and the probed [`Status`] in a single IPC round-trip.
    ///
    /// When no daemon is running (missing state file or refused loopback socket),
    /// returns `Ok(None)` in sub-millisecond time (< 0.2ms typical). When a
    /// daemon IS running, the verified socket is retained in the client's
    /// connection pool so the immediately following `fetch()`/`tool()` reuses it
    /// with zero extra TCP handshake. Authentication and state-file errors
    /// propagate so tampered credentials never silently fall back.
    pub async fn discover_with_status(
        path: impl AsRef<Path>,
    ) -> Result<Option<(Self, Status)>, DaemonError> {
        let Some(client) = Self::try_from_state_file(path.as_ref())? else {
            return Ok(None);
        };
        match client.probe_status().await {
            Ok(status) => Ok(Some((client, status))),
            Err(e) if e.kind == "io" || e.kind == "timeout" => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `None` when there is no active daemon; callers may fall back to direct
    /// fetching. Authentication errors remain errors, not silent fallback.
    pub async fn discover(path: impl AsRef<Path>) -> Result<Option<Self>, DaemonError> {
        Self::discover_with_status(path)
            .await
            .map(|opt| opt.map(|(client, _)| client))
    }

    /// Fast-fail liveness check: returns `true` only when a state file exists
    /// and its loopback socket accepts a connection within the tight probe
    /// timeout. Returns `false` in < 0.2ms when no daemon is running.
    pub async fn probe_fast(path: impl AsRef<Path>) -> bool {
        let Ok(Some(client)) = Self::try_from_state_file(path.as_ref()) else {
            return false;
        };
        timeout(FAST_PROBE_CONNECT_TIMEOUT, TcpStream::connect(client.addr))
            .await
            .is_ok_and(|res| res.is_ok())
    }

    async fn probe_status(&self) -> Result<Status, DaemonError> {
        let mut conn = self
            .connect_with_timeout(FAST_PROBE_CONNECT_TIMEOUT)
            .await?;
        let response = self
            .exchange_with_timeout(&mut conn, &DaemonRequest::Status, FAST_PROBE_REPLY_TIMEOUT)
            .await?;
        match response {
            DaemonResponse::Status(status) => {
                let mut pool = lock_sync(&self.pool);
                if pool.len() < MAX_POOLED_CONNS {
                    pool.push(conn);
                }
                Ok(status)
            }
            DaemonResponse::Error(err) => Err(err),
            _ => Err(DaemonError::new("protocol", "expected status")),
        }
    }

    async fn connect_fresh(&self) -> Result<PooledConn, DaemonError> {
        self.connect_with_timeout(Duration::from_secs(3)).await
    }

    async fn connect_with_timeout(
        &self,
        connect_timeout: Duration,
    ) -> Result<PooledConn, DaemonError> {
        let stream = timeout(connect_timeout, TcpStream::connect(self.addr))
            .await
            .map_err(|_| DaemonError::new("timeout", "daemon connection timeout"))?
            .map_err(io_err)?;
        let _ = stream.set_nodelay(true);
        Ok(PooledConn {
            stream,
            reader: FrameReader::new(),
            frame_buf: Vec::with_capacity(1024),
            write_buf: Vec::with_capacity(512),
        })
    }

    async fn exchange(
        &self,
        conn: &mut PooledConn,
        request: &DaemonRequest,
    ) -> Result<DaemonResponse, DaemonError> {
        self.exchange_with_timeout(conn, request, Duration::from_secs(70))
            .await
    }

    async fn exchange_with_timeout(
        &self,
        conn: &mut PooledConn,
        request: &DaemonRequest,
        reply_timeout: Duration,
    ) -> Result<DaemonResponse, DaemonError> {
        write_frame_into(
            &mut conn.stream,
            &WireRequestRef {
                token: &self.state.token,
                request,
            },
            &mut conn.write_buf,
            MAX_REQUEST_FRAME,
        )
        .await?;
        let Some(frame) = timeout(
            reply_timeout,
            conn.reader
                .read_frame_slice(&mut conn.stream, &mut conn.frame_buf, MAX_REPLY_FRAME),
        )
        .await
        .map_err(|_| DaemonError::new("timeout", "daemon reply timeout"))??
        else {
            return Err(DaemonError::new("protocol", "unexpected end of IPC stream"));
        };
        serde_json::from_slice(frame).map_err(io_err)
    }

    async fn call(&self, request: DaemonRequest) -> Result<DaemonResponse, DaemonError> {
        let is_stop = matches!(request, DaemonRequest::Stop);
        let pooled = lock_sync(&self.pool).pop();
        let (mut conn, response) = if let Some(mut conn) = pooled {
            match self.exchange(&mut conn, &request).await {
                Ok(resp) => (conn, resp),
                Err(err) if err.kind == "io" || err.kind == "protocol" => {
                    // Warm connection may have been closed while idle; retry once on a fresh socket.
                    let mut fresh = self.connect_fresh().await?;
                    let resp = self.exchange(&mut fresh, &request).await?;
                    (fresh, resp)
                }
                Err(err) => return Err(err),
            }
        } else {
            let mut fresh = self.connect_fresh().await?;
            let resp = self.exchange(&mut fresh, &request).await?;
            (fresh, resp)
        };
        if !is_stop && !matches!(response, DaemonResponse::Error(_)) {
            if conn.frame_buf.capacity() > MAX_RETAINED_BUF {
                conn.frame_buf = Vec::with_capacity(1024);
            }
            if conn.write_buf.capacity() > MAX_RETAINED_BUF {
                conn.write_buf = Vec::with_capacity(512);
            }
            let mut pool = lock_sync(&self.pool);
            if pool.len() < MAX_POOLED_CONNS {
                pool.push(conn);
            }
        }
        if let DaemonResponse::Error(err) = response {
            return Err(err);
        }
        Ok(response)
    }

    pub async fn status(&self) -> Result<Status, DaemonError> {
        match self.call(DaemonRequest::Status).await? {
            DaemonResponse::Status(s) => Ok(s),
            _ => Err(DaemonError::new("protocol", "expected status")),
        }
    }

    pub async fn stop(&self) -> Result<(), DaemonError> {
        match self.call(DaemonRequest::Stop).await? {
            DaemonResponse::Stopping => Ok(()),
            _ => Err(DaemonError::new("protocol", "expected stopping")),
        }
    }

    pub async fn fetch(&self, request: FetchRequest) -> Result<FetchResult, DaemonError> {
        match self.call(DaemonRequest::Fetch { request }).await? {
            DaemonResponse::Fetch(result) => Ok(result),
            _ => Err(DaemonError::new("protocol", "expected fetch result")),
        }
    }

    /// Call an MCP tool on the daemon-hosted executor.
    pub async fn tool(
        &self,
        name: impl Into<String>,
        arguments: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value, DaemonError> {
        match self
            .call(DaemonRequest::Tool {
                name: name.into(),
                arguments,
            })
            .await?
        {
            DaemonResponse::Tool(result) => Ok(result),
            DaemonResponse::Error(error) => Err(error),
            _ => Err(DaemonError::new("protocol", "expected tool result")),
        }
    }

    /// Search recent completed daemon fetches; browser CDP subrequests are not captured.
    pub async fn network_search(
        &self,
        url_contains: impl Into<String>,
        limit: usize,
    ) -> Result<Vec<NetworkRecord>, DaemonError> {
        match self
            .call(DaemonRequest::NetworkSearch {
                url_contains: url_contains.into(),
                limit,
            })
            .await?
        {
            DaemonResponse::NetworkSearch(records) => Ok(records),
            _ => Err(DaemonError::new(
                "protocol",
                "expected network search result",
            )),
        }
    }

    /// Ask the daemon to release any open browser handles for an auth profile (#122 M2).
    pub async fn release_auth_profile(
        &self,
        session: impl Into<String>,
    ) -> Result<bool, DaemonError> {
        match self
            .call(DaemonRequest::AuthRelease {
                session: session.into(),
            })
            .await?
        {
            DaemonResponse::AuthReleased { released, .. } => Ok(released),
            DaemonResponse::Error(error) => Err(error),
            _ => Err(DaemonError::new(
                "protocol",
                "expected auth release confirmation",
            )),
        }
    }
}

/// Reusable buffered line-frame reader avoiding per-request 64 KiB heap allocations.
struct FrameReader {
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
}

impl FrameReader {
    fn new() -> Self {
        Self {
            buf: vec![0u8; IO_BUF_SIZE],
            pos: 0,
            filled: 0,
        }
    }

    fn reset(&mut self) {
        self.pos = 0;
        self.filled = 0;
    }

    /// Reads the next `\n`-delimited frame, borrowing directly from the internal
    /// read buffer when a full frame is already available (zero intermediate copy)
    /// and falling back to `overflow` only when a frame spans multiple reads.
    /// Returns `Ok(None)` on clean EOF at a frame boundary.
    async fn read_frame_slice<'a>(
        &'a mut self,
        stream: &mut TcpStream,
        overflow: &'a mut Vec<u8>,
        max: usize,
    ) -> Result<Option<&'a [u8]>, DaemonError> {
        // Fast path 1: complete frame already buffered from a previous read.
        if self.pos < self.filled {
            if let Some(nl) = self.buf[self.pos..self.filled]
                .iter()
                .position(|&b| b == b'\n')
            {
                if nl > max {
                    return Err(frame_too_large(max));
                }
                let start = self.pos;
                self.pos += nl + 1;
                return Ok(Some(&self.buf[start..start + nl]));
            }
        } else {
            // Fast path 2: buffer empty -> single read contains a full frame.
            self.pos = 0;
            self.filled = stream.read(&mut self.buf).await.map_err(io_err)?;
            if self.filled == 0 {
                return Ok(None);
            }
            if let Some(nl) = self.buf[..self.filled].iter().position(|&b| b == b'\n') {
                if nl > max {
                    return Err(frame_too_large(max));
                }
                self.pos = nl + 1;
                return Ok(Some(&self.buf[..nl]));
            }
        }

        // Slow path: frame spans multiple reads -> accumulate in reusable `overflow`.
        overflow.clear();
        loop {
            if self.pos < self.filled {
                let avail = &self.buf[self.pos..self.filled];
                if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
                    if overflow.len() + nl > max {
                        return Err(frame_too_large(max));
                    }
                    overflow.extend_from_slice(&avail[..nl]);
                    self.pos += nl + 1;
                    return Ok(Some(overflow.as_slice()));
                }
                if overflow.len() + avail.len() > max {
                    return Err(frame_too_large(max));
                }
                overflow.extend_from_slice(avail);
                self.pos = self.filled;
            }
            self.pos = 0;
            self.filled = stream.read(&mut self.buf).await.map_err(io_err)?;
            if self.filled == 0 {
                if overflow.is_empty() {
                    return Ok(None);
                }
                return Err(DaemonError::new("protocol", "unexpected end of IPC stream"));
            }
        }
    }
}

async fn write_frame_into<T: Serialize>(
    stream: &mut TcpStream,
    object: &T,
    buf: &mut Vec<u8>,
    max: usize,
) -> Result<(), DaemonError> {
    encode_ipc_frame_into(object, buf, max)?;
    stream.write_all(buf).await.map_err(io_err)
}

fn frame_too_large(max: usize) -> DaemonError {
    DaemonError::new(
        "size",
        format!("IPC frame exceeds {}MiB", max / (1024 * 1024)),
    )
}

#[cfg(all(test, target_os = "linux"))]
mod stale_state_tests {
    use super::*;

    fn private_state(name: &str, pid: u32) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-reclaim-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        restrict_directory(&dir).unwrap();
        // A loopback port nobody listens on: bound, then released.
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .to_string();
        let path = dir.join("daemon.json");
        let state = StateFile {
            version: 1,
            address,
            token: "a".repeat(64),
            pid,
        };
        write_state(&path, &state).unwrap();
        path
    }

    #[tokio::test]
    async fn a_dead_holder_is_reclaimed() {
        let mut exited = std::process::Command::new("true").spawn().unwrap();
        let pid = exited.id();
        exited.wait().unwrap();
        let path = private_state("dead", pid);
        reclaim_stale_state(&path).await.unwrap();
        assert!(!path.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[tokio::test]
    async fn a_running_rustscrapling_holder_is_never_replaced() {
        // This test binary is `rustscrapling_daemon-*`, so its own pid stands in
        // for a daemon that is alive but not answering.
        let path = private_state("alive", std::process::id());
        let refused = reclaim_stale_state(&path).await.unwrap_err();
        assert_eq!(refused.kind, "stale_state");
        assert!(path.exists());
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

impl Shared {
    fn active_learned_sites(&self) -> usize {
        let now = Instant::now();
        read_sync(&self.learning)
            .values()
            .filter(|r| r.expires > now)
            .count()
    }

    fn read_browser_idle_stats(&self) -> (u64, u64) {
        read_sync(&self.browser_idle_stats)
            .as_ref()
            .map(|f| f())
            .unwrap_or((0, 0))
    }

    fn read_warm_pool_stats(&self) -> WarmPoolStatus {
        read_sync(&self.warm_pool_stats)
            .as_ref()
            .map(|f| f())
            .unwrap_or_default()
    }

    fn evict_warm_pool_profile(&self, profile_key: &str) -> usize {
        read_sync(&self.warm_pool_evictor)
            .as_ref()
            .map(|f| f(profile_key))
            .unwrap_or(0)
    }
}

impl DaemonServer {
    /// Attach a callback returning `(browsers_closed_idle, browser_idle_relaunches)`
    /// for `DaemonRequest::Status` (#109).
    pub fn set_browser_idle_stats(&self, provider: IdleStatsFn) {
        *write_sync(&self.shared.browser_idle_stats) = Some(provider);
    }

    /// Attach a lock-free telemetry callback returning [`WarmPoolStatus`]
    /// for `DaemonRequest::Status` (De-Obscura Pillar B).
    pub fn set_warm_pool_stats(&self, provider: WarmPoolStatsFn) {
        *write_sync(&self.shared.warm_pool_stats) = Some(provider);
    }

    /// Attach a callback invoked on `DaemonRequest::AuthRelease` to evict any
    /// idle warm browser slots bound to that profile key.
    pub fn set_warm_pool_evictor(&self, evictor: WarmPoolEvictorFn) {
        *write_sync(&self.shared.warm_pool_evictor) = Some(evictor);
    }

    /// Wire a [`WarmBrowserPool`] directly into daemon status reporting and
    /// `AuthRelease` profile eviction in one call.
    pub fn attach_warm_pool<F: SlotFactory>(&self, pool: &WarmBrowserPool<F>) {
        self.set_warm_pool_stats(pool.stats_provider());
        self.set_warm_pool_evictor(pool.profile_evictor());
    }
}

type IdleStatsFn = Arc<dyn Fn() -> (u64, u64) + Send + Sync>;
type WarmPoolStatsFn = Arc<dyn Fn() -> WarmPoolStatus + Send + Sync>;
type WarmPoolEvictorFn = Arc<dyn Fn(&str) -> usize + Send + Sync>;

#[cfg(test)]
mod cloudflare_prewarm_state_tests {
    use super::*;

    struct ScriptedBackend(Mutex<VecDeque<FetchResult>>);

    impl FetchBackend for ScriptedBackend {
        fn fetch<'a>(&'a self, _request: FetchRequest) -> FetchFuture<'a> {
            Box::pin(async move {
                Ok(self
                    .0
                    .lock()
                    .await
                    .pop_front()
                    .expect("scripted fetch response"))
            })
        }
    }

    fn ok_page(url: &str, tier: FetchTier, protocol: Option<&str>) -> FetchResult {
        FetchResult {
            status: 200,
            final_url: url.into(),
            headers: vec![("content-type".into(), "text/html".into())],
            body: format!(
                "<html><body><main>{}</main></body></html>",
                "Readable body text for daemon learning test. ".repeat(10)
            )
            .into_bytes(),
            tier,
            protocol: protocol.map(str::to_owned),
            actions: Vec::new(),
            auth: None,
        }
    }

    #[tokio::test]
    async fn cloudflare_chrome_hosts_gate_startup_prewarm_and_survive_http_replay() {
        let dir =
            std::env::temp_dir().join(format!("rustscrapling-cf-prewarm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        restrict_directory(&dir).unwrap();
        let state_file = dir.join("daemon.json");

        // 1) Fresh state has no learned Cloudflare-Chrome hosts.
        let cfg = DaemonConfig {
            state_file: state_file.clone(),
            site_interval: Duration::ZERO,
            ..DaemonConfig::default()
        };
        let backend = Arc::new(ScriptedBackend(Mutex::new(VecDeque::from([
            ok_page("https://plain.example/", FetchTier::Http, Some("HTTP/2")),
            ok_page("https://spa.example/", FetchTier::Browser, Some("CDP")),
        ]))));
        let daemon = DaemonServer::start(cfg.clone(), backend).await.unwrap();
        assert!(!daemon.has_cloudflare_chrome_hosts());
        let client = DaemonClient::discover(&state_file).await.unwrap().unwrap();
        client
            .fetch(FetchRequest::get("https://plain.example/"))
            .await
            .unwrap();
        client
            .fetch(FetchRequest::get("https://spa.example/"))
            .await
            .unwrap();
        client.stop().await.unwrap();
        daemon.wait().await.unwrap();

        // 2) Restart with only HTTP + Obscura hosts: still no Chrome pre-warm.
        let backend = Arc::new(ScriptedBackend(Mutex::new(VecDeque::from([
            ok_page(
                "https://cf.example/",
                FetchTier::Browser,
                Some("CDP; fallback=chrome; reason=blocked"),
            ),
            // D-049 clearance replay over HTTP keeps the Cloudflare-Chrome flag.
            ok_page("https://cf.example/p2", FetchTier::Http, Some("HTTP/2")),
        ]))));
        let daemon = DaemonServer::start(cfg.clone(), backend).await.unwrap();
        assert!(
            !daemon.has_cloudflare_chrome_hosts(),
            "HTTP and Obscura hosts must not trigger Chrome pre-warm"
        );
        let client = DaemonClient::discover(&state_file).await.unwrap().unwrap();
        client
            .fetch(FetchRequest::get("https://cf.example/"))
            .await
            .unwrap();
        client
            .fetch(FetchRequest::get("https://cf.example/p2"))
            .await
            .unwrap();
        client.stop().await.unwrap();
        daemon.wait().await.unwrap();

        // 3) Restart after learning a Cloudflare-Chrome host: pre-warm enabled.
        let backend = Arc::new(ScriptedBackend(Mutex::new(VecDeque::new())));
        let daemon = DaemonServer::start(cfg, backend).await.unwrap();
        assert!(
            daemon.has_cloudflare_chrome_hosts(),
            "persisted Cloudflare-Chrome host must enable Chrome pre-warm after restart"
        );
        daemon.request_shutdown();
        daemon.wait().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn legacy_learning_db_without_cloudflare_column_migrates_cleanly() {
        let dir =
            std::env::temp_dir().join(format!("rustscrapling-cf-migrate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        restrict_directory(&dir).unwrap();
        let state_file = dir.join("daemon.json");
        let db_path = dir.join("daemon.json.sqlite3");
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE daemon_learning (
                     host TEXT PRIMARY KEY NOT NULL,
                     tier TEXT NOT NULL,
                     expires_ms INTEGER NOT NULL
                 );",
            )
            .unwrap();
            let future_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64
                + 60_000;
            conn.execute(
                "INSERT INTO daemon_learning(host, tier, expires_ms) VALUES ('legacy.example', 'browser', ?1)",
                rusqlite::params![future_ms],
            )
            .unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let cfg = DaemonConfig {
            state_file: state_file.clone(),
            site_interval: Duration::ZERO,
            ..DaemonConfig::default()
        };
        let backend = Arc::new(ScriptedBackend(Mutex::new(VecDeque::new())));
        let daemon = DaemonServer::start(cfg, backend).await.unwrap();
        assert!(
            !daemon.has_cloudflare_chrome_hosts(),
            "legacy browser row defaults cloudflare=0"
        );
        daemon.request_shutdown();
        daemon.wait().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_cache_key_matches_serde_json_byte_for_byte() {
        let mut with_headers = FetchRequest::get("https://example.com/a");
        with_headers
            .headers
            .insert("Accept".into(), "text/html".into());
        let mut with_body = FetchRequest::get("https://example.com/post");
        with_body.method = "POST".into();
        with_body.body = Some(b"hello".to_vec());
        let with_quotes = FetchRequest::get(r#"https://example.com/?q="test"\x"#);

        for req in [
            FetchRequest::get("https://example.com/page/0"),
            FetchRequest {
                tier: FetchTier::Http,
                ..FetchRequest::get("https://example.com/http")
            },
            FetchRequest {
                tier: FetchTier::Browser,
                ..FetchRequest::get("https://example.com/browser")
            },
            FetchRequest {
                tier: FetchTier::Headed,
                ..FetchRequest::get("https://example.com/headed")
            },
            with_headers,
            with_body,
            with_quotes,
        ] {
            let fast = request_cache_key(&req).unwrap();
            let serde = serde_json::to_string(&req).unwrap();
            assert_eq!(fast, serde);
        }
    }
}
