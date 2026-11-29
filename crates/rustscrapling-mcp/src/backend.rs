//! MCP runtime using the integrated HTTP, extraction and CDP libraries.
//! Every unsupported upstream option is rejected instead of silently ignored.
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rmcp::model::{CallToolResult, ContentBlock};
use rustscrapling_browser::{
    detect_block, parse_additional_args, AdditionalArgs, AdditionalArgsError, BrowserAction,
    BrowserClient, BrowserOriginState, BrowserPage, ElementState, InitScript, LaunchOptions,
    LoadState, MouseButton, NetworkRecord, ObscuraOptions, PageSettings, PointerTarget,
    ProxyConfig,
};
use rustscrapling_extract::compat::{convert_content, ContentFormat};
use rustscrapling_fetch::{ladder_page_improves, ladder_page_reason, FallbackNote, FallbackReason};
use rustscrapling_http::{
    decode_body, CookieJar, HttpClient, HttpOptions, HttpRequest, HttpResponse,
};
use serde_json::{json, Map, Value};
use tokio::{sync::Mutex, time::sleep};
use uuid::Uuid;

use crate::browser_state;
use crate::session_manager::{AddOptions, SessionLifecycle, SessionManager};
use crate::validate::{self, ConfigModel};

#[derive(Debug)]
pub struct BackendError {
    pub kind: String,
    pub message: String,
    pub hint: String,
}
type Outcome = Result<CallToolResult, BackendError>;

impl BackendError {
    pub(crate) fn new(kind: &str, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
            hint: "Check tool arguments and available backends".into(),
        }
    }
}
impl From<rustscrapling_http::HttpError> for BackendError {
    fn from(error: rustscrapling_http::HttpError) -> Self {
        Self {
            kind: error.kind.as_str().into(),
            hint: error.hint().into(),
            message: error.message,
        }
    }
}
impl From<rustscrapling_browser::BrowserError> for BackendError {
    fn from(error: rustscrapling_browser::BrowserError) -> Self {
        let kind = match error {
            rustscrapling_browser::BrowserError::Timeout(_) => "timeout",
            rustscrapling_browser::BrowserError::InvalidArgument(_) => "invalid_arguments",
            rustscrapling_browser::BrowserError::Disconnected => "browser_disconnected",
            rustscrapling_browser::BrowserError::Io(_) => "browser_io",
            rustscrapling_browser::BrowserError::Protocol(_) => "browser_protocol",
            rustscrapling_browser::BrowserError::Blocked(_) => "blocked",
        };
        Self::new(kind, error.to_string())
    }
}

struct Session {
    created_at: String,
    settings: Value,
    engine: Engine,
}

const MAX_NETWORK_RECORDS: usize = 1000;
// Upstream keeps up to 1 MiB per body and 20 MiB in total (`_network.py`).
// The CDP capture layer in `rustscrapling-browser` truncates smaller bodies
// before they reach this history (see docs/DECISIONS.md D-022).
const MAX_NETWORK_BODY_BYTES: usize = 1024 * 1024;
const MAX_NETWORK_TOTAL_BODY_BYTES: usize = 20 * 1024 * 1024;
// MCP JSON numbers must round-trip safely through JavaScript-based clients.
const MAX_SAFE_NETWORK_ID: u64 = (1_u64 << 53) - 1;

struct NetworkEntry {
    id: u64,
    record: NetworkRecord,
}

struct NetworkHistory {
    entries: VecDeque<NetworkEntry>,
    next_id: u64,
    body_bytes: usize,
    dropped_count: u64,
}

impl Default for NetworkHistory {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            next_id: 1,
            body_bytes: 0,
            dropped_count: 0,
        }
    }
}

impl NetworkHistory {
    fn append(
        &mut self,
        records: impl IntoIterator<Item = NetworkRecord>,
    ) -> Result<(), BackendError> {
        for mut record in records {
            let id = self.next_id;
            if id > MAX_SAFE_NETWORK_ID {
                return Err(BackendError::new(
                    "network_id_exhausted",
                    "Network request IDs exhausted",
                ));
            }
            self.next_id += 1;
            // BrowserPage is the redaction boundary. Do not persist larger bodies
            // even if a future producer relaxes its own per-record limit.
            if record
                .body
                .as_ref()
                .is_some_and(|body| body.len() > MAX_NETWORK_BODY_BYTES)
            {
                record.body = None;
            }
            let bytes = record.body.as_ref().map_or(0, String::len);
            while self.entries.len() >= MAX_NETWORK_RECORDS
                || self.body_bytes.saturating_add(bytes) > MAX_NETWORK_TOTAL_BODY_BYTES
            {
                self.evict_oldest();
            }
            self.body_bytes += bytes;
            self.entries.push_back(NetworkEntry { id, record });
        }
        Ok(())
    }

    fn evict_oldest(&mut self) {
        if let Some(entry) = self.entries.pop_front() {
            self.body_bytes -= entry.record.body.as_ref().map_or(0, String::len);
            self.dropped_count += 1;
        }
    }

    fn get(&self, id: u64) -> Option<&NetworkRecord> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| &entry.record)
    }
}

/// Upstream `FetcherSession`: session-wide impersonation/proxy defaults and
/// a cookie jar shared by every request of the session.
struct HttpSession {
    jar: Arc<CookieJar>,
    impersonate: Value,
    proxy: Option<String>,
}

enum Engine {
    Http(HttpSession),
    Browser {
        client: Box<BrowserClient>,
        page: Box<BrowserPage>,
        last_url: Option<String>,
        network: NetworkHistory,
        /// The engine a page the primary cannot serve is retried on, when the
        /// caller pinned no engine. `None` once it has been used (or when the
        /// session was opened on a pinned engine), so the ladder switches once.
        fallback: Option<BrowserSource>,
        /// A switch recorded before the first fetch (the primary could not
        /// start), carried into the next fetch result.
        note: Option<FallbackNote>,
        /// Upstream `additional_args` given to `browser_open`. They are context
        /// options, so the engine the ladder switches to must apply them to its
        /// page as well (D-034). Deep in `settings` they cannot travel:
        /// `list_sessions` reports the scalar settings upstream reports.
        additional_args: Value,
        /// The validated proxy this session was opened with, if any. It is a
        /// launch option, so the fallback engine of the ladder needs it too;
        /// it is kept out of `settings` because a credential must never be
        /// reported back (`Debug` on `ProxyConfig` redacts it, D-035).
        proxy: Option<ProxyConfig>,
    },
}

/// One browser engine a tool may start.
#[derive(Clone, Debug, Eq, PartialEq)]
enum BrowserSource {
    /// An externally managed browser reached over a CDP websocket.
    Endpoint(String),
    /// `obscura serve`, launched and stopped by this process.
    Obscura(PathBuf),
    /// Chrome/Chromium with a private temporary profile.
    Chrome(PathBuf),
}

impl BrowserSource {
    /// The name this engine carries in a `fallback=…` note; the same words the
    /// CLI's `BrowserLadder` writes.
    fn label(&self) -> &'static str {
        match self {
            Self::Endpoint(_) => "cdp",
            Self::Obscura(_) => "obscura",
            Self::Chrome(_) => "chrome",
        }
    }
}

/// The engines a browser tool starts, in the order they are tried.
struct BrowserPlan {
    primary: BrowserSource,
    /// Tried once when the primary is refused, too thin, or cannot start.
    fallback: Option<BrowserSource>,
}

impl BrowserPlan {
    /// The engine name a note records; `none` when there is nothing to switch
    /// to (only used in messages).
    fn fallback_label(&self) -> &'static str {
        self.fallback.as_ref().map_or("none", BrowserSource::label)
    }
}

/// The engine order for one tool call: an explicit `cdp_url` or
/// `executable_path` is used alone, and the default (neither) is Obscura with
/// Chrome behind it. A visible window and a Chromium launch switch are Chrome
/// capabilities — Obscura has neither, and it only takes `obscura serve`
/// options — so `headless: false` and a Chromium-only switch start Chrome
/// directly.
fn resolve_browser_plan(
    pinned: Option<BrowserSource>,
    chrome_only: bool,
    obscura: Option<PathBuf>,
    chrome: Option<PathBuf>,
) -> Result<BrowserPlan, BackendError> {
    if let Some(primary) = pinned {
        return Ok(BrowserPlan {
            primary,
            fallback: None,
        });
    }
    match (if chrome_only { None } else { obscura }, chrome) {
        (Some(primary), Some(fallback)) => Ok(BrowserPlan {
            primary: BrowserSource::Obscura(primary),
            fallback: Some(BrowserSource::Chrome(fallback)),
        }),
        (Some(primary), None) => Ok(BrowserPlan {
            primary: BrowserSource::Obscura(primary),
            fallback: None,
        }),
        (None, Some(primary)) => Ok(BrowserPlan {
            primary: BrowserSource::Chrome(primary),
            fallback: None,
        }),
        (None, None) => Err(BackendError::new(
            "browser_unavailable",
            "Chrome executable not found; set SCRAPLING_EXECUTABLE_PATH",
        )),
    }
}

/// Destination policy for servers reachable by other machines (Plan 7.1):
/// with `block_private`, URLs whose host is or resolves to a loopback,
/// private, link-local, CGNAT or other internal address are refused unless
/// listed in `allowed_internal_hosts`; HTTP redirects are forced to "safe";
/// per-call `cdp_url` and `executable_path` are refused (the server-wide
/// browser is used); and caller-supplied proxies are refused, because a proxy
/// resolves the destination itself and the checked addresses would no longer
/// be the dialled ones (D-014, D-024). The default (stdio, CLI, loopback HTTP)
/// allows all.
#[derive(Clone, Debug, Default)]
pub struct NetworkPolicy {
    pub block_private: bool,
    pub allowed_internal_hosts: Vec<String>,
}

/// Server-side ceiling for one MCP HTTP call while the destination policy is
/// on (D-024). Without it `timeout: null` means 86,400 seconds per hop, and the
/// redirect walker can multiply that by the hop limit.
#[derive(Clone, Copy, Debug)]
pub struct CallLimits {
    /// Ceiling for one hop's `timeout`, `read_timeout` and `connect_timeout`.
    pub max_timeout: Duration,
    /// Ceiling for the whole call, including retries and redirect hops.
    pub max_duration: Duration,
}

impl Default for CallLimits {
    fn default() -> Self {
        Self {
            // Five minutes for one response is generous for a scraping request
            // and still bounded well below the 24-hour upstream `null`.
            max_timeout: Duration::from_secs(120),
            max_duration: Duration::from_secs(300),
        }
    }
}

/// The browser guard's classification rule (D-027): the HTTP layer's own
/// internal-address predicate, so a browser request and an HTTP request to the
/// same destination are judged the same way.
struct InternalAddressPolicy;

impl rustscrapling_browser::AddressPolicy for InternalAddressPolicy {
    fn is_internal(&self, address: std::net::IpAddr) -> bool {
        rustscrapling_http::is_internal_address(address)
    }
}

/// Upstream reads `session._is_alive` and starts with
/// `await session.__aenter__()`.
///
/// The MCP backend hands a session its engine when the tool opens it
/// (`browser_open` launches the browser, `open_request_session` builds the
/// client), and only then registers it, so a registered session is alive by
/// construction and there is nothing left for `start()` to launch.
impl SessionLifecycle for Arc<Mutex<Session>> {
    fn is_alive(&self) -> bool {
        true
    }

    fn start(&mut self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Default)]
pub struct RuntimeBackend {
    /// Upstream `SessionManager`: the process-wide session table.
    sessions: Mutex<SessionManager<Arc<Mutex<Session>>>>,
    policy: NetworkPolicy,
    /// Ceilings that apply only while `policy.block_private` is on (D-024).
    limits: CallLimits,
    /// Upstream `dns_over_https` for the browsers this server launches. The
    /// MCP wire catalog has no field for it (upstream's MCP server does not
    /// expose the option; only the CLI's `extract fetch` has it), so the
    /// process owner sets it once instead of every tool call carrying it.
    dns_over_https: bool,
    /// Upstream `init_script` for the browsers this server launches (D-035).
    /// Upstream's per-fetch parameter set has no such field (`StealthFetchParams`
    /// in `_browsers/_types.py`), so it is a launch setting of the server the
    /// CLI owns, exactly like `dns_over_https`.
    init_script: Option<InitScript>,
}
impl RuntimeBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Upstream `dns_over_https`, for every launch's DNS (D-034).
    pub fn with_dns_over_https(mut self, enabled: bool) -> Self {
        self.dns_over_https = enabled;
        self
    }

    /// Register `init_script` on every page of the sessions this server opens
    /// (D-035). It arrives already validated and read, so a bad path fails
    /// before a browser starts.
    pub fn with_init_script(mut self, script: Option<InitScript>) -> Self {
        self.init_script = script;
        self
    }

    pub fn with_policy(policy: NetworkPolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    /// Replace the server-side ceilings for exposed-mode calls. Tests shorten
    /// them; production uses [`CallLimits::default`].
    #[doc(hidden)]
    pub fn with_call_limits(mut self, limits: CallLimits) -> Self {
        self.limits = limits;
        self
    }

    fn blocked(message: impl Into<String>) -> BackendError {
        BackendError::new("blocked_by_policy", message.into())
    }

    /// Hand the destination policy to the HTTP client, which enforces it at
    /// connect time (D-014, D-023). Checking here as well keeps the error
    /// message and hint, but the authoritative check is the one that also pins
    /// the addresses, so DNS rebinding cannot separate them.
    fn guard_options(&self, options: &mut HttpOptions) {
        options.block_internal_destinations = self.policy.block_private;
        options.allowed_internal_hosts = self.policy.allowed_internal_hosts.clone();
    }

    /// Refuse internal destinations when the policy asks for it.
    async fn check_destination(&self, raw: &str) -> Result<(), BackendError> {
        if !self.policy.block_private {
            return Ok(());
        }
        let url = url::Url::parse(raw)
            .map_err(|_| BackendError::new("invalid_arguments", "Invalid URL"))?;
        // The HTTP client compares the allowlist through `normalize_host`, so
        // this pre-check uses the same normalization (brackets, trailing dot,
        // case) instead of its own rules (D-024).
        let host = rustscrapling_http::normalize_host(
            url.host_str()
                .ok_or_else(|| BackendError::new("invalid_arguments", "URL has no host"))?,
        );
        if self
            .policy
            .allowed_internal_hosts
            .iter()
            .any(|allowed| rustscrapling_http::normalize_host(allowed) == host)
        {
            return Ok(());
        }
        let port = url.port_or_known_default().unwrap_or(443);
        let addresses: Vec<std::net::IpAddr> = match host.parse::<std::net::IpAddr>() {
            Ok(address) => vec![address],
            Err(_) => tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| BackendError::new("dns", format!("Could not resolve {host}")))?
                .map(|socket| socket.ip())
                .collect(),
        };
        if addresses.is_empty()
            || addresses
                .iter()
                .any(|address| rustscrapling_http::is_internal_address(*address))
        {
            return Err(Self::blocked(format!(
                "{host} is a loopback/private/internal address; this MCP server only fetches public destinations (start it with --allow-internal-host {host} or --allow-private-network to permit it)"
            )));
        }
        Ok(())
    }

    fn check_browser_launch(&self, args: &Map<String, Value>) -> Result<(), BackendError> {
        if !self.policy.block_private {
            return Ok(());
        }
        for key in ["cdp_url", "executable_path"] {
            if args.get(key).is_some_and(|value| !value.is_null()) {
                return Err(Self::blocked(format!(
                    "'{key}' is disabled on network-exposed MCP servers; the server-wide browser is used"
                )));
            }
        }
        // Both the URL string and the Playwright-style dictionary form reach
        // the same launch option; refusing the argument covers both.
        if args.get("proxy").is_some_and(|value| !value.is_null()) {
            return Err(Self::proxy_blocked());
        }
        Ok(())
    }

    /// Why a caller-supplied proxy is refused on an exposed server (D-024).
    fn proxy_blocked() -> BackendError {
        Self::blocked(
            "proxies are disabled on network-exposed MCP servers: a caller-supplied proxy would resolve the destination itself, so the checked addresses would not be the ones dialled (start with --allow-private-network to permit proxies)",
        )
    }

    /// Refuse a caller-supplied proxy while the destination policy is on.
    ///
    /// Scheme `socks5` resolves locally and would keep the pin table, but
    /// `http`/`https`/`socks5h` resolve the destination at the proxy, so the
    /// policy cannot hold for either. The argument is not echoed in the
    /// refusal (D-024).
    fn check_proxy_allowed(&self, proxy: Option<&str>) -> Result<(), BackendError> {
        if !self.policy.block_private || proxy.is_none() {
            return Ok(());
        }
        Err(Self::proxy_blocked())
    }

    /// D-027: the browser's egress guard. Every request the launched browser
    /// makes — redirect hops, subresources, page `fetch()`/XHR, iframes,
    /// `location=` — goes through the guard's loopback proxy, which resolves
    /// each destination once, refuses internal answers and dials only the
    /// addresses it checked. The classification is the HTTP layer's own
    /// predicate, so the two paths cannot drift.
    fn browser_net_guard(&self) -> rustscrapling_browser::NetGuard {
        rustscrapling_browser::NetGuard::new(Arc::new(InternalAddressPolicy))
            .with_allowed_hosts(self.policy.allowed_internal_hosts.clone())
    }

    /// D-027: a destination the guard refused is a policy refusal. The message
    /// names hosts only (no paths, queries or credentials).
    fn guard_error(blocked: Vec<String>) -> Option<BackendError> {
        if blocked.is_empty() {
            return None;
        }
        let names = blocked.join(", ");
        Some(Self::blocked(format!(
            "the browser tried to reach a loopback/private/internal destination ({names}); this MCP server only fetches public destinations (start it with --allow-internal-host <host> or --allow-private-network to permit it)"
        )))
    }

    /// Drain the guard's refusals and turn them into a typed policy error.
    fn check_browser_guard(
        client: &rustscrapling_browser::BrowserClient,
    ) -> Result<(), BackendError> {
        match Self::guard_error(client.take_blocked_destinations()) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub async fn call(&self, name: &str, args: Map<String, Value>) -> Outcome {
        match name {
            "make_request" => self.http_request(&args, None).await,
            "open_request_session" => self.open_http(&args).await,
            "session_make_request" => {
                let session = self.session(required(&args, "session_id")?).await?;
                let guard = session.lock().await;
                match &guard.engine {
                    Engine::Http(http) => self.http_request(&args, Some(http)).await,
                    _ => Err(BackendError::new(
                        "session_type",
                        "Expected an HTTP session",
                    )),
                }
            }
            "browser_fetch_once" => self.browser_once(&args).await,
            "browser_open" => self.browser_open(&args).await,
            "browser_fetch" => self.browser_fetch(&args).await,
            "browser_extract" => self.browser_extract(&args).await,
            "browser_evaluate" => self.browser_evaluate(&args).await,
            "browser_actions" => self.browser_actions(&args).await,
            "browser_network_requests" => self.network_list(&args).await,
            "browser_network_request" => self.network_request(&args).await,
            "list_sessions" => self.list_sessions().await,
            "close_session" => self.close_session(&args).await,
            "browser_save_state" => self.browser_save_state(&args).await,
            "browser_load_state" => self.browser_load_state(&args).await,
            "browser_screenshot" => self.browser_screenshot(&args).await,
            _ => Err(BackendError::new(
                "unknown_tool",
                format!("Unknown tool '{name}'"),
            )),
        }
    }

    async fn session(&self, id: &str) -> Result<Arc<Mutex<Session>>, BackendError> {
        self.sessions.lock().await.get(id).cloned().map_err(|_| {
            // Upstream MCP `_get_session` wording; the registry's own
            // message lists the available IDs for `SessionManager` callers.
            BackendError::new(
                "session_not_found",
                format!("Session '{id}' not found. Use list_sessions to see active sessions."),
            )
        })
    }
    async fn add_session(
        &self,
        args: &Map<String, Value>,
        engine: Engine,
        settings: Value,
        ty: &str,
    ) -> Outcome {
        let id = session_id_from(args);
        let mut sessions = self.sessions.lock().await;
        // Upstream `SessionManager.add`: duplicate IDs are an error, and the
        // first registration becomes the default session.
        sessions
            .add(
                id.clone(),
                Arc::new(Mutex::new(Session {
                    created_at: rfc3339_micros_now(),
                    settings,
                    engine,
                })),
                AddOptions::new(),
            )
            .map_err(|_| duplicate_session(&id))?;
        Ok(structured(json!({"session_id":id,"session_type":ty})))
    }

    /// Upstream `StealthySession.start` / `AsyncStealthySession.start` refuse a
    /// second start of the same session *before* touching a browser
    /// (`RuntimeError("Session has been already started")`). The registry is
    /// this port's session table, so a `session_id` that is already registered
    /// is refused here, before any launch: a browser never starts only to be
    /// thrown away. `add_session` keeps the same check under the lock for the
    /// registration itself, so a concurrent race still reports a duplicate
    /// instead of replacing a session.
    async fn reject_registered_session_id(
        &self,
        args: &Map<String, Value>,
    ) -> Result<(), BackendError> {
        // A generated ID cannot collide with a registered one.
        if args
            .get("session_id")
            .and_then(Value::as_str)
            .is_none_or(|id| id.is_empty())
        {
            return Ok(());
        }
        let id = session_id_from(args);
        if self.sessions.lock().await.contains(&id) {
            return Err(duplicate_session(&id));
        }
        Ok(())
    }
    async fn list_sessions(&self) -> Outcome {
        let sessions = self.sessions.lock().await;
        let entries: Vec<(String, Arc<Mutex<Session>>)> = sessions
            .iter()
            .map(|(name, session)| (name.to_owned(), Arc::clone(session)))
            .collect();
        drop(sessions);
        let mut results = Vec::with_capacity(entries.len());
        for (id, entry) in entries {
            let s = entry.lock().await;
            results.push(json!({"session_id":id,"session_type":match s.engine {Engine::Http(_) => "static", _ => "stealthy"},
                "created_at":s.created_at,"is_alive":true,"settings":s.settings}));
        }
        // Upstream lists sessions in registration order and wraps the list as
        // `{"result": [...]}` (its declared outputSchema).
        Ok(structured(json!({ "result": results })))
    }
    async fn close_session(&self, args: &Map<String, Value>) -> Outcome {
        let id = required(args, "session_id")?;
        let mut sessions = self.sessions.lock().await;
        const BUSY: &str = "Session has active operations; retry after they finish";
        let busy = || BackendError::new("session_busy", BUSY);
        match sessions.get(id) {
            Ok(entry) if Arc::strong_count(entry) > 1 => return Err(busy()),
            Ok(_) => {}
            Err(_) => {
                return Err(BackendError::new(
                    "session_not_found",
                    format!("Session '{id}' not found. Use list_sessions to see active sessions."),
                ))
            }
        }
        let entry = sessions.pop(id).map_err(|_| busy())?;
        drop(sessions);
        let session = Arc::try_unwrap(entry).map_err(|_| busy())?.into_inner();
        if let Engine::Browser { client, page, .. } = session.engine {
            let closed = (*page).close().await;
            (*client).shutdown().await?;
            closed?;
        }
        Ok(structured(
            json!({"session_id":id,"message":format!("Session '{id}' closed successfully.")}),
        ))
    }

    /// Upstream `SessionManager.start()`: start every registration that is not
    /// `lazy` and not alive, once, and report what was started and deferred.
    ///
    /// The MCP tool set creates a session's engine in `browser_open` /
    /// `open_request_session`, before `add_session` registers it, so every
    /// registration already reports alive and `started` stays empty. The
    /// deferral upstream expresses with `lazy` lives in the spider-side
    /// `SessionSet`, which builds a session on `start` or on its first request.
    pub async fn start_sessions(&self) -> Outcome {
        let report = self
            .sessions
            .lock()
            .await
            .start()
            .map_err(|error| BackendError::new("session_start_failed", error.to_string()))?;
        Ok(structured(json!({
            "started": report.started,
            "deferred": report.deferred,
            "is_started": true,
        })))
    }

    /// Upstream `SessionManager.close()`: close every registered session and
    /// reset the registry (including its `started` flag).
    pub async fn close_all_sessions(&self) -> Outcome {
        let drained = self.sessions.lock().await.drain();
        let mut closed = Vec::with_capacity(drained.len());
        let mut failure = None;
        for (id, entry) in drained {
            let session = match Arc::try_unwrap(entry) {
                Ok(session) => session.into_inner(),
                Err(_) => {
                    // Keep closing the rest; report the first failure at the end.
                    failure.get_or_insert_with(|| {
                        BackendError::new(
                            "session_busy",
                            format!("Session '{id}' has active operations"),
                        )
                    });
                    continue;
                }
            };
            if let Engine::Browser { client, page, .. } = session.engine {
                let closed_page = (*page).close().await;
                let shutdown = (*client).shutdown().await;
                if let Err(error) = shutdown.and(closed_page) {
                    failure.get_or_insert_with(|| error.into());
                }
            }
            closed.push(id);
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(structured(json!({"closed":closed,"count":closed.len()}))),
        }
    }

    async fn open_http(&self, args: &Map<String, Value>) -> Outcome {
        let impersonate = args
            .get("impersonate")
            .cloned()
            .unwrap_or_else(|| json!("chrome"));
        let proxy = opt_str(args, "proxy")?.map(str::to_owned);
        // A session proxy is replayed for every later request, so it is
        // refused under the destination policy like a per-call one (D-024).
        self.check_proxy_allowed(proxy.as_deref())?;
        // Validate the configuration once, like upstream's session start.
        HttpClient::new(HttpOptions {
            impersonate: impersonate_profile(&impersonate)?,
            proxy: proxy.clone(),
            ..HttpOptions::default()
        })?;
        let settings = json!({"stealthy_headers": true, "impersonate": impersonate,
            "timeout": 30, "retries": 3, "retry_delay": 1, "follow_redirects": "safe",
            "max_redirects": 30, "verify": true, "http3": false});
        self.add_session(
            args,
            Engine::Http(HttpSession {
                jar: Arc::new(CookieJar::default()),
                impersonate,
                proxy,
            }),
            settings,
            "static",
        )
        .await
    }

    /// Upstream `make_request` / `session_make_request` (curl_cffi
    /// `FetcherSession` semantics): retries only after transport errors,
    /// for every method, with a fixed `retry_delay`; `follow_redirects`
    /// `"safe"` refuses redirects to internal addresses.
    async fn http_request(
        &self,
        args: &Map<String, Value>,
        session: Option<&HttpSession>,
    ) -> Outcome {
        self.check_destination(required(args, "url")?).await?;
        let url = url::Url::parse(required(args, "url")?)
            .map_err(|_| BackendError::new("invalid_arguments", "Invalid URL"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(BackendError::new(
                "invalid_arguments",
                "Only HTTP/HTTPS URLs are supported",
            ));
        }
        let normalized_auth = credentials(args, "auth")?;
        let normalized_proxy_auth = credentials(args, "proxy_auth")?;
        let mut url = url;
        if let Some(params) = args.get("params").filter(|v| !v.is_null()) {
            let map = params.as_object().ok_or_else(|| {
                BackendError::new("invalid_arguments", "params must be an object")
            })?;
            for (key, value) in map {
                match value {
                    Value::Null => {}
                    Value::Array(items) => {
                        for item in items {
                            let item = scalar(item).ok_or_else(|| {
                                BackendError::new(
                                    "invalid_arguments",
                                    "params values must be scalars or lists",
                                )
                            })?;
                            url.query_pairs_mut().append_pair(key, &item);
                        }
                    }
                    other => {
                        let item = scalar(other).ok_or_else(|| {
                            BackendError::new(
                                "invalid_arguments",
                                "params values must be scalars or lists",
                            )
                        })?;
                        url.query_pairs_mut().append_pair(key, &item);
                    }
                }
            }
        }
        let method = args.get("method").and_then(Value::as_str).unwrap_or("GET");
        let mut req = HttpRequest::new(method, url.to_string());
        if let Some(headers) = args.get("headers").filter(|v| !v.is_null()) {
            for (key, val) in headers.as_object().ok_or_else(|| {
                BackendError::new("invalid_arguments", "headers must be an object")
            })? {
                if let Some(v) = val.as_str() {
                    req = req.header(key, v);
                } else if !val.is_null() {
                    return Err(BackendError::new(
                        "invalid_arguments",
                        "header values must be strings or null",
                    ));
                }
            }
        }
        if let Some(cookies) = args.get("cookies").filter(|v| !v.is_null()) {
            let mut pairs = Vec::new();
            for (key, val) in cookies
                .as_object()
                .ok_or_else(|| BackendError::new("invalid_arguments", "cookies must be object"))?
            {
                let v = val.as_str().ok_or_else(|| {
                    BackendError::new("invalid_arguments", "cookies must be strings")
                })?;
                if key.chars().any(|ch| matches!(ch, ';' | '=' | '\r' | '\n'))
                    || v.chars().any(|ch| matches!(ch, ';' | '\r' | '\n'))
                {
                    return Err(BackendError::new(
                        "invalid_arguments",
                        "cookie contains control delimiter",
                    ));
                }
                pairs.push((key.clone(), format!("{key}={v}")));
            }
            // curl (upstream's curl_cffi) orders cookies by path length,
            // domain length, then name length (longest first), then creation
            // order; request cookies share path and domain.
            pairs.sort_by_key(|pair| std::cmp::Reverse(pair.0.len()));
            let mut pairs: Vec<String> = pairs.into_iter().map(|(_, pair)| pair).collect();
            if !pairs.is_empty() {
                let existing = req
                    .headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
                    .map(|(name, value)| (name.clone(), value.clone()));
                if let Some((name, value)) = existing {
                    req.headers.remove(&name);
                    pairs.insert(0, value);
                }
                req = req.header("Cookie", pairs.join("; "));
            }
        }
        if let Some((user, password)) = &normalized_auth {
            req = req.header(
                "Authorization",
                format!("Basic {}", base64(format!("{user}:{password}").as_bytes())),
            );
        }
        let has_header = |req: &HttpRequest, name: &str| {
            req.headers.keys().any(|key| key.eq_ignore_ascii_case(name))
        };
        if method != "GET" {
            if let Some(json_body) = args.get("json").filter(|v| !v.is_null()) {
                if !has_header(&req, "content-type") {
                    req = req.header("Content-Type", "application/json");
                }
                req = req.body(json_body.to_string().into_bytes());
            } else if let Some(data) = args.get("data").filter(|v| !v.is_null()) {
                if let Some(s) = data.as_str() {
                    // curl_cffi labels raw string bodies as octet-stream.
                    if !has_header(&req, "content-type") {
                        req = req.header("Content-Type", "application/octet-stream");
                    }
                    req = req.body(s.as_bytes().to_vec());
                } else if let Some(obj) = data.as_object() {
                    let mut form = url::form_urlencoded::Serializer::new(String::new());
                    for (k, v) in obj {
                        form.append_pair(
                            k,
                            v.as_str().ok_or_else(|| {
                                BackendError::new(
                                    "invalid_arguments",
                                    "data values must be strings",
                                )
                            })?,
                        );
                    }
                    if !has_header(&req, "content-type") {
                        req = req.header("Content-Type", "application/x-www-form-urlencoded");
                    }
                    req = req.body(form.finish().into_bytes());
                }
            }
        }
        // Upstream stealthy_headers: a Google referer unless one was given.
        let stealthy = args
            .get("stealthy_headers")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if stealthy && !has_header(&req, "referer") {
            req = req.header("Referer", "https://www.google.com/");
        }
        let impersonate = match session {
            Some(session) => session.impersonate.clone(),
            None => args
                .get("impersonate")
                .cloned()
                .unwrap_or_else(|| json!("chrome")),
        };
        let mut proxy = match session {
            Some(session) => session.proxy.clone(),
            None => opt_str(args, "proxy")?.map(str::to_owned),
        };
        if let (Some(raw), Some((user, password))) = (&proxy, &normalized_proxy_auth) {
            let mut parsed = url::Url::parse(raw)
                .map_err(|_| BackendError::new("invalid_arguments", "Invalid proxy URL"))?;
            let _ = parsed.set_username(user);
            let _ = parsed.set_password(Some(password));
            proxy = Some(parsed.to_string());
        }
        let timeout = match args.get("timeout") {
            None => 30.0,
            Some(Value::Null) => 86_400.0,
            Some(value) => value
                .as_f64()
                .filter(|t| t.is_finite() && *t > 0.0)
                .ok_or_else(|| {
                    BackendError::new(
                        "invalid_arguments",
                        "timeout must be a positive number of seconds",
                    )
                })?,
        };
        let timeout = self.hop_timeout(timeout);
        // Proxies may come from the session or from this call; both reach the
        // HTTP client through the same option (D-024).
        self.check_proxy_allowed(proxy.as_deref())?;
        let (follow, safe) = match args.get("follow_redirects").unwrap_or(&json!("safe")) {
            // Exposed servers always validate redirect targets.
            Value::Bool(follow) => (*follow, self.policy.block_private),
            Value::String(mode) if mode == "safe" => (true, true),
            _ => {
                return Err(BackendError::new(
                    "invalid_arguments",
                    "follow_redirects must be true, false or \"safe\"",
                ))
            }
        };
        let max_redirects = match args
            .get("max_redirects")
            .and_then(Value::as_i64)
            .unwrap_or(30)
        {
            -1 => None,
            n if n >= 0 => Some(n as usize),
            _ => {
                return Err(BackendError::new(
                    "invalid_arguments",
                    "max_redirects must be -1 or nonnegative",
                ))
            }
        };
        // `retries` counts attempts including the first; None/<1 sends once.
        let attempts = args.get("retries").and_then(Value::as_i64).map_or(
            if args.get("retries") == Some(&Value::Null) {
                1
            } else {
                3
            },
            |n| n.max(1),
        );
        let retry_delay = match args.get("retry_delay") {
            None => 1.0,
            Some(Value::Null) => 0.0,
            Some(value) => value.as_f64().filter(|d| *d >= 0.0).ok_or_else(|| {
                BackendError::new("invalid_arguments", "retry_delay must be nonnegative")
            })?,
        };
        let mut options = HttpOptions {
            impersonate: impersonate_profile(&impersonate)?,
            stealthy_headers: stealthy,
            proxy,
            retries: (attempts - 1).clamp(0, 10) as u32,
            retry_delay: Some(Duration::from_secs_f64(retry_delay)),
            retry_on_status: false,
            retry_non_idempotent: true,
            timeout: Duration::from_secs_f64(timeout),
            read_timeout: Duration::from_secs_f64(timeout),
            connect_timeout: Duration::from_secs_f64(timeout.min(30.0)),
            follow_redirects: follow,
            safe_redirects: safe,
            max_redirects,
            verify_tls: args.get("verify").and_then(Value::as_bool).unwrap_or(true),
            protocol: if args.get("http3").and_then(Value::as_bool).unwrap_or(false) {
                rustscrapling_http::Protocol::Http3Only
            } else {
                rustscrapling_http::Protocol::Auto
            },
            cookie_jar: session.map(|session| Arc::clone(&session.jar)),
            ..HttpOptions::default()
        };
        self.guard_options(&mut options);
        let client = HttpClient::new(options)?;
        let response = if self.policy.block_private {
            // One call can walk many redirect hops and retry each one; bound
            // the whole call, not just a single hop (D-024).
            let budget = self.limits.max_duration;
            match tokio::time::timeout(budget, client.request(req)).await {
                Ok(result) => result?,
                Err(_) => {
                    return Err(BackendError::new(
                        "timeout",
                        format!("request exceeded the server-side limit of {budget:?}"),
                    ))
                }
            }
        } else {
            client.request(req).await?
        };
        render_http(response, args)
    }

    /// Ceiling for one hop's timeout while the destination policy is on. The
    /// upstream `timeout: null` (86,400 s) and any larger value are clamped
    /// (D-024).
    fn hop_timeout(&self, requested: f64) -> f64 {
        if self.policy.block_private {
            requested.min(self.limits.max_timeout.as_secs_f64())
        } else {
            requested
        }
    }

    /// Which engines this call may use, in order. Refuses `additional_args`
    /// this port cannot apply, before anything starts.
    fn browser_plan(&self, args: &Map<String, Value>) -> Result<BrowserPlan, BackendError> {
        // Parse now, so a refused option names itself before a browser is
        // launched; `open_configured_page` parses it again to apply it.
        additional_args(args)?;
        // Upstream `PlaywrightConfig.__post_init__` validates the proxy before
        // anything starts.
        let proxy = browser_proxy(args)?;
        let pinned = if let Some(cdp) = opt_str(args, "cdp_url")? {
            if proxy.is_some() {
                return Err(BackendError::new(
                    "unsupported_option",
                    "'proxy' cannot be applied to a browser reached over 'cdp_url': an attached browser keeps the egress it was started with",
                ));
            }
            Some(BrowserSource::Endpoint(cdp.to_owned()))
        } else {
            opt_str(args, "executable_path")?.map(|path| BrowserSource::Chrome(PathBuf::from(path)))
        };
        // Proxy credentials are answered over the CDP `Fetch` domain, which
        // only Chrome in this port implements (D-035); Obscura is skipped
        // rather than started and refused, like `dns_over_https` (D-034).
        let credentials = proxy.as_ref().is_some_and(ProxyConfig::has_credentials);
        resolve_browser_plan(
            pinned,
            credentials || !opt_bool(args, "headless", true)? || self.dns_over_https,
            obscura_executable(),
            default_chrome(),
        )
    }

    /// Start (or attach to) one engine of the plan.
    async fn launch_browser(
        &self,
        args: &Map<String, Value>,
        source: &BrowserSource,
        proxy: Option<&ProxyConfig>,
    ) -> Result<BrowserClient, BackendError> {
        match source {
            BrowserSource::Endpoint(cdp) => {
                // An attached browser gets its egress from whoever launched it,
                // so the destination policy cannot be applied to it (D-027);
                // exposed servers refuse `cdp_url` before reaching this point.
                if self.policy.block_private {
                    return Err(Self::blocked(
                        "'cdp_url' cannot be guarded by the destination policy: attach the browser with the server-wide launch instead",
                    ));
                }
                // Upstream: launch settings do not apply to an existing browser.
                // `init_script` is the exception: upstream registers it on the
                // context it creates, not on the browser it attaches to.
                Ok(BrowserClient::connect(cdp)
                    .await?
                    .with_init_script(self.init_script.clone()))
            }
            BrowserSource::Chrome(path) => self.launch_chrome(args, path, proxy).await,
            BrowserSource::Obscura(path) => self.launch_obscura(args, path, proxy).await,
        }
    }

    async fn launch_chrome(
        &self,
        args: &Map<String, Value>,
        path: &Path,
        proxy: Option<&ProxyConfig>,
    ) -> Result<BrowserClient, BackendError> {
        let mut launch = LaunchOptions::new(path.to_path_buf());
        launch.headless = opt_bool(args, "headless", true)?;
        if self.policy.block_private {
            launch.net_guard = Some(self.browser_net_guard());
        }
        apply_proxy(&mut launch, proxy);
        launch
            .extra_args
            .extend(rustscrapling_browser::upstream_launch_args(launch.headless));
        launch.init_script = self.init_script.clone();
        if self.dns_over_https {
            // Upstream appends this to the launch flags only when it launches
            // the browser; an attached browser keeps its own egress (D-034).
            launch
                .extra_args
                .push(rustscrapling_browser::DNS_OVER_HTTPS_FLAG.to_owned());
        }
        if opt_bool(args, "block_webrtc", false)? {
            launch.extra_args.extend([
                "--webrtc-ip-handling-policy=disable_non_proxied_udp".to_owned(),
                "--force-webrtc-ip-handling-policy".to_owned(),
            ]);
        }
        if !opt_bool(args, "allow_webgl", true)? {
            launch.extra_args.extend([
                "--disable-webgl".to_owned(),
                "--disable-webgl-image-chromium".to_owned(),
                "--disable-webgl2".to_owned(),
            ]);
        }
        if opt_bool(args, "hide_canvas", false)? {
            launch
                .extra_args
                .push("--fingerprinting-canvas-image-data-noise".to_owned());
        }
        Ok(BrowserClient::launch(launch).await?)
    }

    /// The default primary engine. Options that exist only as Chrome launch
    /// flags cannot be honoured by Obscura, so they are refused rather than
    /// silently dropped (`block_webrtc`, `allow_webgl`, `hide_canvas`,
    /// `real_chrome` and the server-wide `dns_over_https`).
    async fn launch_obscura(
        &self,
        args: &Map<String, Value>,
        path: &Path,
        proxy: Option<&ProxyConfig>,
    ) -> Result<BrowserClient, BackendError> {
        let mut chrome_only: Vec<&str> = Vec::new();
        for key in ["block_webrtc", "allow_webgl", "hide_canvas", "real_chrome"] {
            if args.get(key).is_some_and(|value| !value.is_null()) {
                chrome_only.push(key);
            }
        }
        if self.dns_over_https {
            chrome_only.push("--dns-over-https");
        }
        if let Some(key) = chrome_only.first() {
            return Err(BackendError::new(
                "unsupported_option",
                format!(
                    "'{key}' is a Chrome launch option; pass executable_path to use Chrome, or omit it for the default Obscura engine"
                ),
            ));
        }
        if proxy.is_some_and(ProxyConfig::has_credentials) {
            // Obscura v0.2.7 has no `Fetch.authRequired`, so the credential
            // could only be dropped: name the engine instead.
            return Err(BackendError::new(
                "unsupported_option",
                "'proxy' with a username/password needs Chrome (pass 'executable_path'): the Obscura build has no CDP proxy-auth hook",
            ));
        }
        let mut launch = ObscuraOptions::new(path.to_path_buf());
        if let Some(proxy) = proxy {
            launch.proxy = Some(proxy.server().to_owned());
        }
        if self.policy.block_private {
            launch.net_guard = Some(self.browser_net_guard());
        }
        launch.init_script = self.init_script.clone();
        Ok(BrowserClient::launch_obscura(launch).await?)
    }

    /// Session-level page settings shared by `browser_open` and
    /// `browser_fetch_once` (upstream `StealthySession` options).
    async fn open_configured_page(
        client: &BrowserClient,
        args: &Map<String, Value>,
    ) -> Result<BrowserPage, BackendError> {
        let page = client.open_page(true).await?;
        let cookies = match args.get("cookies").filter(|value| !value.is_null()) {
            None => Vec::new(),
            Some(Value::Array(cookies)) => cookies.clone(),
            Some(_) => {
                return Err(BackendError::new(
                    "invalid_arguments",
                    "cookies must be a list of cookie objects",
                ))
            }
        };
        let settings = PageSettings {
            locale: opt_str(args, "locale")?.map(str::to_owned),
            timezone_id: opt_str(args, "timezone_id")?.map(str::to_owned),
            user_agent: opt_str(args, "useragent")?.map(str::to_owned),
            // The headless UA fix applies only to browsers launched here;
            // an external CDP browser keeps its own identity.
            headless: opt_bool(args, "headless", true)? && opt_str(args, "cdp_url")?.is_none(),
            cookies,
            viewport: opt_str(args, "cdp_url")?.is_none().then_some((1920, 1080)),
        };
        if let Err(error) = page.apply_settings(&settings).await {
            let _ = page.close().await;
            return Err(error.into());
        }
        // Upstream applies `additional_args` after its own context options
        // (`_base.py`: `self._context_options.update(config.additional_args)`),
        // so a caller's option wins over the session setting it repeats.
        let overrides = additional_args(args)?;
        if let Err(error) = page.apply_additional_args(&overrides).await {
            let _ = page.close().await;
            return Err(error.into());
        }
        Ok(page)
    }

    async fn browser_open(&self, args: &Map<String, Value>) -> Outcome {
        // Upstream `AsyncStealthySession.__init__` validates the options and
        // `start()` refuses an already-started session; both happen before a
        // browser is touched.
        validate::validate(args, ConfigModel::Stealth)?;
        self.reject_registered_session_id(args).await?;
        self.check_browser_launch(args)?;
        let plan = self.browser_plan(args)?;
        // A primary that cannot start is recorded, not fatal: the fallback
        // engine answers instead and the note travels with the next fetch.
        let mut note = None;
        let mut fallback = plan.fallback.clone();
        // Parsed once: the ladder's second engine needs the same proxy, and a
        // credential must not be re-read from the caller's JSON.
        let proxy = browser_proxy(args)?;
        let client = match self
            .launch_browser(args, &plan.primary, proxy.as_ref())
            .await
        {
            Ok(client) => client,
            Err(primary_error) => match plan.fallback.as_ref() {
                Some(secondary) => match self.launch_browser(args, secondary, proxy.as_ref()).await
                {
                    Ok(client) => {
                        note = Some(FallbackNote {
                            browser: secondary.label().to_owned(),
                            reason: FallbackReason::Unavailable,
                            primary_status: None,
                        });
                        // The session already runs on the fallback, so there is
                        // nothing left to switch to.
                        fallback = None;
                        client
                    }
                    Err(error) => return Err(both_launch_errors(primary_error, error, &plan)),
                },
                None => return Err(primary_error),
            },
        };
        let page = match Self::open_configured_page(&client, args).await {
            Ok(page) => page,
            Err(error) => {
                let _ = client.shutdown().await;
                return Err(error);
            }
        };
        let settings = browser_session_settings(args)?;
        self.add_session(
            args,
            Engine::Browser {
                client: Box::new(client),
                page: Box::new(page),
                last_url: None,
                network: NetworkHistory::default(),
                fallback,
                note,
                additional_args: args.get("additional_args").cloned().unwrap_or(Value::Null),
                proxy,
            },
            settings,
            "stealthy",
        )
        .await
    }
    async fn browser_once(&self, args: &Map<String, Value>) -> Outcome {
        browser_options(args, true)?;
        self.check_browser_launch(args)?;
        self.check_destination(required(args, "url")?).await?;
        let plan = self.browser_plan(args)?;
        let (capture, note) = self.capture_with_ladder(args, &plan).await?;
        render_browser_with_note(
            &capture.body,
            &capture.final_url,
            capture.status,
            args,
            note.as_ref(),
        )
    }
    async fn browser_fetch(&self, args: &Map<String, Value>) -> Outcome {
        browser_options(args, false)?;
        self.check_destination(required(args, "url")?).await?;
        let session = self.session(required(args, "session_id")?).await?;
        let mut session = session.lock().await;
        if !matches!(&session.engine, Engine::Browser { .. }) {
            return Err(BackendError::new(
                "session_type",
                "Expected a browser session",
            ));
        }
        let (fetched, pending) = {
            let Engine::Browser {
                client, page, note, ..
            } = &mut session.engine
            else {
                unreachable!("the engine was checked above")
            };
            // Drop refusals recorded by an earlier call before this navigation.
            client.take_blocked_destinations();
            let fetched = fetch_on_page(page, args).await;
            // D-027: report a refused destination as a policy error, not as a
            // browser error or an empty page.
            Self::check_browser_guard(client)?;
            (fetched?, note.take())
        };
        // The ladder: with no pinned engine, a refused or thin page is retried
        // once on the fallback, and the session continues on that engine.
        let (fetched, switched) = self.escalate_session(&mut session, args, fetched).await?;
        let note = switched.or(pending);
        let (body, final_url, status, captured) = (
            fetched.body,
            fetched.final_url,
            fetched.status,
            fetched.network,
        );
        {
            let Engine::Browser {
                last_url, network, ..
            } = &mut session.engine
            else {
                unreachable!("the engine was checked above")
            };
            *last_url = Some(final_url.clone());
            network.append(captured)?;
        }
        // A challenge page is never a success, whether the primary or the
        // fallback produced it (the ladder only adopts a cleared page).
        check_challenge(&body, status)?;
        if opt_str(args, "extraction_type")? == Some("snapshot") {
            let Engine::Browser { page, .. } = &session.engine else {
                unreachable!("the engine was checked above")
            };
            let snapshot = page
                .aria_snapshot(
                    opt_str(args, "css_selector")?,
                    None,
                    true,
                    DEFAULT_PAGE_TIMEOUT_MS,
                )
                .await?;
            let mut result =
                json!({"status":status.unwrap_or(0),"url":final_url,"content":[snapshot]});
            record_note(&mut result, note.as_ref());
            return Ok(structured(result));
        }
        render_browser_with_note(&body, &final_url, status, args, note.as_ref())
    }
    /// Fetch the call's URL on one engine: launch it, open a configured page,
    /// navigate, and close both. No rendering, so a caller can compare engines.
    async fn capture_once(
        &self,
        args: &Map<String, Value>,
        source: &BrowserSource,
    ) -> Result<Capture, CaptureFailure> {
        // A proxy the caller asked for and upstream would refuse is their
        // request, not a page defect: another engine must not accept it.
        let proxy = browser_proxy(args)
            .map_err(|error| CaptureFailure::new(error, FallbackReason::Error, false))?;
        let client = self
            .launch_browser(args, source, proxy.as_ref())
            .await
            .map_err(|error| CaptureFailure::new(error, FallbackReason::Unavailable, true))?;
        let page = match Self::open_configured_page(&client, args).await {
            Ok(page) => page,
            Err(error) => {
                // A refused session setting is the caller's request, not a
                // page defect: another engine must not silently accept it.
                let _ = client.shutdown().await;
                return Err(CaptureFailure::new(error, FallbackReason::Error, false));
            }
        };
        let fetched = fetch_on_page(&page, args).await;
        let _ = page.close().await;
        // D-027: a destination the guard refused is a policy refusal, so the
        // ladder must not repeat it on another engine.
        if let Err(error) = Self::check_browser_guard(&client) {
            let _ = client.shutdown().await;
            return Err(CaptureFailure::new(error, FallbackReason::Blocked, false));
        }
        if let Err(error) = client.shutdown().await {
            return Err(CaptureFailure::new(
                error.into(),
                FallbackReason::Error,
                false,
            ));
        }
        let fetched = fetched.map_err(CaptureFailure::from_backend)?;
        if let Err(error) = check_challenge(&fetched.body, fetched.status) {
            return Err(CaptureFailure::new(error, FallbackReason::Blocked, true));
        }
        Ok(Capture {
            status: fetched.status,
            final_url: fetched.final_url,
            body: fetched.body,
        })
    }

    /// Capture the URL on the plan's primary, switching to the fallback once
    /// when the ladder's policy says the primary could not serve the page.
    async fn capture_with_ladder(
        &self,
        args: &Map<String, Value>,
        plan: &BrowserPlan,
    ) -> Result<(Capture, Option<FallbackNote>), BackendError> {
        let primary = self.capture_once(args, &plan.primary).await;
        let Some(secondary) = plan.fallback.as_ref() else {
            return primary
                .map(|capture| (capture, None))
                .map_err(|failure| failure.error);
        };
        match primary {
            Ok(capture) => {
                let Some(reason) =
                    ladder_page_reason(capture.status.unwrap_or(0), capture.body.as_bytes())
                else {
                    return Ok((capture, None));
                };
                match self.capture_once(args, secondary).await {
                    Ok(page) => {
                        let improved = ladder_page_improves(
                            (page.status.unwrap_or(0), page.body.as_bytes()),
                            (capture.status.unwrap_or(0), capture.body.as_bytes()),
                        );
                        if !improved {
                            return Ok((capture, None));
                        }
                        let note = FallbackNote {
                            browser: secondary.label().to_owned(),
                            reason,
                            primary_status: capture.status,
                        };
                        Ok((page, Some(note)))
                    }
                    // The fallback failed: the primary's answer is still better
                    // than an error, and it keeps its own status for callers.
                    Err(_) => Ok((capture, None)),
                }
            }
            Err(failure) if failure.escalate => match self.capture_once(args, secondary).await {
                Ok(page) => {
                    let note = FallbackNote {
                        browser: secondary.label().to_owned(),
                        reason: failure.reason,
                        primary_status: None,
                    };
                    Ok((page, Some(note)))
                }
                // Neither engine produced a page: name both failures.
                Err(other) => Err(both_capture_errors(failure, other.error, plan)),
            },
            Err(failure) => Err(failure.error),
        }
    }

    /// Retry a session's fetch on the fallback engine when the primary could
    /// not serve the page, and keep the session on it once it is better.
    async fn escalate_session(
        &self,
        session: &mut Session,
        args: &Map<String, Value>,
        primary: Fetched,
    ) -> Result<(Fetched, Option<FallbackNote>), BackendError> {
        let (secondary, settings, additional_args, proxy) = {
            let Engine::Browser {
                fallback,
                additional_args,
                proxy,
                ..
            } = &session.engine
            else {
                return Ok((primary, None));
            };
            let Some(secondary) = fallback.clone() else {
                return Ok((primary, None));
            };
            (
                secondary,
                session.settings.clone(),
                additional_args.clone(),
                proxy.clone(),
            )
        };
        let Some(reason) = ladder_page_reason(primary.status.unwrap_or(0), primary.body.as_bytes())
            .or_else(|| challenge_reason(&primary))
        else {
            return Ok((primary, None));
        };
        // The session's open-time settings, so the fallback page keeps the
        // locale, timezone and user agent the caller asked for (and its
        // `additional_args`, which upstream keeps as context options).
        let mut launch_args = session_launch_args(&settings);
        if !additional_args.is_null() {
            launch_args.insert("additional_args".to_owned(), additional_args);
        }
        let client = match self
            .launch_browser(&launch_args, &secondary, proxy.as_ref())
            .await
        {
            Ok(client) => client,
            Err(_) => return Ok((primary, None)),
        };
        let page = match Self::open_configured_page(&client, &launch_args).await {
            Ok(page) => page,
            Err(_) => {
                let _ = client.shutdown().await;
                return Ok((primary, None));
            }
        };
        let captured = fetch_on_page(&page, args).await;
        if let Err(error) = Self::check_browser_guard(&client) {
            let _ = page.close().await;
            let _ = client.shutdown().await;
            return Err(error);
        }
        let captured = match captured {
            Ok(captured) => captured,
            Err(_) => {
                let _ = page.close().await;
                let _ = client.shutdown().await;
                return Ok((primary, None));
            }
        };
        let improved = challenge_reason(&captured).is_none()
            && ladder_page_improves(
                (captured.status.unwrap_or(0), captured.body.as_bytes()),
                (primary.status.unwrap_or(0), primary.body.as_bytes()),
            );
        if !improved {
            let _ = page.close().await;
            let _ = client.shutdown().await;
            return Ok((primary, None));
        }
        let note = FallbackNote {
            browser: secondary.label().to_owned(),
            reason,
            primary_status: primary.status,
        };
        // The session continues on the fallback engine; the ladder switches
        // once, so a second refusal is reported instead of switched again.
        let Engine::Browser {
            client: slot_client,
            page: slot_page,
            last_url,
            fallback,
            ..
        } = &mut session.engine
        else {
            unreachable!("the caller checked the engine type")
        };
        let old_client = std::mem::replace(slot_client, Box::new(client));
        let old_page = std::mem::replace(slot_page, Box::new(page));
        *last_url = Some(captured.final_url.clone());
        *fallback = None;
        let _ = (*old_page).close().await;
        let _ = (*old_client).shutdown().await;
        Ok((captured, Some(note)))
    }

    async fn browser_extract(&self, args: &Map<String, Value>) -> Outcome {
        let format = opt_str(args, "extraction_type")?.unwrap_or("snapshot");
        let target = opt_str(args, "target")?;
        let pattern = match opt_str(args, "search")? {
            None => None,
            Some(_) if format != "snapshot" => {
                return Err(BackendError::new(
                    "invalid_arguments",
                    "search requires snapshot output.",
                ))
            }
            Some(search) => Some(regex::Regex::new(search).map_err(|error| {
                BackendError::new(
                    "invalid_arguments",
                    format!("Invalid search regex: {error}"),
                )
            })?),
        };
        let depth = match args.get("depth").filter(|value| !value.is_null()) {
            None => None,
            Some(value) => Some(value.as_i64().ok_or_else(|| {
                BackendError::new("invalid_arguments", "'depth' must be an integer")
            })?),
        };
        let boxes = opt_bool(args, "boxes", true)?;
        let s = self.session(required(args, "session_id")?).await?;
        let s = s.lock().await;
        let Engine::Browser { page, last_url, .. } = &s.engine else {
            return Err(BackendError::new(
                "session_type",
                "Expected browser session",
            ));
        };
        if last_url.is_none() {
            return Err(BackendError::new("no_page", "Call browser_fetch first"));
        }
        if format == "snapshot" {
            let snapshot = page
                .aria_snapshot(target, depth, boxes, DEFAULT_PAGE_TIMEOUT_MS)
                .await?;
            return Ok(text(match pattern {
                Some(pattern) => search_snapshot(&snapshot, &pattern),
                None => snapshot,
            }));
        }
        let html = match target {
            Some(target) => {
                page.element_outer_html(target, DEFAULT_PAGE_TIMEOUT_MS)
                    .await?
            }
            None => page.source().await?,
        };
        let url = page
            .current_url()
            .await
            .unwrap_or_else(|_| last_url.clone().unwrap_or_default());
        let _ = url;
        let chunks = render_chunks(
            &html,
            format,
            None,
            opt_bool(args, "main_content_only", true)?,
        )?;
        Ok(text(chunks.concat()))
    }
    async fn browser_evaluate(&self, args: &Map<String, Value>) -> Outcome {
        let expression = required(args, "expression")?;
        let arg = args.get("arg").filter(|value| !value.is_null());
        let isolated = opt_bool(args, "isolated_context", true)?;
        let s = self.session(required(args, "session_id")?).await?;
        let s = s.lock().await;
        let Engine::Browser {
            client,
            page,
            last_url,
            ..
        } = &s.engine
        else {
            return Err(BackendError::new(
                "session_type",
                "Expected browser session",
            ));
        };
        if last_url.is_none() {
            return Err(BackendError::new("no_page", "Call browser_fetch first"));
        }
        client.take_blocked_destinations();
        let value = page.evaluate_expression(expression, arg, isolated).await?;
        // D-027: `fetch()`/`location=` from page script cannot reach an
        // internal destination either.
        Self::check_browser_guard(client)?;
        // Upstream: json.dumps(..., ensure_ascii=False, separators=(",", ":")).
        Ok(text(value.to_string()))
    }
    async fn browser_actions(&self, args: &Map<String, Value>) -> Outcome {
        let raw = args
            .get("actions")
            .and_then(Value::as_array)
            .ok_or_else(|| BackendError::new("invalid_arguments", "actions must be an array"))?;
        if raw.is_empty() {
            return Err(BackendError::new(
                "invalid_arguments",
                "actions must contain at least one action",
            ));
        }
        if raw.len() > 1000 {
            return Err(BackendError::new(
                "invalid_arguments",
                "browser_actions supports at most 1000 sequential actions",
            ));
        }
        // Upstream validates every action target before reserving the page.
        let actions = raw
            .iter()
            .enumerate()
            .map(|(offset, action)| parse_action(offset + 1, action))
            .collect::<Result<Vec<_>, _>>()?;
        let slowly = opt_bool(args, "slowly", false)?;
        let session = self.session(required(args, "session_id")?).await?;
        let s = session.lock().await;
        let Engine::Browser {
            client,
            page,
            last_url,
            ..
        } = &s.engine
        else {
            return Err(BackendError::new(
                "session_type",
                "Expected browser session",
            ));
        };
        if last_url.is_none() {
            return Err(BackendError::new("no_page", "Call browser_fetch first"));
        }
        client.take_blocked_destinations();
        page.run_actions(&actions, slowly).await.map_err(|error| {
            BackendError::new(
                if error.timed_out {
                    "timeout"
                } else {
                    "action_failed"
                },
                error.to_string(),
            )
        })?;
        // D-027: a click or key press can navigate or start a script that
        // reaches an internal destination; the guard reports it.
        Self::check_browser_guard(client)?;
        Ok(text("Actions completed.".into()))
    }
    async fn browser_save_state(&self, args: &Map<String, Value>) -> Outcome {
        let path = state_file_path(required(args, "path")?)?;
        let session = self.session(required(args, "session_id")?).await?;
        let session = session.lock().await;
        let Engine::Browser { client, page, .. } = &session.engine else {
            return Err(BackendError::new(
                "session_type",
                "Expected browser session",
            ));
        };
        let (state, local_storage_via) = match client.save_state_for_page(page).await {
            Ok(state) => (state, "cdp"),
            Err(error) if browser_state::storage_domain_unavailable(&error) => {
                // Obscura v0.2.7 has no `DOMStorage` domain and returns no
                // storage key for the main frame. Save cookies and the active
                // origin's localStorage through `Runtime.evaluate` instead;
                // the file keeps Playwright's shape either way.
                let mut state = client.save_cookies().await?;
                if let Some((origin, items)) = browser_state::read_local_storage(page).await? {
                    state.origins.push(BrowserOriginState {
                        origin,
                        local_storage: items,
                        indexed_db: Vec::new(),
                    });
                }
                (state, "runtime_evaluate")
            }
            Err(error) => return Err(error.into()),
        };
        rustscrapling_browser::write_state_file(&path, &state)
            .await
            .map_err(BackendError::from)?;
        let indexed_db_databases: usize = state
            .origins
            .iter()
            .map(|origin| origin.indexed_db.len())
            .sum();
        Ok(structured(json!({
            "saved": true,
            "path": required(args, "path")?,
            "contents": "playwright_storage_state",
            "origins": state.origins.len(),
            "indexed_db_databases": indexed_db_databases,
            "local_storage_via": local_storage_via,
            "note": "Playwright storage_state shape (cookies and per-origin localStorage/IndexedDB); the file is never overwritten",
        })))
    }
    async fn browser_load_state(&self, args: &Map<String, Value>) -> Outcome {
        let path = state_file_path(required(args, "path")?)?;
        let session = self.session(required(args, "session_id")?).await?;
        let session = session.lock().await;
        let Engine::Browser { client, page, .. } = &session.engine else {
            return Err(BackendError::new(
                "session_type",
                "Expected browser session",
            ));
        };
        // Read and validate once: the same state is reported and restored.
        let state = rustscrapling_browser::read_state_file(&path)
            .await
            .map_err(BackendError::from)?;
        let mut local_storage_via = "cdp";
        match client.restore_state_for_page(page, &state).await {
            Ok(()) => {}
            Err(error) if browser_state::storage_domain_unavailable(&error) => {
                // Same fallback for the restore side: cookies through
                // `Storage.setCookies`, the active origin's localStorage
                // through `Runtime.evaluate`. Without a storage domain only
                // the page's own origin can be written, so a multi-origin file
                // is refused before anything is modified.
                if state.origins.len() > 1 {
                    return Err(BackendError::new(
                        "invalid_arguments",
                        "only the active top-level origin can be restored without a CDP storage domain",
                    ));
                }
                // Refuse an origin mismatch before any cookie or storage change.
                if let Some(origin) = state.origins.first() {
                    let Some(current) = browser_state::read_origin(page).await? else {
                        return Err(no_local_storage());
                    };
                    if current != origin.origin {
                        return Err(BackendError::new(
                            "invalid_arguments",
                            "saved localStorage origin differs from the current page origin",
                        ));
                    }
                }
                let mut cookies = state.clone();
                cookies.origins.clear();
                client.restore_state(&cookies).await?;
                if let Some(origin) = state.origins.first() {
                    browser_state::replace_local_storage(
                        page,
                        &origin.origin,
                        &origin.local_storage,
                    )
                    .await?;
                }
                local_storage_via = "runtime_evaluate";
            }
            Err(error) => return Err(error.into()),
        }
        Ok(structured(json!({
            "loaded": true,
            "path": required(args, "path")?,
            "contents": "playwright_storage_state",
            "origins": state.origins.len(),
            "local_storage_via": local_storage_via,
            "note": "Cookies and per-origin localStorage/IndexedDB replaced from the file; reload the page to use the restored state",
        })))
    }
    async fn browser_screenshot(&self, args: &Map<String, Value>) -> Outcome {
        let format = opt_str(args, "image_type")?.unwrap_or("png");
        if !matches!(format, "png" | "jpeg") {
            return Err(BackendError::new(
                "invalid_arguments",
                "image_type must be png or jpeg",
            ));
        }
        let quality = if args.get("quality").is_some_and(|v| !v.is_null()) {
            if format != "jpeg" {
                return Err(BackendError::new(
                    "invalid_arguments",
                    "'quality' is only valid when 'image_type' is 'jpeg'.",
                ));
            }
            let value = number(args, "quality", 0.0)?;
            if value > 100.0 || value.fract() != 0.0 {
                return Err(BackendError::new(
                    "invalid_arguments",
                    "quality must be an integer 0-100",
                ));
            }
            Some(value as u8)
        } else {
            None
        };
        let selector = opt_str(args, "selector")?;
        let reference = opt_str(args, "ref")?;
        if selector.is_some() && reference.is_some() {
            return Err(BackendError::new(
                "invalid_arguments",
                "Provide either 'selector' or 'ref', not both.",
            ));
        }
        let full_page = opt_bool(args, "full_page", false)?;
        if full_page && (selector.is_some() || reference.is_some()) {
            return Err(BackendError::new(
                "invalid_arguments",
                "'full_page' cannot be combined with 'selector' or 'ref'.",
            ));
        }
        let timeout_ms = number(args, "timeout", 30000.0)?;
        let session = self.session(required(args, "session_id")?).await?;
        let session = session.lock().await;
        let Engine::Browser { page, last_url, .. } = &session.engine else {
            return Err(BackendError::new(
                "session_type",
                "Expected browser session",
            ));
        };
        if last_url.is_none() {
            return Err(BackendError::new("no_page", "Call browser_fetch first"));
        }
        let element = selector
            .map(str::to_owned)
            .or_else(|| reference.map(|reference| format!("aria-ref={reference}")));
        let encoded = match element {
            Some(element) => {
                page.element_screenshot(&element, format, quality, timeout_ms)
                    .await?
            }
            None => {
                let capture = page.screenshot(format, quality, full_page);
                match Duration::try_from_secs_f64(timeout_ms / 1000.0) {
                    Ok(limit) if timeout_ms > 0.0 => tokio::time::timeout(limit, capture)
                        .await
                        .map_err(|_| {
                        BackendError::new("timeout", format!("Timeout {timeout_ms}ms exceeded."))
                    })??,
                    _ => capture.await?,
                }
            }
        };
        let url = page
            .current_url()
            .await
            .unwrap_or_else(|_| last_url.clone().unwrap_or_default());
        Ok(CallToolResult::success(vec![
            ContentBlock::image(encoded, format!("image/{format}")),
            ContentBlock::text(url),
        ]))
    }
    async fn network_list(&self, args: &Map<String, Value>) -> Outcome {
        let after = network_integer(args, "after_id", Some(0), 0, MAX_SAFE_NETWORK_ID)?;
        let limit = network_integer(args, "limit", Some(50), 1, 200)? as usize;
        let url_pattern = opt_str(args, "url_pattern")?;
        if url_pattern.is_some_and(|value| value.len() > 2048) {
            return Err(BackendError::new(
                "invalid_arguments",
                "url_pattern is too long",
            ));
        }
        let pattern = url_pattern
            .map(regex::Regex::new)
            .transpose()
            .map_err(|error| {
                BackendError::new("invalid_arguments", format!("Invalid url_pattern: {error}"))
            })?;
        let include_static = opt_bool(args, "include_static", false)?;
        let session = self.session(required(args, "session_id")?).await?;
        let mut s = session.lock().await;
        let Engine::Browser { page, network, .. } = &mut s.engine else {
            return Err(BackendError::new(
                "session_type",
                "Expected browser session",
            ));
        };
        // take_network() uses the same CDP response-body capture as the page's
        // network_records()/search_network_bodies() APIs, then clears the page
        // buffer so repeated MCP reads never assign new IDs to the same event.
        network.append(page.take_network().await)?;
        let matches = |r: &NetworkRecord| {
            pattern.as_ref().is_none_or(|p| p.is_match(r.filter_url()))
                && (include_static
                    || r.status.is_some_and(|status| status >= 400)
                    || r.resource_type.as_deref() == Some("XHR")
                    || r.resource_type.as_deref() == Some("Fetch"))
        };
        let filtered: Vec<_> = network
            .entries
            .iter()
            .filter(|entry| entry.id > after && matches(&entry.record))
            .take(limit)
            .map(|entry| network_info(entry.id, &entry.record))
            .collect();
        let next = filtered
            .last()
            .and_then(|v| v["id"].as_u64())
            .unwrap_or(after);
        let has_more = network
            .entries
            .iter()
            .any(|entry| entry.id > next && matches(&entry.record));
        Ok(structured(
            json!({"requests":filtered,"next_cursor":next,"has_more":has_more,"dropped_count":network.dropped_count}),
        ))
    }
    async fn network_request(&self, args: &Map<String, Value>) -> Outcome {
        let id = network_integer(args, "request_id", None, 1, MAX_SAFE_NETWORK_ID)?;
        let part = opt_str(args, "part")?.unwrap_or("summary");
        if !matches!(
            part,
            "summary" | "request_headers" | "request_body" | "response_headers" | "response_body"
        ) {
            return Err(BackendError::new(
                "invalid_arguments",
                format!(
                    "'{part}' is not a request part; use summary, request_headers, request_body, \
                     response_headers or response_body"
                ),
            ));
        }
        let session = self.session(required(args, "session_id")?).await?;
        let mut s = session.lock().await;
        let Engine::Browser { page, network, .. } = &mut s.engine else {
            return Err(BackendError::new(
                "session_type",
                "Expected browser session",
            ));
        };
        network.append(page.take_network().await)?;
        let record = network.get(id).ok_or_else(|| {
            BackendError::new("not_found", "Network record was evicted or does not exist")
        })?;
        // Upstream NetworkRequestModel: {request_id, part, data, note}.
        let (data, note) = match part {
            "summary" => (network_info(id, record), Value::Null),
            // Upstream `request.all_headers()` is complete; this layer stores
            // only names that cannot carry a credential, so the part is always
            // partial and says so, like upstream's `request_headers_partial`.
            "request_headers" => (
                json!(record.request_headers),
                json!("Headers are partial; full headers unavailable."),
            ),
            "request_body" => match &record.request_body {
                Some(body) => (json!(body), Value::Null),
                None => (Value::Null, json!("Body is absent.")),
            },
            "response_headers" => (
                json!(record.headers),
                // Only allow-listed, non-credential headers are recorded.
                json!("Headers are partial; full headers unavailable."),
            ),
            "response_body" => match &record.body {
                Some(body) => (json!(body), Value::Null),
                None => (
                    Value::Null,
                    json!("Body not captured (unsupported, binary, oversized, sensitive or unavailable)."),
                ),
            },
            _ => unreachable!("part validated above"),
        };
        Ok(structured(
            json!({"request_id":id,"part":part,"data":data,"note":note}),
        ))
    }
}

/// Upstream `_normalize_credentials`: a `{"username", "password"}` object.
fn credentials(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<(String, String)>, BackendError> {
    let Some(value) = args.get(key).filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let object = value.as_object().filter(|object| !object.is_empty());
    let Some(object) = object else {
        return Ok(None);
    };
    match (
        object.get("username").and_then(Value::as_str),
        object.get("password").and_then(Value::as_str),
    ) {
        (Some(user), Some(password)) => Ok(Some((user.to_owned(), password.to_owned()))),
        _ => Err(BackendError::new(
            "invalid_arguments",
            "Credentials dictionary must contain both 'username' and 'password' keys",
        )),
    }
}

/// Map upstream `impersonate` (a profile, a list picked at random, or null)
/// to the HTTP client's emulation profile.
fn impersonate_profile(value: &Value) -> Result<Option<String>, BackendError> {
    match value {
        Value::Null => Ok(None),
        Value::String(profile) => Ok(Some(profile.clone())),
        Value::Array(profiles) if !profiles.is_empty() => {
            let index = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as usize)
                .unwrap_or(0)
                % profiles.len();
            profiles[index]
                .as_str()
                .map(|profile| Some(profile.to_owned()))
                .ok_or_else(|| {
                    BackendError::new("invalid_arguments", "impersonate list must contain strings")
                })
        }
        _ => Err(BackendError::new(
            "invalid_arguments",
            "impersonate must be a browser name, a list of names or null",
        )),
    }
}

fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let bytes = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let triple = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(TABLE[((triple >> (18 - 6 * index)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Upstream `NetworkRequestInfo`: Playwright-style lowercase resource type
/// and an integer status (0 when the CDP layer saw no HTTP status).
fn network_info(id: u64, record: &NetworkRecord) -> Value {
    json!({
        "id": id,
        "url": record.url,
        "method": record.method.as_deref().unwrap_or("GET"),
        "resource_type": record.resource_type.as_deref().unwrap_or("other").to_ascii_lowercase(),
        "status": record.status.unwrap_or(0),
    })
}

/// Upstream `save_state`/`load_state` need an HTTP(S) document; Playwright
/// reports the same condition for an unopened or non-HTTP page.
fn no_local_storage() -> BackendError {
    BackendError::new(
        "invalid_arguments",
        "localStorage requires an HTTP(S) top-level page",
    )
}

/// State is a credential-bearing file. MCP callers can address only a safe
/// filename in a dedicated directory, never arbitrary host filesystem paths.
fn state_file_path(name: &str) -> Result<PathBuf, BackendError> {
    let stem = name.strip_suffix(".json").ok_or_else(|| {
        BackendError::new("invalid_state_path", "State filename must end in .json")
    })?;
    if stem.is_empty()
        || stem.len() > 64
        || !stem
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(BackendError::new(
            "invalid_state_path",
            "Use a simple filename such as session.json (letters, digits, _ or -)",
        ));
    }
    let root = std::env::var_os("RUSTSCRAPLING_STATE_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_state_dir);
    if std::fs::symlink_metadata(&root).is_err() {
        std::fs::create_dir_all(&root)
            .map_err(|_| BackendError::new("state_io", "Cannot create browser state directory"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).map_err(
                |_| BackendError::new("state_io", "Cannot protect browser state directory"),
            )?;
        }
    }
    let metadata = std::fs::symlink_metadata(&root)
        .map_err(|_| BackendError::new("state_io", "Cannot inspect browser state directory"))?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(BackendError::new(
            "invalid_state_path",
            "Browser state directory must not be a symlink",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(BackendError::new(
                "state_permissions",
                "Browser state directory must have private permissions (0700)",
            ));
        }
    }
    Ok(root.join(name))
}

fn default_state_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(data) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(data)
                .join("RustScrapling")
                .join("browser-states");
        }
    }
    #[cfg(unix)]
    {
        if let Some(data) = std::env::var_os("XDG_STATE_HOME") {
            return PathBuf::from(data)
                .join("rustscrapling")
                .join("browser-states");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".local/state/rustscrapling/browser-states");
        }
    }
    std::env::temp_dir().join("rustscrapling-browser-states")
}

/// The ID a session is registered under: the caller's `session_id`, else the
/// random 12-character hex ID upstream generates.
fn session_id_from(args: &Map<String, Value>) -> String {
    args.get("session_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string()[..12].to_owned())
}

/// Upstream MCP's duplicate-ID refusal: the session already exists, so a second
/// `browser_open` must not start another browser for it.
fn duplicate_session(id: &str) -> BackendError {
    BackendError::new(
        "duplicate_session",
        format!(
            "Session '{id}' already exists. Use a different ID or close the existing session first."
        ),
    )
}

fn required<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, BackendError> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BackendError::new("invalid_arguments", format!("Missing '{key}'")))
}
fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, BackendError> {
    match args.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v.as_str().map(Some).ok_or_else(|| {
            BackendError::new("invalid_arguments", format!("'{key}' must be string"))
        }),
    }
}
fn opt_bool(args: &Map<String, Value>, key: &str, default: bool) -> Result<bool, BackendError> {
    args.get(key).map_or(Ok(default), |v| {
        v.as_bool().ok_or_else(|| {
            BackendError::new("invalid_arguments", format!("'{key}' must be boolean"))
        })
    })
}

/// `SHADOW_SNAPSHOT_JS` from pinned Scrapling
/// `scrapling/engines/toolbelt/convertor.py` (BSD-3-Clause, see NOTICE).
const SHADOW_SNAPSHOT_JS: &str = r#"() => {
    if (!Array.from(document.querySelectorAll('*')).some(node => node.shadowRoot)) return null;
    const documentCopy = document.implementation.createHTMLDocument('');
    let roots = 0;
    function copy(node, pierce = true) {
        if (node.nodeType !== Node.ELEMENT_NODE) return node.cloneNode(true);
        const name = node.prefix ? `${node.prefix}:${node.localName}` : node.localName;
        const target = documentCopy.createElementNS(node.namespaceURI, name);
        for (const attr of node.attributes) target.setAttributeNS(attr.namespaceURI, attr.name, attr.value);
        if (pierce && node instanceof HTMLSlotElement && node.getRootNode() instanceof ShadowRoot) {
            const assigned = node.assignedNodes();
            for (const child of assigned.length ? assigned : node.childNodes) target.append(copy(child));
            return target;
        }
        if (pierce && node.shadowRoot) {
            roots++;
            const shadow = documentCopy.createElement('shadow-root');
            for (const child of node.shadowRoot.childNodes) shadow.append(copy(child));
            target.append(shadow);
        } else {
            const template = node instanceof HTMLTemplateElement;
            const source = template ? node.content : node;
            const destination = template ? target.content : target;
            for (const child of source.childNodes) destination.append(copy(child, pierce && !template));
        }
        return target;
    }
    const root = copy(document.documentElement);
    if (!roots) return null;
    document.adoptNode(root);
    const doctype = document.doctype ? new XMLSerializer().serializeToString(document.doctype) : '';
    return doctype + root.outerHTML;
}"#;

/// One engine's capture of the page, before it is rendered for the caller.
struct Capture {
    status: Option<u16>,
    final_url: String,
    body: String,
}

/// A failed capture, and whether another engine could plausibly serve it.
struct CaptureFailure {
    error: BackendError,
    /// Why the ladder would retry, recorded in the note.
    reason: FallbackReason,
    /// False when the failure is the caller's request or the destination policy
    /// (D-027), which a second browser would repeat.
    escalate: bool,
}

impl CaptureFailure {
    fn new(error: BackendError, reason: FallbackReason, escalate: bool) -> Self {
        Self {
            error,
            reason,
            escalate,
        }
    }

    /// Classify a CDP failure by the ladder's own retry kinds.
    fn from_backend(error: BackendError) -> Self {
        let (reason, escalate) = match error.kind.as_str() {
            "blocked" => (FallbackReason::Blocked, true),
            "timeout" => (FallbackReason::Timeout, true),
            "browser_unavailable" => (FallbackReason::Unavailable, true),
            "browser"
            | "browser_io"
            | "browser_protocol"
            | "browser_disconnected"
            | "transport" => (FallbackReason::Error, true),
            _ => (FallbackReason::Error, false),
        };
        Self {
            error,
            reason,
            escalate,
        }
    }
}

struct Fetched {
    body: String,
    final_url: String,
    status: Option<u16>,
    network: Vec<NetworkRecord>,
}

/// Navigate a configured page with the per-request upstream fetch options
/// (`google_search`, `extra_headers`, `blocked_domains`,
/// `disable_resources`, `network_idle`, `wait_selector`, `wait`,
/// `pierce_shadow`, `timeout`). Request-scoped settings are reset after.
async fn fetch_on_page(
    page: &BrowserPage,
    args: &Map<String, Value>,
) -> Result<Fetched, BackendError> {
    let url = required(args, "url")?;
    // Upstream `StealthConfig.__post_init__` raises the request timeout to 60 s
    // when `solve_cloudflare` is set, and the navigation uses that value.
    let solves_cloudflare = opt_bool(args, "solve_cloudflare", false)?;
    let timeout_ms =
        validate::fetch_timeout_ms(number(args, "timeout", 30000.0)?, solves_cloudflare);
    let mut headers = BTreeMap::new();
    if let Some(extra) = args.get("extra_headers").filter(|value| !value.is_null()) {
        for (name, value) in extra.as_object().ok_or_else(|| {
            BackendError::new("invalid_arguments", "extra_headers must be an object")
        })? {
            let value = value.as_str().ok_or_else(|| {
                BackendError::new("invalid_arguments", "extra_headers values must be strings")
            })?;
            headers.insert(name.clone(), value.to_owned());
        }
    }
    // Chrome rejects a Referer in Network.setExtraHTTPHeaders, so — like
    // Playwright — it becomes the navigation referrer instead. Upstream's
    // `google_search` overrides any supplied referer.
    let google = opt_bool(args, "google_search", true)?;
    let supplied_referer = headers
        .keys()
        .find(|name| name.eq_ignore_ascii_case("referer"))
        .cloned()
        .and_then(|name| headers.remove(&name));
    let referrer = if google {
        Some("https://www.google.com/".to_owned())
    } else {
        supplied_referer
    };
    let blocked: Vec<String> = match args.get("blocked_domains").filter(|v| !v.is_null()) {
        None => Vec::new(),
        Some(value) => value
            .as_array()
            .ok_or_else(|| {
                BackendError::new("invalid_arguments", "blocked_domains must be a list")
            })?
            .iter()
            .map(|domain| domain.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                BackendError::new("invalid_arguments", "blocked_domains must contain strings")
            })?,
    };
    let disable_resources = opt_bool(args, "disable_resources", false)?;
    if !headers.is_empty() {
        page.set_extra_headers(&headers).await?;
    }
    if !blocked.is_empty() {
        page.set_blocked_domains(&blocked).await?;
    }
    if disable_resources {
        page.set_resources_disabled(true).await?;
    }
    let outcome = async {
        page.navigate_with_referrer(
            url,
            Duration::try_from_secs_f64(timeout_ms / 1000.0).unwrap_or(Duration::from_secs(30)),
            referrer.as_deref(),
        )
        .await?;
        // Upstream: the stability waits are best effort ("continue if the wait
        // fails"). `_wait_for_page_stability` runs once after `page.goto`, then
        // again after the Cloudflare solver.
        if opt_bool(args, "network_idle", false)? {
            best_effort_network_idle(page, timeout_ms).await;
        }
        // Upstream `StealthySession.fetch` solves before `page_action` and
        // `wait_selector`, so a caller's selector is waited for on the settled
        // page, not on the interstitial the solver is about to clear.
        if solves_cloudflare {
            solve_cloudflare(page, timeout_ms).await?;
            // "Make sure the page is fully loaded after the captcha".
            if opt_bool(args, "network_idle", false)? {
                best_effort_network_idle(page, timeout_ms).await;
            }
        }
        if let Some(selector) = opt_str(args, "wait_selector")? {
            let state = match opt_str(args, "wait_selector_state")?.unwrap_or("attached") {
                "attached" => ElementState::Attached,
                "detached" => ElementState::Detached,
                "visible" => ElementState::Visible,
                "hidden" => ElementState::Hidden,
                other => {
                    return Err(BackendError::new(
                        "invalid_arguments",
                        format!("unknown wait_selector_state '{other}'"),
                    ))
                }
            };
            let _ = page
                .run_actions(
                    &[BrowserAction::WaitElement {
                        target: format!("{selector} >> nth=0"),
                        state,
                        timeout_ms,
                    }],
                    false,
                )
                .await;
        }
        let wait = number(args, "wait", 0.0)?;
        if wait > 0.0 {
            sleep(Duration::from_millis(wait as u64)).await;
        }
        // Upstream returns page.content() (no shadow DOM) unless
        // `pierce_shadow`, which serializes open shadow roots as
        // <shadow-root> elements via SHADOW_SNAPSHOT_JS.
        let pierced = if opt_bool(args, "pierce_shadow", false)? {
            page.evaluate_expression(SHADOW_SNAPSHOT_JS, None, true)
                .await
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
        } else {
            None
        };
        let body = match pierced {
            Some(body) => body,
            None => page.source_with_shadow(false).await?,
        };
        let final_url = page.current_url().await?;
        Ok::<_, BackendError>((body, final_url))
    }
    .await;
    // Request-scoped settings never leak into the next session request.
    if !headers.is_empty() {
        let _ = page.set_extra_headers(&BTreeMap::new()).await;
    }
    if !blocked.is_empty() {
        let _ = page.set_blocked_domains(&[]).await;
    }
    if disable_resources {
        let _ = page.set_resources_disabled(false).await;
    }
    let (body, final_url) = outcome?;
    let network = page.take_network().await;
    let status = network
        .iter()
        .rev()
        .find(|record| {
            record.url == final_url && record.resource_type.as_deref() == Some("Document")
        })
        .or_else(|| {
            network
                .iter()
                .rev()
                .find(|record| record.resource_type.as_deref() == Some("Document"))
        })
        .and_then(|record| record.status);
    Ok(Fetched {
        body,
        final_url,
        status,
        network,
    })
}

/// Upstream `additional_args` for this call: the Playwright context options
/// this port can apply. An empty or absent object means "apply nothing".
fn additional_args(args: &Map<String, Value>) -> Result<AdditionalArgs, BackendError> {
    match args.get("additional_args") {
        None | Some(Value::Null) => Ok(AdditionalArgs::default()),
        Some(value) => parse_additional_args(value).map_err(|error| match error {
            // A known upstream option this port has no CDP equivalent for keeps
            // its name, so a caller can tell what to drop (D-028).
            AdditionalArgsError::Unsupported { .. } => {
                BackendError::new("unsupported_option", error.to_string())
            }
            _ => BackendError::new("invalid_arguments", error.to_string()),
        }),
    }
}

/// Playwright's default action/navigation timeout used by upstream when a
/// tool exposes no timeout parameter.
const DEFAULT_PAGE_TIMEOUT_MS: f64 = 30_000.0;

/// Port of upstream `_search_snapshot`: keep matching lines, three lines of
/// context on each side and every ancestor line (by indentation), marking
/// omitted runs with `...`. Refs are never rewritten.
fn search_snapshot(snapshot: &str, pattern: &regex::Regex) -> String {
    let lines: Vec<&str> = if snapshot.is_empty() {
        Vec::new()
    } else {
        snapshot.split('\n').collect()
    };
    let matches: Vec<usize> = (0..lines.len())
        .filter(|&index| pattern.is_match(lines[index]))
        .collect();
    if matches.is_empty() {
        return String::new();
    }
    let mut retained = std::collections::BTreeSet::new();
    for &index in &matches {
        retained.extend(index.saturating_sub(3)..(index + 4).min(lines.len()));
    }
    let mut ancestors: Vec<(usize, usize)> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.chars().count() - line.trim_start().chars().count();
        while ancestors.last().is_some_and(|(depth, _)| *depth >= indent) {
            ancestors.pop();
        }
        if retained.contains(&index) {
            retained.extend(ancestors.iter().map(|(_, parent)| *parent));
        }
        ancestors.push((indent, index));
    }
    let mut output: Vec<&str> = Vec::new();
    let mut previous: Option<usize> = None;
    for &index in &retained {
        if index > previous.map_or(0, |p| p + 1) {
            output.push("...");
        }
        output.push(lines[index]);
        previous = Some(index);
    }
    if previous.is_some_and(|p| p + 1 < lines.len()) {
        output.push("...");
    }
    output.join("\n")
}

/// Convert one upstream `BrowserAction` JSON object (already validated
/// against the pinned schema) into the browser engine's action type, with
/// the same cross-field checks and messages as upstream `_validate_actions`.
fn parse_action(index: usize, raw: &Value) -> Result<BrowserAction, BackendError> {
    let invalid = |message: String| BackendError::new("invalid_arguments", message);
    let action = raw
        .as_object()
        .ok_or_else(|| invalid(format!("Action {index} must be an object.")))?;
    let kind = action
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("Action {index} has no valid type.")))?;
    let field = |key: &str| action.get(key).filter(|value| !value.is_null());
    let float = |key: &str, default: f64, min: Option<f64>| -> Result<f64, BackendError> {
        let value = match field(key) {
            None => default,
            Some(value) => value.as_f64().ok_or_else(|| {
                invalid(format!(
                    "Action {index} ({kind}): '{key}' must be a finite number."
                ))
            })?,
        };
        if !value.is_finite() || min.is_some_and(|min| value < min) {
            return Err(invalid(format!(
                "Action {index} ({kind}): '{key}' is out of range."
            )));
        }
        Ok(value)
    };
    let positive = |key: &str| -> Result<u32, BackendError> {
        match field(key) {
            None => Ok(1),
            Some(value) => value
                .as_u64()
                .filter(|count| (1..=u64::from(u32::MAX)).contains(count))
                .map(|count| count as u32)
                .ok_or_else(|| {
                    invalid(format!(
                        "Action {index} ({kind}): '{key}' must be a positive integer."
                    ))
                }),
        }
    };
    let target = field("target").and_then(Value::as_str).map(str::to_owned);
    let timeout_ms = float("timeout", 30_000.0, Some(0.0))?;
    let needs_target = || {
        target
            .clone()
            .ok_or_else(|| invalid(format!("Action {index} ({kind}) needs 'target'.")))
    };
    let pointer = || -> Result<PointerTarget, BackendError> {
        let x = field("x");
        let y = field("y");
        if target.is_none() == x.is_none() || x.is_none() != y.is_none() {
            return Err(invalid(format!(
                "Action {index} ({kind}) needs 'target' or both 'x' and 'y', not both."
            )));
        }
        Ok(match &target {
            Some(selector) => PointerTarget::Selector(selector.clone()),
            None => PointerTarget::Point {
                x: float("x", 0.0, None)?,
                y: float("y", 0.0, None)?,
            },
        })
    };
    let state = |key: &str| field(key).and_then(Value::as_str);
    Ok(match kind {
        "move" => BrowserAction::Move {
            target: pointer()?,
            timeout_ms,
            steps: positive("steps")?,
        },
        "click" => BrowserAction::Click {
            target: pointer()?,
            timeout_ms,
            button: match state("button").unwrap_or("left") {
                "left" => MouseButton::Left,
                "right" => MouseButton::Right,
                "middle" => MouseButton::Middle,
                other => return Err(invalid(format!("Action {index} (click): unknown button '{other}'."))),
            },
            click_count: positive("click_count")?,
            delay_ms: float("delay", 0.0, Some(0.0))?,
        },
        "wheel" => BrowserAction::Wheel {
            delta_x: float("delta_x", 0.0, None)?,
            delta_y: float("delta_y", 0.0, None)?,
        },
        "textbox" => BrowserAction::Textbox {
            target: needs_target()?,
            value: field("value")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("Action {index} (textbox): 'value' must be a string.")))?
                .to_owned(),
            clear: match field("clear") {
                None => true,
                Some(value) => value.as_bool().ok_or_else(|| {
                    invalid(format!("Action {index} (textbox): 'clear' must be boolean."))
                })?,
            },
            timeout_ms,
        },
        "checkbox" => BrowserAction::Checkbox {
            target: needs_target()?,
            checked: field("value").and_then(Value::as_bool).ok_or_else(|| {
                invalid(format!("Action {index} (checkbox): 'value' must be boolean."))
            })?,
            timeout_ms,
        },
        "radio" => {
            if field("value") != Some(&Value::Bool(true)) {
                return Err(invalid(format!("Action {index} (radio): 'value' must be true.")));
            }
            BrowserAction::Radio {
                target: needs_target()?,
                timeout_ms,
            }
        }
        "combobox" => BrowserAction::Combobox {
            target: needs_target()?,
            labels: match field("value") {
                Some(Value::String(label)) => vec![label.clone()],
                Some(Value::Array(labels)) => labels
                    .iter()
                    .map(|label| label.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        invalid(format!("Action {index} (combobox): labels must be strings."))
                    })?,
                _ => {
                    return Err(invalid(format!(
                        "Action {index} (combobox): 'value' must be a label or a list of labels."
                    )))
                }
            },
            timeout_ms,
        },
        "press_key" => BrowserAction::PressKey {
            key: field("key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
                .ok_or_else(|| invalid(format!("Action {index} (press_key): 'key' is required.")))?
                .to_owned(),
        },
        "dialog" => BrowserAction::Dialog {
            accept: field("accept").and_then(Value::as_bool).ok_or_else(|| {
                invalid(format!("Action {index} (dialog): 'accept' must be boolean."))
            })?,
            prompt_text: field("prompt_text").and_then(Value::as_str).map(str::to_owned),
        },
        "wait_time" => BrowserAction::WaitTime {
            milliseconds: match field("milliseconds") {
                Some(_) => float("milliseconds", 0.0, Some(0.0))?,
                None => {
                    return Err(invalid(format!(
                        "Action {index} (wait_time): 'milliseconds' is required."
                    )))
                }
            },
        },
        "wait_element" => BrowserAction::WaitElement {
            target: needs_target()?,
            state: match state("state").unwrap_or("visible") {
                "attached" => ElementState::Attached,
                "detached" => ElementState::Detached,
                "visible" => ElementState::Visible,
                "hidden" => ElementState::Hidden,
                other => return Err(invalid(format!("Action {index} (wait_element): unknown state '{other}'."))),
            },
            timeout_ms,
        },
        "wait_load" => BrowserAction::WaitLoad {
            state: match state("state") {
                Some("domcontentloaded") => LoadState::DomContentLoaded,
                Some("load") => LoadState::Load,
                Some("networkidle") => LoadState::NetworkIdle,
                _ => {
                    return Err(invalid(format!(
                        "Action {index} (wait_load): 'state' must be domcontentloaded, load or networkidle."
                    )))
                }
            },
            timeout_ms,
        },
        other => return Err(invalid(format!("Action {index} has unknown type '{other}'."))),
    })
}

/// Network cursors and request IDs are integers, never floating-point values.
/// Keep them within the exact JSON integer range of common MCP clients.
fn network_integer(
    args: &Map<String, Value>,
    key: &str,
    default: Option<u64>,
    min: u64,
    max: u64,
) -> Result<u64, BackendError> {
    let number = match args.get(key) {
        Some(value) => value.as_u64(),
        None => default,
    };
    number
        .filter(|number| (min..=max).contains(number))
        .ok_or_else(|| {
            BackendError::new(
                "invalid_arguments",
                format!("'{key}' must be an integer between {min} and {max}"),
            )
        })
}

fn number(args: &Map<String, Value>, key: &str, default: f64) -> Result<f64, BackendError> {
    let n = args
        .get(key)
        .map_or(default, |v| v.as_f64().unwrap_or(f64::NAN));
    if !n.is_finite() || n < 0.0 {
        return Err(BackendError::new(
            "invalid_arguments",
            format!("'{key}' must be a nonnegative finite number"),
        ));
    }
    Ok(n)
}
fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}
fn structured(value: Value) -> CallToolResult {
    CallToolResult::structured(value)
}
fn text(value: String) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(value)])
}

/// Upstream `_session_settings` for a browser session: a session that connected
/// over CDP reports no settings at all, so the endpoint — which may carry a
/// token in its query — is never echoed back through `list_sessions`.
fn browser_session_settings(args: &Map<String, Value>) -> Result<Value, BackendError> {
    let mut settings = Map::new();
    if opt_str(args, "cdp_url")?.is_none() {
        for key in [
            "headless",
            "real_chrome",
            "timezone_id",
            "locale",
            "useragent",
            "hide_canvas",
            "block_webrtc",
            "allow_webgl",
        ] {
            if let Some(value) = args.get(key).filter(|v| !v.is_object() && !v.is_array()) {
                settings.insert(key.to_owned(), value.clone());
            }
        }
    }
    // Upstream `_session_settings` reports only scalar settings, so a nested
    // `additional_args` object is not part of this dictionary; the session
    // keeps it next to its page instead (D-034).
    Ok(Value::Object(settings))
}

fn render_http(response: HttpResponse, args: &Map<String, Value>) -> Outcome {
    let (body, _charset) = decode_body(&response.headers, &response.body, &response.final_url);
    let content = render_args(&body, args)?;
    Ok(structured(
        json!({"status":response.status,"url":response.final_url,"content":content}),
    ))
}
/// Launch failed on both engines: name both, so a log is not silent.
fn both_launch_errors(
    primary: BackendError,
    fallback: BackendError,
    plan: &BrowserPlan,
) -> BackendError {
    let mut error = fallback;
    error.message = format!(
        "{} [{} after {} unavailable; primary: {}]",
        error.message,
        plan.fallback_label(),
        plan.primary.label(),
        primary.message
    );
    error
}

/// Neither engine produced a page: name both failures, as `BrowserLadder` does.
fn both_capture_errors(
    primary: CaptureFailure,
    fallback: BackendError,
    plan: &BrowserPlan,
) -> BackendError {
    let mut error = fallback;
    error.message = format!(
        "{} [{} after {} {}; primary: {}]",
        error.message,
        plan.fallback_label(),
        plan.primary.label(),
        primary.reason.label(),
        primary.error.message
    );
    error
}

/// A page the MCP executor itself refuses as a challenge.
fn challenge_reason(fetched: &Fetched) -> Option<FallbackReason> {
    check_challenge(&fetched.body, fetched.status)
        .err()
        .map(|_| FallbackReason::Blocked)
}

/// Upstream `PlaywrightConfig.__post_init__` → `construct_proxy_dict`: the
/// proxy is validated before a browser starts, and a rejected value names the
/// reason without echoing the value (it may carry a credential).
fn browser_proxy(args: &Map<String, Value>) -> Result<Option<ProxyConfig>, BackendError> {
    match args.get("proxy").filter(|value| !value.is_null()) {
        None => Ok(None),
        Some(value) => rustscrapling_browser::construct_proxy_dict(value)
            .map(Some)
            .map_err(|error| BackendError::new("invalid_arguments", error.to_string())),
    }
}

/// Hand a validated proxy to a Chrome launch: the server goes on the command
/// line, the credentials stay in memory for the CDP auth response.
fn apply_proxy(launch: &mut LaunchOptions, proxy: Option<&ProxyConfig>) {
    if let Some(proxy) = proxy {
        launch.proxy = Some(proxy.server().to_owned());
        launch.proxy_auth = proxy.auth();
    }
}

/// The launch arguments a session was opened with, kept for a later engine
/// switch (`browser_session_settings` stores exactly these keys).
fn session_launch_args(settings: &Value) -> Map<String, Value> {
    settings.as_object().cloned().unwrap_or_default()
}

/// Record an engine switch in `protocol`, the field the CLI receipt prints, so
/// a caller can tell the default engine did not produce the page.
fn record_note(result: &mut Value, note: Option<&FallbackNote>) {
    if let Some(note) = note {
        result["protocol"] = json!(note.to_protocol(Some("CDP")));
    }
}

/// Upstream `_translate_response`, plus the ladder's `protocol` note when the
/// default engine was switched for this page.
fn render_browser_with_note(
    html: &str,
    url: &str,
    status: Option<u16>,
    args: &Map<String, Value>,
    note: Option<&FallbackNote>,
) -> Outcome {
    let content = render_args(html, args)?;
    let mut result = json!({"status":status.unwrap_or(0),"url":url,"content":content});
    record_note(&mut result, note);
    Ok(structured(result))
}
/// Upstream `_translate_response`: every chunk of `Convertor._extract_content`
/// (including its trailing empty chunk) with C0 control characters removed.
fn render_args(html: &str, args: &Map<String, Value>) -> Result<Vec<String>, BackendError> {
    let format = opt_str(args, "extraction_type")?.unwrap_or("markdown");
    let mut chunks = render_chunks(
        html,
        format,
        opt_str(args, "css_selector")?,
        opt_bool(args, "main_content_only", true)?,
    )?;
    chunks.push(String::new());
    Ok(chunks)
}
fn render_chunks(
    html: &str,
    format: &str,
    css_selector: Option<&str>,
    main_content_only: bool,
) -> Result<Vec<String>, BackendError> {
    let format = ContentFormat::parse(format).ok_or_else(|| {
        BackendError::new(
            "invalid_arguments",
            format!("Unknown extraction type: {format}"),
        )
    })?;
    let chunks = convert_content(html, format, css_selector, main_content_only)
        .map_err(|error| BackendError::new("invalid_arguments", error))?;
    Ok(chunks
        .into_iter()
        .map(|chunk| {
            chunk
                .chars()
                .filter(|&c| !matches!(c as u32, 0x00..=0x08 | 0x0b | 0x0c | 0x0e..=0x1f))
                .collect()
        })
        .collect())
}
/// Upstream `SessionEntry.created_at` (`scrapling/core/ai/server.py`) is
/// `datetime.now(timezone.utc).isoformat()`: an ISO 8601 UTC timestamp with
/// microsecond precision. The crate no longer depends on `chrono`, so the same
/// shape is formatted straight from the system clock.
fn rfc3339_micros_now() -> String {
    rfc3339_micros(std::time::SystemTime::now())
}

fn rfc3339_micros(at: std::time::SystemTime) -> String {
    let since = at.duration_since(UNIX_EPOCH).unwrap_or_default();
    let days = i64::try_from(since.as_secs() / 86_400).unwrap_or(i64::MAX);
    let seconds_of_day = since.as_secs() % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:06}+00:00",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60,
        since.subsec_micros()
    )
}

/// Howard Hinnant's `civil_from_days`: turn days since 1970-01-01 into a
/// proleptic Gregorian date, without a calendar dependency.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = u32::try_from(day_of_year - (153 * month_index + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    })
    .unwrap_or(1);
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn check_challenge(body: &str, status: Option<u16>) -> Result<(), BackendError> {
    if let Some(kind) = detect_block(body, status, &BTreeMap::new()) {
        return Err(BackendError::new(
            "blocked",
            format!("Browser encountered a challenge: {kind:?}"),
        ));
    }
    Ok(())
}
/// Upstream `_detect_cloudflare`: the flavour decides which solve path runs, so
/// it is read from the document rather than from the status code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CloudflareChallenge {
    NonInteractive,
    Managed,
    Interactive,
    Embedded,
}

impl CloudflareChallenge {
    fn as_str(self) -> &'static str {
        match self {
            Self::NonInteractive => "non-interactive",
            Self::Managed => "managed",
            Self::Interactive => "interactive",
            Self::Embedded => "embedded",
        }
    }
}

const CLOUDFLARE_MAX_ATTEMPTS: u32 = 2;

fn detect_cloudflare(html: &str) -> Option<CloudflareChallenge> {
    for (needle, challenge) in [
        (
            "cType: 'non-interactive'",
            CloudflareChallenge::NonInteractive,
        ),
        ("cType: 'managed'", CloudflareChallenge::Managed),
        ("cType: 'interactive'", CloudflareChallenge::Interactive),
    ] {
        if html.contains(needle) {
            return Some(challenge);
        }
    }
    if html
        .to_ascii_lowercase()
        .contains("challenges.cloudflare.com/turnstile/v")
    {
        return Some(CloudflareChallenge::Embedded);
    }
    None
}

/// Port of upstream `_cloudflare_solver`. A cleared challenge returns Ok; one
/// that survives the retries returns a typed `blocked` error, so a challenge
/// page can never be reported as a successful fetch.
async fn solve_cloudflare(page: &BrowserPage, timeout_ms: f64) -> Result<(), BackendError> {
    let mut attempt = 0;
    loop {
        let html = page.source_with_shadow(false).await?;
        let Some(challenge) = detect_cloudflare(&html) else {
            return Ok(());
        };
        if attempt >= CLOUDFLARE_MAX_ATTEMPTS {
            return Err(BackendError::new(
                "blocked",
                format!(
                    "Cloudflare {} challenge was not cleared",
                    challenge.as_str()
                ),
            ));
        }
        attempt += 1;
        if challenge == CloudflareChallenge::NonInteractive {
            wait_for_challenge_clear(page).await?;
            continue;
        }
        match cloudflare_widget_corner(page, challenge).await? {
            Some((x, y)) => {
                // Upstream presses 26-28 px right and 25-27 px below the box corner.
                let point = PointerTarget::Point {
                    x: x + widget_jitter(26.0),
                    y: y + widget_jitter(25.0),
                };
                let _ = page
                    .run_actions(
                        &[BrowserAction::Click {
                            target: point,
                            timeout_ms,
                            button: MouseButton::Left,
                            click_count: 1,
                            delay_ms: 150.0,
                        }],
                        false,
                    )
                    .await;
                let _ = page
                    .run_actions(
                        &[BrowserAction::WaitLoad {
                            state: LoadState::NetworkIdle,
                            timeout_ms: 5_000.0,
                        }],
                        false,
                    )
                    .await;
            }
            None => sleep(Duration::from_millis(1_000)).await,
        }
        wait_for_challenge_clear(page).await?;
    }
}

/// Upstream `_wait_for_page_stability`'s `network_idle` branch, which logs and
/// continues when the wait fails.
async fn best_effort_network_idle(page: &BrowserPage, timeout_ms: f64) {
    let _ = page
        .run_actions(
            &[BrowserAction::WaitLoad {
                state: LoadState::NetworkIdle,
                timeout_ms,
            }],
            false,
        )
        .await;
}

/// Ten seconds of 100 ms polls, matching upstream's clearance wait.
async fn wait_for_challenge_clear(page: &BrowserPage) -> Result<(), BackendError> {
    for _ in 0..100 {
        if detect_cloudflare(&page.source_with_shadow(false).await?).is_none() {
            return Ok(());
        }
        sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Upstream jitters each click by 0-2 px so repeated solves are not identical.
fn widget_jitter(base: f64) -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    base + f64::from(nanos % 3)
}

/// Top-left corner of the clickable widget in viewport pixels. Turnstile lives in
/// a cross-origin iframe, so its box is measured from the top document, exactly
/// as upstream's `frame_element().bounding_box()` does.
async fn cloudflare_widget_corner(
    page: &BrowserPage,
    challenge: CloudflareChallenge,
) -> Result<Option<(f64, f64)>, BackendError> {
    const SCRIPT: &str = r#"function(options) {
        const corner = (element) => {
            if (!element) return null;
            const rect = element.getBoundingClientRect();
            if (!rect.width || !rect.height) return null;
            return { x: rect.x, y: rect.y };
        };
        const frames = [...document.querySelectorAll('iframe')];
        const turnstile = frames.find((frame) =>
            (frame.src || '').includes('challenges.cloudflare.com/cdn-cgi/challenge-platform/'));
        const measured = corner(turnstile);
        if (measured) return measured;
        if (options.embedded) return null;
        const boxes = document.querySelectorAll('.main-content p+div>div>div');
        return corner(boxes[boxes.length - 1]);
    }"#;
    let argument = json!({ "embedded": challenge == CloudflareChallenge::Embedded });
    let measured = page
        .evaluate_expression(SCRIPT, Some(&argument), true)
        .await?;
    let found = measured
        .get("x")
        .and_then(Value::as_f64)
        .zip(measured.get("y").and_then(Value::as_f64));
    Ok(found)
}

#[cfg(test)]
mod cloudflare_tests {
    use super::{detect_cloudflare, CloudflareChallenge};

    #[test]
    fn upstream_ctypes_select_the_matching_solve_path() {
        assert_eq!(
            detect_cloudflare("<script>window._cf_chl_opt = {cType: 'non-interactive'}</script>"),
            Some(CloudflareChallenge::NonInteractive)
        );
        assert_eq!(
            detect_cloudflare("<script>{cType: 'managed'}</script>"),
            Some(CloudflareChallenge::Managed)
        );
        assert_eq!(
            detect_cloudflare("<script>{cType: 'interactive'}</script>"),
            Some(CloudflareChallenge::Interactive)
        );
    }

    #[test]
    fn turnstile_script_marks_an_embedded_challenge() {
        assert_eq!(
            detect_cloudflare(
                r#"<script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script>"#
            ),
            Some(CloudflareChallenge::Embedded)
        );
    }

    #[test]
    fn an_ordinary_page_is_not_a_challenge() {
        assert_eq!(
            detect_cloudflare("<html><body><h1>ordinary article</h1></body></html>"),
            None
        );
    }

    #[test]
    fn the_ctypes_win_over_the_turnstile_script() {
        // An interactive interstitial also loads the Turnstile script, but
        // upstream checks cType first so it takes the coordinate-click path.
        assert_eq!(
            detect_cloudflare(
                r#"<script>{cType: 'interactive'}</script><script src="https://challenges.cloudflare.com/turnstile/v0/api.js"></script>"#
            ),
            Some(CloudflareChallenge::Interactive)
        );
    }
}

/// Upstream `browser_fetch_once` builds a stealth session, so it runs
/// `validate(params, StealthConfig)`; `browser_fetch` runs `validate_fetch` on
/// the keys it overrides. Both refuse the removed `capture_xhr` option and any
/// wrong-typed config field before a browser exists.
fn browser_options(args: &Map<String, Value>, once: bool) -> Result<(), BackendError> {
    if once {
        validate::validate(args, ConfigModel::Stealth)
    } else {
        validate::validate_fetch(args, ConfigModel::Stealth)
    }
}
/// `RUSTSCRAPLING_OBSCURA_PATH`, else `obscura` on PATH: the same default the
/// CLI uses as its primary engine.
fn obscura_executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH") {
        let executable = PathBuf::from(path);
        if executable.is_file() {
            return Some(executable);
        }
    }
    let name = if cfg!(windows) {
        "obscura.exe"
    } else {
        "obscura"
    };
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    })
}
fn default_chrome() -> Option<PathBuf> {
    for var in [
        // The CLI's variable, so one deployment setting names the same browser
        // for both entry points.
        "RUSTSCRAPLING_CHROME_PATH",
        "SCRAPLING_EXECUTABLE_PATH",
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
        "CHROME_FOR_TESTING",
        "RUSTSCRAPLING_CHROME",
    ] {
        if let Some(path) = std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_file())
        {
            return Some(path);
        }
    }
    if let Some(installed) = rustscrapling_browser::installed::installed_chrome() {
        return Some(installed);
    }
    #[cfg(windows)]
    for candidate in [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    #[cfg(unix)]
    for candidate in [
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/home/hatch/chrome-for-testing/chrome-linux64/chrome",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod network_tests {
    use super::*;

    fn record(index: usize, body: Option<String>) -> NetworkRecord {
        let mut record = NetworkRecord::from_url(format!("https://example.test/api/{index}"));
        record.method = Some("GET".into());
        record.status = Some(200);
        record.resource_type = Some("XHR".into());
        record.request_id = Some(format!("cdp-{index}"));
        record.mime_type = Some("application/json".into());
        record.body = body;
        record
    }

    #[test]
    fn request_ids_never_shift_and_eviction_count_is_exact() {
        let mut history = NetworkHistory::default();
        // Upstream keeps 1000 records (`_network.py`), so overflow starts at 1001.
        for index in 0..MAX_NETWORK_RECORDS + 12 {
            history.append([record(index, None)]).unwrap();
        }
        assert_eq!(history.entries.len(), MAX_NETWORK_RECORDS);
        assert_eq!(history.dropped_count, 12);
        assert_eq!(history.entries.front().unwrap().id, 13);
        assert_eq!(
            history.entries.back().unwrap().id,
            (MAX_NETWORK_RECORDS + 12) as u64
        );
        assert!(history.get(1).is_none());
        assert_eq!(
            history.get(13).unwrap().request_id.as_deref(),
            Some("cdp-12")
        );
        history
            .append([record(MAX_NETWORK_RECORDS + 12, None)])
            .unwrap();
        assert_eq!(history.entries.front().unwrap().id, 14);
        assert_eq!(
            history.entries.back().unwrap().id,
            (MAX_NETWORK_RECORDS + 13) as u64
        );
        assert_eq!(history.dropped_count, 13);
    }

    #[test]
    fn total_body_limit_is_enforced_without_reassigning_ids() {
        let mut history = NetworkHistory::default();
        // A body at the per-record limit is kept; the 20 MiB total is upstream's
        // `MAX_TOTAL_BODY_BYTES`, so 22 MiB of bodies evicts the oldest two.
        let body = "x".repeat(MAX_NETWORK_BODY_BYTES);
        for index in 0..22 {
            history.append([record(index, Some(body.clone()))]).unwrap();
        }
        assert_eq!(history.body_bytes, MAX_NETWORK_TOTAL_BODY_BYTES);
        assert_eq!(history.entries.len(), 20);
        assert_eq!(history.dropped_count, 2);
        assert_eq!(history.entries.front().unwrap().id, 3);
        history
            .append([record(22, Some("x".repeat(MAX_NETWORK_BODY_BYTES + 1)))])
            .unwrap();
        assert_eq!(history.entries.len(), 21);
        assert_eq!(history.body_bytes, MAX_NETWORK_TOTAL_BODY_BYTES);
        assert!(history.get(23).unwrap().body.is_none());
    }

    #[test]
    fn snapshot_search_keeps_context_and_ancestors_like_upstream() {
        let snapshot = "- generic [ref=e1]:\n  - list [ref=e2]:\n    - listitem [ref=e3]: a\n    - listitem [ref=e4]: b\n    - listitem [ref=e5]: c\n    - listitem [ref=e6]: d\n    - listitem [ref=e7]: e\n    - listitem [ref=e8]: f\n    - listitem [ref=e9]: Target\n    - listitem [ref=e10]: h\n  - button \"Go\" [ref=e11]\n  - text: tail1\n  - text: tail2\n  - text: tail3\n  - text: tail4";
        let pattern = regex::Regex::new("Target").unwrap();
        assert_eq!(
            super::search_snapshot(snapshot, &pattern),
            "- generic [ref=e1]:\n  - list [ref=e2]:\n...\n    - listitem [ref=e6]: d\n    - listitem [ref=e7]: e\n    - listitem [ref=e8]: f\n    - listitem [ref=e9]: Target\n    - listitem [ref=e10]: h\n  - button \"Go\" [ref=e11]\n  - text: tail1\n..."
        );
        assert_eq!(
            super::search_snapshot(snapshot, &regex::Regex::new(r"e1\]").unwrap()),
            "- generic [ref=e1]:\n  - list [ref=e2]:\n    - listitem [ref=e3]: a\n    - listitem [ref=e4]: b\n..."
        );
        assert_eq!(
            super::search_snapshot(snapshot, &regex::Regex::new("nope").unwrap()),
            ""
        );
        assert_eq!(super::search_snapshot("", &pattern), "");
    }

    #[test]
    fn numeric_network_arguments_require_exact_bounded_integers() {
        let good = json!({"after_id":140,"limit":200,"request_id":MAX_SAFE_NETWORK_ID});
        let args = good.as_object().unwrap();
        assert_eq!(
            network_integer(args, "after_id", Some(0), 0, MAX_SAFE_NETWORK_ID).unwrap(),
            140
        );
        assert_eq!(
            network_integer(args, "limit", Some(50), 1, 200).unwrap(),
            200
        );
        assert_eq!(
            network_integer(args, "request_id", None, 1, MAX_SAFE_NETWORK_ID).unwrap(),
            MAX_SAFE_NETWORK_ID
        );
        for invalid in [
            json!(-1),
            json!(1.5),
            json!(null),
            json!("NaN"),
            json!(9007199254740992_u64),
            json!(1e100),
            json!(f64::NAN),
            json!(f64::INFINITY),
            json!(true),
        ] {
            let args = json!({"after_id":invalid});
            assert!(network_integer(
                args.as_object().unwrap(),
                "after_id",
                Some(0),
                0,
                MAX_SAFE_NETWORK_ID
            )
            .is_err());
        }
        for invalid in [json!(0), json!(-1), json!(201), json!(2.5), json!(u64::MAX)] {
            let args = json!({"limit":invalid});
            assert!(network_integer(args.as_object().unwrap(), "limit", Some(50), 1, 200).is_err());
        }
        assert!(network_integer(&Map::new(), "request_id", None, 1, MAX_SAFE_NETWORK_ID).is_err());
    }
}

/// D-035: the proxy reaches the launch as two separate values — a
/// credential-free `--proxy-server` and an in-memory `ProxyAuth` — and never
/// through the session settings a caller can read back.
#[cfg(test)]
mod proxy_launch_tests {
    use super::*;

    const MARKER: &str = "launch-marker-3d7a";

    #[test]
    fn a_validated_proxy_becomes_a_server_and_an_in_memory_credential() {
        let args = json!({
            "proxy": {
                "server": "socks5://proxy.example.com:1080",
                "username": "fixture-user",
                "password": MARKER,
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let proxy = browser_proxy(&args).unwrap().expect("a proxy");
        let mut launch = LaunchOptions::new("/chrome");
        apply_proxy(&mut launch, Some(&proxy));
        assert_eq!(
            launch.proxy.as_deref(),
            Some("socks5://proxy.example.com:1080")
        );
        // The command line carries no credential.
        assert!(!launch.proxy.as_deref().unwrap().contains('@'));
        assert!(!launch.proxy.as_deref().unwrap().contains(MARKER));
        let auth = launch.proxy_auth.as_ref().expect("credentials");
        assert_eq!(auth.username(), "fixture-user");
        assert_eq!(auth.password(), MARKER);
        // `Debug` on the launch options is what a caller logs.
        let rendered = format!("{launch:?}");
        assert!(!rendered.contains(MARKER), "{rendered}");
        assert!(!rendered.contains("fixture-user"), "{rendered}");
    }

    #[test]
    fn a_proxy_without_credentials_leaves_the_auth_hook_off() {
        let args = json!({"proxy": "http://proxy.example.com:8080"})
            .as_object()
            .unwrap()
            .clone();
        let proxy = browser_proxy(&args).unwrap().expect("a proxy");
        let mut launch = LaunchOptions::new("/chrome");
        apply_proxy(&mut launch, Some(&proxy));
        assert_eq!(
            launch.proxy.as_deref(),
            Some("http://proxy.example.com:8080")
        );
        assert!(launch.proxy_auth.is_none());
    }

    /// `list_sessions` reports `Session.settings`; a credential must not be
    /// reachable from it.
    #[test]
    fn session_settings_never_carry_the_proxy() {
        let args = json!({
            "session_id": "s",
            "headless": true,
            "locale": "de-DE",
            "proxy": {
                "server": "http://proxy.example.com:8080",
                "username": "fixture-user",
                "password": MARKER,
            }
        })
        .as_object()
        .unwrap()
        .clone();
        let settings = browser_session_settings(&args).unwrap();
        let rendered = settings.to_string();
        assert!(!rendered.contains(MARKER), "{rendered}");
        assert!(!rendered.contains("fixture-user"), "{rendered}");
        assert!(settings.get("proxy").is_none(), "{rendered}");
    }

    /// A refused proxy names the reason and never echoes the value.
    #[test]
    fn a_refused_proxy_is_paraphrased() {
        let args = json!({"proxy": {"server": 9, "password": MARKER}})
            .as_object()
            .unwrap()
            .clone();
        let error = browser_proxy(&args).expect_err("server must be a string");
        assert_eq!(error.kind, "invalid_arguments");
        assert!(!error.message.contains(MARKER), "{error:?}");
        let args = json!({"proxy": "invalid-proxy-format"})
            .as_object()
            .unwrap()
            .clone();
        let error = browser_proxy(&args).expect_err("urlparse cannot read it");
        assert_eq!(error.kind, "invalid_arguments");
        assert!(error.message.contains("Invalid proxy string"), "{error:?}");
    }
}

#[cfg(test)]
mod destination_policy_tests {
    use super::{
        browser_session_settings, challenge_reason, ladder_page_reason, resolve_browser_plan,
        BrowserSource, CallLimits, FallbackReason, Fetched, InternalAddressPolicy, NetworkPolicy,
        RuntimeBackend,
    };
    use rustscrapling_browser::AddressPolicy;
    use rustscrapling_http::HttpOptions;
    use serde_json::json;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::PathBuf;
    use std::time::Duration;

    /// D-027: the browser guard judges a destination with the HTTP layer's own
    /// predicate, so the two paths cannot drift apart.
    ///
    /// `InternalAddressPolicy::is_internal` delegates to
    /// `rustscrapling_http::is_internal_address`, so comparing the two calls is
    /// *by design* not an independent oracle (the review of D-027 called it
    /// tautological). What this test checks independently is the expected
    /// verdict for each range, spelled out below; the exhaustive range coverage
    /// belongs to the HTTP layer's own suite —
    /// `crates/rustscrapling-http/tests/internal_addresses.rs`
    /// (`ipv4_internal_ranges_are_refused`, `ipv6_internal_ranges_are_refused`)
    /// — which both callers inherit through that one function. If the shared
    /// predicate changes, this table fails even though both calls agree.
    #[test]
    fn the_browser_guard_classifies_with_the_http_rule() {
        let policy = InternalAddressPolicy;
        let cases: [(IpAddr, bool); 22] = [
            // Internal: loopback, RFC1918, link-local metadata, CGNAT,
            // documentation, benchmarking, reserved, broadcast, multicast,
            // unspecified.
            (IpAddr::V4(Ipv4Addr::LOCALHOST), true),
            (IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), true),
            (IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(198, 18, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::new(255, 255, 255, 255)), true),
            (IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1)), true),
            (IpAddr::V4(Ipv4Addr::UNSPECIFIED), true),
            // Internal IPv6: loopback, link-local, unique-local, deprecated
            // site-local, documentation, and the ranges that embed an IPv4
            // destination (mapped, NAT64, 6to4).
            (IpAddr::V6(std::net::Ipv6Addr::LOCALHOST), true),
            ("fe80::1".parse().unwrap(), true),
            ("fc00::1".parse().unwrap(), true),
            ("fec0::1".parse().unwrap(), true),
            ("2001:db8::1".parse().unwrap(), true),
            ("::ffff:127.0.0.1".parse().unwrap(), true),
            ("64:ff9b::7f00:1".parse().unwrap(), true),
            ("2002:7f00:1::".parse().unwrap(), true),
            // Public: the same decision has to leave ordinary destinations
            // alone, or every guarded fetch would fail.
            (IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), false),
            (
                IpAddr::V6("2606:2800:220:1:248:1893:25c8:1946".parse().unwrap()),
                false,
            ),
            (IpAddr::V6("2001:4860:4860::8888".parse().unwrap()), false),
        ];
        for (address, internal) in cases {
            assert_eq!(policy.is_internal(address), internal, "{address}");
            assert_eq!(
                rustscrapling_http::is_internal_address(address),
                internal,
                "{address} (HTTP layer)"
            );
        }
    }

    /// D-027: a refused destination becomes a policy refusal that names the
    /// host only — no URL, path, query or credential is echoed.
    #[test]
    fn refused_browser_destinations_are_a_policy_error() {
        assert!(RuntimeBackend::guard_error(Vec::new()).is_none());
        let error = RuntimeBackend::guard_error(vec!["127.0.0.2".to_owned()])
            .expect("a refused destination is an error");
        assert_eq!(error.kind, "blocked_by_policy");
        let message = error.message;
        assert!(message.contains("127.0.0.2"), "{message}");
        assert!(!message.contains("http://"), "{message}");

        let both = RuntimeBackend::guard_error(vec![
            "127.0.0.2".to_owned(),
            "metadata.internal".to_owned(),
        ])
        .expect("refused destinations are an error");
        assert!(both.message.contains("127.0.0.2, metadata.internal"));
    }

    /// D-027: an exposed server refuses an attached browser (`cdp_url`),
    /// because the guard has to be applied at launch to be the only egress.
    #[tokio::test]
    async fn exposed_servers_refuse_an_unattachable_browser_endpoint() {
        let exposed = RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: Vec::new(),
        });
        let args = json!({"cdp_url": "ws://127.0.0.1:9222/devtools/browser/abc"});
        let plan = exposed.browser_plan(args.as_object().unwrap()).unwrap();
        let error = exposed
            .launch_browser(args.as_object().unwrap(), &plan.primary, None)
            .await
            .err()
            .expect("cdp_url is not guardable");
        assert_eq!(error.kind, "blocked_by_policy");
        assert!(error.message.contains("cdp_url"), "{error:?}");
    }

    /// The default engine order: an explicit choice is used alone, and the
    /// default is Obscura with Chrome behind it (G-04's default lane).
    #[test]
    fn the_browser_plan_follows_the_pinned_or_default_lane() {
        let chrome = PathBuf::from("/chrome");
        let obscura = PathBuf::from("/obscura");
        for pinned in [
            BrowserSource::Endpoint("ws://127.0.0.1:9222/devtools/browser/x".into()),
            BrowserSource::Chrome(chrome.clone()),
        ] {
            let plan = resolve_browser_plan(
                Some(pinned),
                false,
                Some(obscura.clone()),
                Some(chrome.clone()),
            )
            .expect("a pinned engine is a plan");
            assert!(plan.fallback.is_none());
        }
        let plan = resolve_browser_plan(None, false, Some(obscura.clone()), Some(chrome.clone()))
            .expect("both engines are installed");
        assert_eq!(plan.primary, BrowserSource::Obscura(obscura.clone()));
        assert_eq!(plan.fallback, Some(BrowserSource::Chrome(chrome.clone())));
        assert_eq!(plan.fallback_label(), "chrome");
        assert_eq!(plan.primary.label(), "obscura");
        // Obscura is always headless, so a visible window starts Chrome.
        let headed = resolve_browser_plan(None, true, Some(obscura.clone()), Some(chrome.clone()))
            .expect("Chrome can be visible");
        assert_eq!(headed.primary, BrowserSource::Chrome(chrome.clone()));
        assert!(headed.fallback.is_none());
        // A Chromium launch switch is a Chrome capability too: DoH starts
        // Chrome directly instead of launching an engine that cannot honour it.
        let doh = resolve_browser_plan(None, true, Some(obscura), Some(chrome.clone()))
            .expect("Chrome can route DNS through DoH");
        assert_eq!(doh.primary, BrowserSource::Chrome(chrome));
        assert!(doh.fallback.is_none());
        let missing = resolve_browser_plan(None, false, None, None);
        assert_eq!(
            missing.err().map(|error| error.kind).as_deref(),
            Some("browser_unavailable")
        );
    }

    /// A challenged or thin page is exactly what the ladder retries on the
    /// fallback engine; a usable article is never retried.
    #[test]
    fn a_session_capture_uses_the_ladder_retry_policy() {
        let capture = |body: &str, status: Option<u16>| Fetched {
            body: body.to_owned(),
            final_url: "http://127.0.0.1:9/page".into(),
            status,
            network: Vec::new(),
        };
        let challenge = capture(
            "<html><head><title>Just a moment...</title></head>\
             <body><script>window._cf_chl_opt={};</script></body></html>",
            Some(403),
        );
        assert_eq!(
            challenge_reason(&challenge),
            Some(FallbackReason::Blocked),
            "the MCP challenge check and the ladder must agree"
        );
        assert_eq!(
            ladder_page_reason(challenge.status.unwrap_or(0), challenge.body.as_bytes()),
            Some(FallbackReason::Blocked)
        );
        let shell = capture(
            "<html><body><div id=app></div><script src=/app.js></script></body></html>",
            Some(200),
        );
        assert_eq!(challenge_reason(&shell), None);
        assert_eq!(
            ladder_page_reason(shell.status.unwrap_or(0), shell.body.as_bytes()),
            Some(FallbackReason::ThinContent)
        );
        let prose = "This article explains how a crawler resolves links. ".repeat(20);
        let article = capture(
            &format!("<html><body><article>{prose}</article></body></html>"),
            Some(200),
        );
        assert_eq!(challenge_reason(&article), None);
        assert_eq!(
            ladder_page_reason(article.status.unwrap_or(0), article.body.as_bytes()),
            None
        );
    }

    /// The policy has to reach the HTTP client, which is what enforces it at
    /// connect time and pins the checked addresses (D-014, D-023).
    #[test]
    fn the_destination_policy_reaches_the_http_client() {
        let mut options = HttpOptions::default();
        RuntimeBackend::new().guard_options(&mut options);
        assert!(!options.block_internal_destinations);
        assert!(options.allowed_internal_hosts.is_empty());

        let exposed = RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: vec!["internal.example".into()],
        });
        let mut options = HttpOptions::default();
        exposed.guard_options(&mut options);
        assert!(options.block_internal_destinations);
        assert_eq!(
            options.allowed_internal_hosts,
            vec!["internal.example".to_owned()]
        );
    }

    /// Upstream `_session_settings`: a CDP session reports no settings, so a
    /// token in the endpoint query is never echoed by `list_sessions`.
    #[test]
    fn cdp_sessions_report_no_settings_and_never_echo_the_endpoint() {
        let cdp = json!({
            "session_id": "s",
            "cdp_url": "ws://127.0.0.1:9222/devtools/browser/abc?token=TOKEN",
            "locale": "de-DE"
        });
        let args = cdp.as_object().unwrap();
        assert_eq!(browser_session_settings(args).unwrap(), json!({}));

        let local = json!({"session_id": "s", "locale": "de-DE", "headless": false});
        let args = local.as_object().unwrap();
        let settings = browser_session_settings(args).unwrap();
        assert_eq!(settings["locale"], json!("de-DE"));
        assert_eq!(settings["headless"], json!(false));
        assert!(settings.get("cdp_url").is_none());
    }

    /// D-034: Obscura takes `obscura serve` options, not Chromium switches, so
    /// the DoH launch flag is refused by name instead of being dropped.
    #[tokio::test]
    async fn obscura_refuses_the_doh_switch_by_name() {
        let backend = RuntimeBackend::new().with_dns_over_https(true);
        let args = json!({}).as_object().unwrap().clone();
        let error = backend
            .launch_obscura(&args, &PathBuf::from("/obscura"), None)
            .await
            .err()
            .expect("Obscura cannot route DNS through DoH");
        assert_eq!(error.kind, "unsupported_option");
        assert!(error.message.contains("--dns-over-https"), "{error:?}");
    }

    /// D-024: an exposed server caps `timeout` (upstream `timeout: null` is
    /// 86,400 s) and the whole call at finite server-side values.
    #[test]
    fn exposed_calls_have_server_side_time_limits() {
        let limits = CallLimits::default();
        assert!(limits.max_timeout <= Duration::from_secs(120), "{limits:?}");
        assert!(
            limits.max_duration <= Duration::from_secs(300),
            "{limits:?}"
        );
        assert!(limits.max_timeout <= limits.max_duration, "{limits:?}");

        let exposed = RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: Vec::new(),
        });
        assert_eq!(
            exposed.hop_timeout(86_400.0),
            limits.max_timeout.as_secs_f64()
        );
        assert_eq!(exposed.hop_timeout(5.0), 5.0);
        // The default policy keeps the upstream `null` value.
        assert_eq!(RuntimeBackend::new().hop_timeout(86_400.0), 86_400.0);
    }

    /// D-024: the pre-check compares the allowlist through `normalize_host`, so
    /// a configured trailing dot or IPv6 brackets name the same host as the
    /// URL does.
    #[tokio::test]
    async fn the_allowlist_uses_the_shared_host_normalization() {
        let backend = RuntimeBackend::with_policy(NetworkPolicy {
            block_private: true,
            allowed_internal_hosts: vec!["127.0.0.1.".into(), "[::1]".into()],
        });
        assert!(backend.check_destination("http://127.0.0.1/").await.is_ok());
        assert!(backend.check_destination("http://[::1]/").await.is_ok());
        assert!(backend.check_destination("http://10.0.0.1/").await.is_err());
    }
}

#[cfg(test)]
mod timestamp_tests {
    use super::{civil_from_days, rfc3339_micros};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn created_at_matches_the_upstream_isoformat_shape() {
        // `datetime.fromtimestamp(0, timezone.utc).isoformat()` is
        // "1970-01-01T00:00:00+00:00"; the MCP entry keeps microseconds, so the
        // fractional part is always present here.
        assert_eq!(
            rfc3339_micros(UNIX_EPOCH),
            "1970-01-01T00:00:00.000000+00:00"
        );
        let leap = UNIX_EPOCH + Duration::new(1_709_164_800, 123_456_000);
        assert_eq!(rfc3339_micros(leap), "2024-02-29T00:00:00.123456+00:00");
        // Last second of a non-leap year, and the first second of the next one.
        assert_eq!(
            rfc3339_micros(UNIX_EPOCH + Duration::new(1_704_067_199, 999_999_000)),
            "2023-12-31T23:59:59.999999+00:00"
        );
        assert_eq!(
            rfc3339_micros(UNIX_EPOCH + Duration::new(1_704_067_200, 0)),
            "2024-01-01T00:00:00.000000+00:00"
        );
    }

    #[test]
    fn civil_dates_cover_century_leap_rules() {
        // 2000-03-01 is cycle day 11017; 2100 is not a leap year.
        assert_eq!(civil_from_days(11_017), (2000, 3, 1));
        assert_eq!(civil_from_days(47_541), (2100, 3, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }
}
