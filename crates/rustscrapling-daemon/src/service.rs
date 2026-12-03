use crate::persistence::{
    safe_request, safe_response, Persistence, Restored, MAX_CACHE_BODY, MAX_CACHE_ENTRIES,
};
use crate::protocol::{
    DaemonError, DaemonRequest, DaemonResponse, FetchRequest, FetchResult, FetchTier,
    NetworkRecord, Status,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Mutex, OnceCell};
use tokio::time::{sleep_until, timeout, timeout_at, Instant};
use url::Url;

const MAX_FRAME: usize = 16 * 1024 * 1024;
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
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct ProbePolicy {
    interval: Duration,
    every: u64,
}

impl ProbePolicy {
    fn from_env() -> Self {
        let interval_secs = std::env::var("RUSTSCRAPLING_DAEMON_PROBE_INTERVAL_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(600);
        let every = std::env::var("RUSTSCRAPLING_DAEMON_PROBE_EVERY")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(5);
        Self {
            interval: Duration::from_secs(interval_secs),
            every,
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
    expires: Instant,
    hits_since_probe: u64,
    last_probe: Instant,
}

type Inflight = OnceCell<Result<FetchResult, DaemonError>>;

struct Shared {
    backend: Arc<dyn FetchBackend>,
    tools: Option<Arc<dyn ToolHost>>,
    config: DaemonConfig,
    probe_policy: ProbePolicy,
    persistence: Persistence,
    inflight: Mutex<HashMap<String, Arc<Inflight>>>,
    hosts: Mutex<HashMap<String, Arc<Mutex<Instant>>>>,
    cache: Mutex<HashMap<String, Cached>>,
    learning: Mutex<HashMap<String, Learned>>,
    network: Mutex<VecDeque<NetworkRecord>>,
    requests: AtomicU64,
    upstream: AtomicU64,
    coalesced: AtomicU64,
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
            config,
            probe_policy: ProbePolicy::from_env(),
            persistence,
            inflight: Mutex::new(HashMap::new()),
            hosts: Mutex::new(HashMap::new()),
            cache: Mutex::new(
                restored
                    .cache
                    .into_iter()
                    .filter_map(|(key, response, age)| {
                        now.checked_sub(age)
                            .map(|created| (key, Cached { response, created }))
                    })
                    .collect(),
            ),
            learning: Mutex::new(
                restored
                    .learning
                    .into_iter()
                    .filter_map(|(host, tier, remaining)| {
                        now.checked_add(remaining).map(|expires| {
                            (
                                host,
                                Learned {
                                    tier,
                                    expires,
                                    hits_since_probe: 0,
                                    last_probe: now,
                                },
                            )
                        })
                    })
                    .collect(),
            ),
            network: Mutex::new(VecDeque::new()),
            requests: AtomicU64::new(0),
            upstream: AtomicU64::new(0),
            coalesced: AtomicU64::new(0),
        }
    }

    async fn fetch(&self, request: FetchRequest) -> Result<FetchResult, DaemonError> {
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
        let key = serde_json::to_string(&request)
            .map_err(|e| DaemonError::new("parse", e.to_string()))?;
        self.requests.fetch_add(1, Ordering::Relaxed);
        // Never merge mutating requests. Repeating an identical POST may be
        // intentional and must reach the upstream for each invocation.
        if request.method != "GET" && request.method != "HEAD" {
            return self.fetch_once(request, &key, &url).await;
        }
        let cell = {
            let mut flights = self.inflight.lock().await;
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
        let mut flights = self.inflight.lock().await;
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
        let host = url
            .host_str()
            .expect("validated in fetch")
            .to_ascii_lowercase();
        let original_tier = request.tier;
        // One deadline covers the learned-route attempt and its retry through
        // `auto`. Work that outlives the caller's budget only holds the
        // browser the next request is waiting for.
        let deadline = Instant::now() + self.config.request_timeout;
        if original_tier == FetchTier::Auto {
            let now = Instant::now();
            let mut learned = self.learning.lock().await;
            learned.retain(|_, record| record.expires > now);
            if let Some(record) = learned.get_mut(&host) {
                let expensive = matches!(record.tier, FetchTier::Browser | FetchTier::Headed);
                let due_by_count = self.probe_policy.every > 0
                    && record.hits_since_probe + 1 >= self.probe_policy.every;
                let due_by_time = !self.probe_policy.interval.is_zero()
                    && now.saturating_duration_since(record.last_probe)
                        >= self.probe_policy.interval;
                if expensive && (due_by_count || due_by_time) {
                    // Explore cheaper tiers via `auto` so hosts temporarily
                    // learned as Browser can recover to fast HTTP (#42).
                    record.hits_since_probe = 0;
                    record.last_probe = now;
                    request.tier = FetchTier::Auto;
                } else {
                    record.hits_since_probe = record.hits_since_probe.saturating_add(1);
                    request.tier = record.tier;
                }
            }
        }
        let cached = if request.method == "GET" {
            self.cache
                .lock()
                .await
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
        let limiter = {
            let mut map = self.hosts.lock().await;
            map.entry(host.clone())
                .or_insert_with(|| Arc::new(Mutex::new(Instant::now())))
                .clone()
        };
        {
            let mut next = limiter.lock().await;
            sleep_until(*next).await;
            *next = Instant::now() + self.config.site_interval;
        }
        self.upstream.fetch_add(1, Ordering::Relaxed);
        let mut result = timeout_at(deadline, self.backend.fetch(request.clone()))
            .await
            .map_err(|_| DaemonError::new("timeout", "upstream fetch exceeded deadline"))?;
        // A learned browser route might have gone stale; let the policy retry
        // from HTTP only for an error the other tier can plausibly fix.
        if result.as_ref().err().is_some_and(retryable_backend_error)
            && request.tier != original_tier
            && original_tier == FetchTier::Auto
        {
            request.tier = FetchTier::Auto;
            tokio::time::sleep(self.config.site_interval).await;
            self.upstream.fetch_add(1, Ordering::Relaxed);
            result = timeout_at(deadline, self.backend.fetch(request.clone()))
                .await
                .map_err(|_| DaemonError::new("timeout", "fallback fetch exceeded deadline"))?;
        }
        let result = result?;
        self.record_network(&request, &result).await;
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
            let now = Instant::now();
            let mut learned = self.learning.lock().await;
            let (hits_since_probe, last_probe) = match learned.get(&host) {
                Some(prev) if prev.tier == result.tier => (prev.hits_since_probe, prev.last_probe),
                _ => (0, now),
            };
            learned.insert(
                host.clone(),
                Learned {
                    tier: result.tier,
                    expires: now + self.config.learning_ttl,
                    hits_since_probe,
                    last_probe,
                },
            );
            drop(learned);
            self.persistence
                .save_learning(host, result.tier, self.config.learning_ttl)
                .await;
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
        let mut cache = self.cache.lock().await;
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
                created: Instant::now(),
            },
        );
        drop(cache);
        if persistable {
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
        self.cache.lock().await.remove(key);
        self.persistence.evict_cache(key.to_owned()).await;
    }

    async fn record_network(&self, request: &FetchRequest, result: &FetchResult) {
        let Ok(mut url) = Url::parse(&request.url) else {
            return;
        };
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
            url: url.to_string(),
            method: request.method.clone(),
            status: result.status,
            tier: result.tier,
        };
        let mut network = self.network.lock().await;
        if network.len() == MAX_NETWORK_RECORDS {
            network.pop_front();
        }
        network.push_back(record);
    }

    async fn network_search(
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
        let records = self.network.lock().await;
        Ok(records
            .iter()
            .rev()
            .filter(|record| record.url.contains(url_contains))
            .take(limit)
            .cloned()
            .collect())
    }

    async fn status(&self, address: &str) -> Status {
        Status {
            pid: std::process::id(),
            address: address.into(),
            requests: self.requests.load(Ordering::Relaxed),
            upstream_requests: self.upstream.load(Ordering::Relaxed),
            coalesced_requests: self.coalesced.load(Ordering::Relaxed),
            cache_entries: self.cache.lock().await.len(),
            learned_sites: self
                .learning
                .lock()
                .await
                .iter()
                .filter(|(_, r)| r.expires > Instant::now())
                .count(),
        }
    }
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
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
fn challenge(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(&body[..body.len().min(16 * 1024)]).to_ascii_lowercase();
    text.contains("cf-chl-")
        || text.contains("/cdn-cgi/challenge-platform/")
        || (text.contains("<title>just a moment") && text.contains("cloudflare"))
}

#[derive(Serialize, Deserialize)]
struct WireRequest {
    token: String,
    request: DaemonRequest,
}

pub struct DaemonServer {
    state_file: PathBuf,
    address: String,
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
        let mut shared = Shared::new(backend, config, persistence, restored);
        shared.tools = tools;
        let shared = Arc::new(shared);
        let task = tokio::spawn(serve(
            listener,
            state,
            shared,
            stop.clone(),
            stop_rx,
            path.clone(),
        ));
        Ok(Self {
            state_file: path,
            address,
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
    state: StateFile,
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
                    let state = state.clone();
                    let shared = shared.clone();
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
    state: StateFile,
    shared: Arc<Shared>,
    shutdown: watch::Sender<bool>,
) -> Result<(), DaemonError> {
    let data = timeout(shared.config.request_timeout, read_frame(&mut socket))
        .await
        .map_err(|_| DaemonError::new("timeout", "IPC request timed out"))??;
    let mut stop_after_reply = false;
    let response = match serde_json::from_slice::<WireRequest>(&data) {
        Ok(wire) if constant_time_eq(wire.token.as_bytes(), state.token.as_bytes()) => match wire
            .request
        {
            DaemonRequest::Status => DaemonResponse::Status(shared.status(&state.address).await),
            DaemonRequest::Stop => {
                // Sessions still open here are dropped when the process exits,
                // after the runtime is gone, so their throwaway Chrome profiles
                // never reach BrowserClient::shutdown. Remove this process's
                // profiles before replying, while the paths are still valid.
                sweep_own_profiles();
                stop_after_reply = true;
                DaemonResponse::Stopping
            }
            DaemonRequest::Fetch { request } => match shared.fetch(request).await {
                Ok(reply) => DaemonResponse::Fetch(reply),
                Err(err) => DaemonResponse::Error(err),
            },
            DaemonRequest::NetworkSearch {
                url_contains,
                limit,
            } => match shared.network_search(&url_contains, limit).await {
                Ok(records) => DaemonResponse::NetworkSearch(records),
                Err(err) => DaemonResponse::Error(err),
            },
            DaemonRequest::Tool { name, arguments } => match &shared.tools {
                Some(tools) => match tools.call(&name, arguments).await {
                    Ok(result) => DaemonResponse::Tool(result),
                    Err(err) => DaemonResponse::Error(err),
                },
                None => DaemonResponse::Error(DaemonError::new(
                    "unsupported",
                    "this daemon does not host browser/HTTP sessions",
                )),
            },
        },
        Ok(_) => DaemonResponse::Error(DaemonError::new("unauthorized", "invalid local token")),
        Err(_) => DaemonResponse::Error(DaemonError::new("parse", "invalid IPC request")),
    };
    let result = match write_frame(&mut socket, &response).await {
        Err(err) if err.kind == "size" => {
            write_frame(&mut socket, &DaemonResponse::Error(err)).await
        }
        result => result,
    };
    if stop_after_reply && result.is_ok() {
        let _ = shutdown.send(true);
    }
    result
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

pub struct DaemonClient {
    state: StateFile,
}

impl DaemonClient {
    pub fn from_state_file(path: impl AsRef<Path>) -> Result<Self, DaemonError> {
        let path = path.as_ref();
        let meta = std::fs::symlink_metadata(path).map_err(io_err)?;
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
        Ok(Self { state })
    }

    /// `None` when there is no active daemon; callers may fall back to direct
    /// fetching. Authentication errors remain errors, not silent fallback.
    pub async fn discover(path: impl AsRef<Path>) -> Result<Option<Self>, DaemonError> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(None);
        }
        let client = Self::from_state_file(path)?;
        match client.status().await {
            Ok(_) => Ok(Some(client)),
            Err(e) if e.kind == "io" || e.kind == "timeout" => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn call(&self, request: DaemonRequest) -> Result<DaemonResponse, DaemonError> {
        let mut socket = timeout(
            Duration::from_secs(3),
            TcpStream::connect(&self.state.address),
        )
        .await
        .map_err(|_| DaemonError::new("timeout", "daemon connection timeout"))?
        .map_err(io_err)?;
        write_frame(
            &mut socket,
            &WireRequest {
                token: self.state.token.clone(),
                request,
            },
        )
        .await?;
        let response = timeout(Duration::from_secs(70), read_frame(&mut socket))
            .await
            .map_err(|_| DaemonError::new("timeout", "daemon reply timeout"))??;
        let response: DaemonResponse = serde_json::from_slice(&response).map_err(io_err)?;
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
}

async fn read_frame(stream: &mut TcpStream) -> Result<Vec<u8>, DaemonError> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let n = stream.read(&mut buffer).await.map_err(io_err)?;
        if n == 0 {
            return Err(DaemonError::new("protocol", "unexpected end of IPC stream"));
        }
        if let Some(pos) = buffer[..n].iter().position(|&byte| byte == b'\n') {
            if data.len() + pos > MAX_FRAME {
                return Err(DaemonError::new("size", "IPC frame exceeds 16MiB"));
            }
            data.extend_from_slice(&buffer[..pos]);
            return Ok(data);
        }
        if data.len() + n > MAX_FRAME {
            return Err(DaemonError::new("size", "IPC frame exceeds 16MiB"));
        }
        data.extend_from_slice(&buffer[..n]);
    }
}

async fn write_frame<T: Serialize>(stream: &mut TcpStream, object: &T) -> Result<(), DaemonError> {
    let data = serde_json::to_vec(object).map_err(io_err)?;
    if data.len() > MAX_FRAME {
        return Err(DaemonError::new("size", "IPC reply exceeds 16MiB"));
    }
    stream.write_all(&data).await.map_err(io_err)?;
    stream.write_all(b"\n").await.map_err(io_err)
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
