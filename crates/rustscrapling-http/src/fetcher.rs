//! Port of upstream `Fetcher`, `AsyncFetcher`, `FetcherSession` and
//! `BaseFetcher` (Python `scrapling/fetchers/requests.py`,
//! `scrapling/engines/static.py` and `scrapling/engines/toolbelt/custom.py`
//! at 95cf9019).
//!
//! Upstream splits a blocking class (`Fetcher`) from an asyncio one
//! (`AsyncFetcher`); both share the same request building, defaults and
//! argument semantics, and differ only in how the result is awaited. Rust has
//! one implementation: [`Fetcher`] is async, and a blocking caller drives it on
//! its own runtime, so both upstream classes map to this single entry point.
//!
//! Differences that are deliberate, and recorded in `docs/compat/`:
//!
//! * `timeout=None` (upstream: wait forever) becomes a 24-hour budget, because
//!   `HttpClient` only accepts positive timeouts.
//! * `max_redirects=-1` (upstream: unlimited) becomes `None`, which the client
//!   still caps at 100 hops for loop protection.
//! * `follow_redirects="safe"` is the default in both, but the Rust refusal
//!   list also covers CGNAT, documentation and reserved ranges.
//! * Form values are percent-encoded with the WHATWG form set instead of
//!   Python's `quote_plus`; the decoded key/value pairs a server receives are
//!   identical, only the escaping of `!*'()` differs.
//! * `stealthy_headers=False` with `impersonate=None` generates no browser
//!   headers in either implementation, but upstream's `generate_headers`
//!   fallback is not ported, so a browser-looking User-Agent is only sent when
//!   an impersonation profile is selected.

use crate::{
    CoherentFingerprintProfile, ErrorKind, HttpClient, HttpError, HttpOptions, HttpRequest,
    HttpResponse, Protocol, ProxyRotator, SessionHandoffJar,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

/// Redirect policy. Upstream's default `"safe"` follows redirects but refuses
/// targets on internal or private addresses; `True` follows everything and
/// `False` follows nothing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FollowRedirects {
    #[default]
    Safe,
    Always,
    Never,
}

/// One element of an upstream `data=` or `params=` mapping.
///
/// Python stringifies every scalar and repeats the key for every list item, so
/// `None` is sent as `"None"` and `2` as `"2"`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormValue {
    Text(String),
    None,
    List(Vec<String>),
}

impl FormValue {
    fn write_pairs(&self, key: &str, form: &mut url::form_urlencoded::Serializer<'_, String>) {
        match self {
            Self::Text(text) => {
                form.append_pair(key, text);
            }
            Self::None => {
                form.append_pair(key, "None");
            }
            Self::List(items) => {
                for item in items {
                    form.append_pair(key, item);
                }
            }
        }
    }
}

impl From<&str> for FormValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for FormValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<i64> for FormValue {
    fn from(value: i64) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<Vec<&str>> for FormValue {
    fn from(value: Vec<&str>) -> Self {
        Self::List(value.into_iter().map(str::to_owned).collect())
    }
}

impl From<Vec<String>> for FormValue {
    fn from(value: Vec<String>) -> Self {
        Self::List(value)
    }
}

impl From<Vec<i64>> for FormValue {
    fn from(value: Vec<i64>) -> Self {
        Self::List(value.iter().map(ToString::to_string).collect())
    }
}

/// `urlencode(mapping, doseq=True)`: repeated keys for lists, `"None"` for
/// `None`, decimal strings for numbers.
pub fn encode_form(pairs: &[(String, FormValue)]) -> String {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        value.write_pairs(key, &mut form);
    }
    form.finish()
}

/// Request body built from upstream `data=`/`json=`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormData {
    /// A mapping, encoded as `application/x-www-form-urlencoded`.
    Map(Vec<(String, FormValue)>),
    /// A string, sent untouched.
    Text(String),
}

/// Client certificate for mutual TLS (`cert=` upstream).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientCert {
    Pem(PathBuf),
    Pair { cert: PathBuf, key: PathBuf },
}

/// Parser arguments of the upstream `Selector`/`BaseFetcher` classes:
/// `huge_tree`, `keep_comments`, `adaptive`, `storage`, `storage_args` and
/// `adaptive_domain`.
///
/// Upstream keeps these as mutable class attributes (`Fetcher.configure()`), so
/// one process shares them. This port keeps them in a value that is passed to
/// each fetch, which removes the global state without changing the accepted
/// keywords, their validation, or the values `display_config()` returns.
#[derive(Clone, Debug, PartialEq)]
pub struct ParserConfig {
    pub huge_tree: bool,
    pub keep_comments: bool,
    pub adaptive: Option<bool>,
    /// Python class name of the adaptive storage backend, or `None`.
    pub storage: Option<String>,
    pub storage_args: Option<BTreeMap<String, String>>,
    pub adaptive_domain: String,
}

/// The keywords `ParserConfig::configure` accepts, in upstream order.
pub const PARSER_KEYWORDS: [&str; 6] = [
    "huge_tree",
    "keep_comments",
    "adaptive",
    "storage",
    "storage_args",
    "adaptive_domain",
];

impl Default for ParserConfig {
    fn default() -> Self {
        Self {
            huge_tree: true,
            keep_comments: false,
            adaptive: Some(false),
            storage: Some("SQLiteStorageSystem".into()),
            storage_args: None,
            adaptive_domain: String::new(),
        }
    }
}

/// A rejected `ParserConfig::configure` call. Upstream raises `ValueError` for
/// an unknown keyword and `AttributeError` when nothing is passed; the variants
/// keep both cases distinguishable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParserConfigError {
    UnknownKeyword {
        key: String,
        expected: &'static [&'static str],
    },
    InvalidValue {
        key: String,
        expected: &'static str,
    },
    Empty,
}

impl std::fmt::Display for ParserConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownKeyword { key, expected } => write!(
                f,
                "Unknown parser argument: \"{key}\"; maybe you meant {expected:?}?"
            ),
            Self::InvalidValue { key, expected } => {
                write!(f, "Parser argument \"{key}\" expects {expected}")
            }
            Self::Empty => write!(
                f,
                "You must pass a keyword to configure, current keywords: {PARSER_KEYWORDS:?}?"
            ),
        }
    }
}

impl std::error::Error for ParserConfigError {}

impl ParserConfig {
    /// `BaseFetcher.display_config()`, with the same six keys and values. The
    /// storage class is reported by name because a class object has no Rust
    /// equivalent in a JSON-shaped map.
    pub fn display_config(&self) -> BTreeMap<String, Value> {
        let mut config = BTreeMap::new();
        config.insert("huge_tree".into(), Value::Bool(self.huge_tree));
        config.insert("keep_comments".into(), Value::Bool(self.keep_comments));
        config.insert(
            "adaptive".into(),
            self.adaptive.map_or(Value::Null, Value::Bool),
        );
        config.insert(
            "storage".into(),
            self.storage
                .as_ref()
                .map_or(Value::Null, |name| Value::String(name.clone())),
        );
        config.insert(
            "storage_args".into(),
            self.storage_args.as_ref().map_or(Value::Null, |args| {
                Value::Object(
                    args.iter()
                        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                        .collect(),
                )
            }),
        );
        config.insert(
            "adaptive_domain".into(),
            Value::String(self.adaptive_domain.clone()),
        );
        config
    }

    /// The `selector_config` keyword of a fetch: the parser arguments upstream
    /// hands to the `Selector` behind the returned `Response`.
    pub fn parser_arguments(&self) -> BTreeMap<String, Value> {
        self.display_config()
    }

    /// `BaseFetcher.configure(**kwargs)` for one keyword. The key is trimmed and
    /// lowercased, an unknown key is rejected, and the value must have the type
    /// the keyword accepts.
    pub fn configure(&mut self, key: &str, value: Value) -> Result<(), ParserConfigError> {
        let key = key.trim().to_lowercase();
        match key.as_str() {
            "huge_tree" => self.huge_tree = as_bool(&key, &value)?,
            "keep_comments" => self.keep_comments = as_bool(&key, &value)?,
            "adaptive" => self.adaptive = as_opt_bool(&key, &value)?,
            "storage" => self.storage = as_opt_text(&key, &value)?,
            "storage_args" => self.storage_args = as_storage_args(&key, &value)?,
            "adaptive_domain" => {
                self.adaptive_domain = as_text(&key, &value)?;
            }
            _ => {
                return Err(ParserConfigError::UnknownKeyword {
                    key,
                    expected: &PARSER_KEYWORDS,
                })
            }
        }
        Ok(())
    }

    /// `BaseFetcher.configure(**kwargs)` for a whole keyword mapping. Passing
    /// nothing is an error, as it is upstream.
    pub fn configure_many(
        &mut self,
        kwargs: BTreeMap<String, Value>,
    ) -> Result<(), ParserConfigError> {
        if kwargs.is_empty() {
            return Err(ParserConfigError::Empty);
        }
        for (key, value) in kwargs {
            self.configure(&key, value)?;
        }
        Ok(())
    }

    /// `adaptive_domain or url`: upstream parses the response with the
    /// configured domain when one is set.
    pub fn response_url<'a>(&'a self, url: &'a str) -> &'a str {
        if self.adaptive_domain.is_empty() {
            url
        } else {
            &self.adaptive_domain
        }
    }
}

fn as_bool(key: &str, value: &Value) -> Result<bool, ParserConfigError> {
    value
        .as_bool()
        .ok_or_else(|| ParserConfigError::InvalidValue {
            key: key.into(),
            expected: "a boolean",
        })
}

fn as_opt_bool(key: &str, value: &Value) -> Result<Option<bool>, ParserConfigError> {
    if value.is_null() {
        return Ok(None);
    }
    as_bool(key, value).map(Some)
}

fn as_text(key: &str, value: &Value) -> Result<String, ParserConfigError> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ParserConfigError::InvalidValue {
            key: key.into(),
            expected: "a string",
        })
}

fn as_opt_text(key: &str, value: &Value) -> Result<Option<String>, ParserConfigError> {
    if value.is_null() {
        return Ok(None);
    }
    as_text(key, value).map(Some)
}

fn as_storage_args(
    key: &str,
    value: &Value,
) -> Result<Option<BTreeMap<String, String>>, ParserConfigError> {
    let invalid = || ParserConfigError::InvalidValue {
        key: key.into(),
        expected: "a mapping of strings or null",
    };
    if value.is_null() {
        return Ok(None);
    }
    let object = value.as_object().ok_or_else(invalid)?;
    let mut args = BTreeMap::new();
    for (name, item) in object {
        args.insert(name.clone(), item.as_str().ok_or_else(invalid)?.to_owned());
    }
    Ok(Some(args))
}

/// The deprecation message of the pre-0.2.99 `BaseFetcher.__init__`, which does
/// nothing else. `Fetcher(*args, **kwargs)` upstream therefore only logs this.
pub fn legacy_init_warning(class: &str, args: &[String], kwargs: &[(String, String)]) -> String {
    let mut args_str = args.join(", ");
    if !args_str.is_empty() {
        args_str.push_str(", ");
    }
    let kwargs_str = kwargs
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "This logic is deprecated now, and have no effect; It will be removed with v0.3. \
         Use `{class}.configure({args_str}{kwargs_str})` instead before fetching"
    )
}

/// Session and per-call defaults of the upstream HTTP engines
/// (`FetcherSession.__init__` and `_ConfigurationLogic`).
#[derive(Clone)]
pub struct FetcherConfig {
    /// Browser profile to imitate; upstream defaults to the latest Chrome.
    pub impersonate: Option<String>,
    pub http3: bool,
    pub stealthy_headers: bool,
    pub proxies: BTreeMap<String, String>,
    pub proxy: Option<String>,
    pub proxy_rotator: Option<ProxyRotator>,
    pub proxy_auth: Option<(String, String)>,
    /// `None` means "no timeout" upstream. See the module note for the budget
    /// this port uses instead.
    pub timeout: Option<Duration>,
    pub headers: BTreeMap<String, String>,
    /// Total attempts, as upstream counts them (1 means "send it once").
    pub retries: u32,
    /// Fixed delay between attempts; `None` keeps the client's backoff.
    pub retry_delay: Option<Duration>,
    pub follow_redirects: FollowRedirects,
    /// Redirect limit; upstream documents `-1` as unlimited, which is `None`.
    pub max_redirects: Option<usize>,
    pub verify: bool,
    pub cert: Option<ClientCert>,
    pub selector_config: ParserConfig,
}

impl Default for FetcherConfig {
    fn default() -> Self {
        Self {
            impersonate: Some("chrome".into()),
            http3: false,
            stealthy_headers: true,
            proxies: BTreeMap::new(),
            proxy: None,
            proxy_rotator: None,
            proxy_auth: None,
            timeout: Some(Duration::from_secs(30)),
            headers: BTreeMap::new(),
            retries: 3,
            retry_delay: Some(Duration::from_secs(1)),
            follow_redirects: FollowRedirects::Safe,
            max_redirects: Some(30),
            verify: true,
            cert: None,
            selector_config: ParserConfig::default(),
        }
    }
}

/// Upstream's referer for stealthy requests.
pub const STEALTH_REFERER: &str = "https://www.google.com/";

impl FetcherConfig {
    /// `_merge_request_args`: per-call keywords win over session defaults.
    pub fn merged(&self, args: &RequestArgs) -> Self {
        let mut config = self.clone();
        if let Some(stealthy) = args.stealthy_headers {
            config.stealthy_headers = stealthy;
        }
        if let Some(timeout) = &args.timeout {
            config.timeout = *timeout;
        }
        if let Some(follow) = args.follow_redirects {
            config.follow_redirects = follow;
        }
        if let Some(max) = args.max_redirects {
            config.max_redirects = Some(max);
        }
        if let Some(retries) = args.retries {
            config.retries = retries;
        }
        if let Some(delay) = args.retry_delay {
            config.retry_delay = Some(delay);
        }
        if let Some(http3) = args.http3 {
            config.http3 = http3;
        }
        if let Some(impersonate) = &args.impersonate {
            config.impersonate = impersonate.clone();
        }
        config
    }

    /// Deterministically derive the [`CoherentFingerprintProfile`] matching
    /// this config's `impersonate` profile, or `Ok(None)` when impersonation is
    /// disabled.
    pub fn coherent_profile(&self) -> Result<Option<CoherentFingerprintProfile>, HttpError> {
        self.impersonate
            .as_deref()
            .map(CoherentFingerprintProfile::from_impersonate)
            .transpose()
    }

    /// `_headers_job`: session headers merged with request headers (the request
    /// wins case-insensitively), plus the Google referer when stealth is on.
    pub fn headers_for(
        &self,
        request_headers: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        headers_for_parts(&self.headers, self.stealthy_headers, request_headers)
    }

    /// Map the upstream defaults onto the Rust client.
    pub fn to_http_options(&self) -> Result<HttpOptions, HttpError> {
        if self.cert.is_some() {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "client certificates (cert=) are not supported by this client",
            ));
        }
        if self.proxy_rotator.is_some() && (self.proxy.is_some() || !self.proxies.is_empty()) {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "Cannot use 'proxy_rotator' together with 'proxy' or 'proxies'. \
                 Use either a static proxy or proxy rotation, not both.",
            ));
        }
        if !self.proxies.is_empty() && self.proxy.is_some() {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "Cannot use 'proxies' together with 'proxy'. Use either one of them.",
            ));
        }
        let mut proxies = BTreeMap::new();
        for (scheme, url) in &self.proxies {
            proxies.insert(
                scheme.clone(),
                with_proxy_auth(url, self.proxy_auth.as_ref()),
            );
        }
        let proxy = self
            .proxy
            .as_ref()
            .map(|url| with_proxy_auth(url, self.proxy_auth.as_ref()));
        let (follow_redirects, safe_redirects) = match self.follow_redirects {
            FollowRedirects::Safe => (true, true),
            FollowRedirects::Always => (true, false),
            FollowRedirects::Never => (false, false),
        };
        // Upstream counts total attempts; the client counts extra attempts.
        let retries = self.retries.saturating_sub(1).min(10);
        let timeout = self.timeout.unwrap_or(Duration::from_secs(86_400));
        Ok(HttpOptions {
            impersonate: self.impersonate.clone(),
            stealthy_headers: self.stealthy_headers,
            proxy,
            proxies,
            proxy_rotator: self.proxy_rotator.clone(),
            retries,
            timeout,
            connect_timeout: timeout,
            read_timeout: timeout,
            http3_probe_timeout: Duration::from_secs(2).min(timeout),
            follow_redirects,
            // Upstream sets curl's V3ONLY when http3 is enabled.
            protocol: if self.http3 {
                Protocol::Http3Only
            } else {
                Protocol::Auto
            },
            max_body_bytes: crate::DEFAULT_BODY_LIMIT,
            // Upstream retries every method, not only the idempotent ones.
            retry_non_idempotent: true,
            ca_bundle: None,
            direct: false,
            verify_tls: self.verify,
            cookie_store: false,
            cookie_jar: None,
            safe_redirects,
            max_redirects: self.max_redirects,
            retry_delay: self.retry_delay,
            // Upstream retries transport errors only, never status codes.
            retry_on_status: false,
            // Upstream has no destination policy; servers that are reachable by
            // other machines set it on `HttpOptions` directly (D-014).
            block_internal_destinations: false,
            allowed_internal_hosts: Vec::new(),
            destination_resolver: None,
            dns_over_https: None,
            ip_family: None,
            ip_family_failover: true,
        })
    }
}

fn with_proxy_auth(url: &str, auth: Option<&(String, String)>) -> String {
    let Some((username, credential)) = auth else {
        return url.to_owned();
    };
    if url.contains('@') {
        return url.to_owned();
    }
    let Ok(mut parsed) = url::Url::parse(url) else {
        return url.to_owned();
    };
    let scheme = parsed.scheme().to_owned();
    if !scheme.starts_with("http") && !scheme.starts_with("socks") {
        return url.to_owned();
    }
    let _ = parsed.set_username(username);
    let _ = parsed.set_password(Some(credential));
    parsed.to_string()
}

/// Per-call keywords of `Fetcher.get/post/put/delete` and the session methods.
#[derive(Clone, Debug, Default)]
pub struct RequestArgs {
    /// Query parameters. Lists repeat the key; `None` is sent as `"None"`.
    pub params: Vec<(String, FormValue)>,
    /// Form body (`data=`). Ignored when `json` is set, as upstream does.
    pub data: Option<FormData>,
    /// JSON body (`json=`); sets `Content-Type: application/json`.
    pub json: Option<Value>,
    pub headers: BTreeMap<String, String>,
    pub cookies: Vec<(String, String)>,
    /// `Some(None)` is an explicit `timeout=None` (no timeout upstream).
    pub timeout: Option<Option<Duration>>,
    pub follow_redirects: Option<FollowRedirects>,
    pub max_redirects: Option<usize>,
    pub stealthy_headers: Option<bool>,
    /// `Some(None)` disables impersonation for this call.
    pub impersonate: Option<Option<String>>,
    pub http3: Option<bool>,
    /// Total attempts, as upstream counts them.
    pub retries: Option<u32>,
    pub retry_delay: Option<Duration>,
}

impl RequestArgs {
    pub fn query(pairs: Vec<(String, FormValue)>) -> Self {
        Self {
            params: pairs,
            ..Self::default()
        }
    }

    pub fn form(pairs: Vec<(String, FormValue)>) -> Self {
        Self {
            data: Some(FormData::Map(pairs)),
            ..Self::default()
        }
    }

    pub fn text_body(text: impl Into<String>) -> Self {
        Self {
            data: Some(FormData::Text(text.into())),
            ..Self::default()
        }
    }

    pub fn json_body(value: Value) -> Self {
        Self {
            json: Some(value),
            ..Self::default()
        }
    }

    pub fn no_timeout(mut self) -> Self {
        self.timeout = Some(None);
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    pub fn without_stealthy_headers(mut self) -> Self {
        self.stealthy_headers = Some(false);
        self
    }
}

/// `Fetcher`/`AsyncFetcher`: one client per call, so no state survives between
/// requests and no cookie is carried over.
pub struct Fetcher;

impl Fetcher {
    pub async fn get(url: &str, args: RequestArgs) -> Result<HttpResponse, HttpError> {
        Self::send("GET", url, args, FetcherConfig::default()).await
    }

    pub async fn post(url: &str, args: RequestArgs) -> Result<HttpResponse, HttpError> {
        Self::send("POST", url, args, FetcherConfig::default()).await
    }

    pub async fn put(url: &str, args: RequestArgs) -> Result<HttpResponse, HttpError> {
        Self::send("PUT", url, args, FetcherConfig::default()).await
    }

    pub async fn delete(url: &str, args: RequestArgs) -> Result<HttpResponse, HttpError> {
        Self::send("DELETE", url, args, FetcherConfig::default()).await
    }

    /// The classmethods above with an explicit configuration, used when the
    /// caller keeps `Fetcher.configure()`-style parser arguments itself.
    pub async fn send(
        method: &str,
        url: &str,
        args: RequestArgs,
        config: FetcherConfig,
    ) -> Result<HttpResponse, HttpError> {
        let config = config.merged(&args);
        let client = HttpClient::new(config.to_http_options()?)?;
        dispatch(&client, method, url, &args, &config).await
    }
}

/// `FetcherSession`: one client, one cookie jar and one connection pool for the
/// lifetime of the session.
pub struct FetcherSession {
    config: FetcherConfig,
    client: HttpClient,
}

impl FetcherSession {
    pub fn new(config: FetcherConfig) -> Result<Self, HttpError> {
        let mut options = config.to_http_options()?;
        options.cookie_store = true;
        let client = HttpClient::new(options)?;
        Ok(Self { config, client })
    }

    pub fn config(&self) -> &FetcherConfig {
        &self.config
    }

    /// Underlying [`HttpClient`] used by this session.
    pub fn client(&self) -> &HttpClient {
        &self.client
    }

    /// Attach a shared [`SessionHandoffJar`] so browser-cleared origins replay
    /// their cookies and coherent Chrome fingerprint headers on this session.
    pub fn with_handoff_jar(mut self, jar: SessionHandoffJar) -> Self {
        self.client = self.client.with_handoff_jar(jar);
        self
    }

    /// Return the attached [`SessionHandoffJar`], if any.
    pub fn handoff_jar(&self) -> Option<&SessionHandoffJar> {
        self.client.handoff_jar()
    }

    /// Return the active [`CoherentFingerprintProfile`] for this session.
    pub fn coherent_profile(&self) -> Option<CoherentFingerprintProfile> {
        self.client.coherent_profile()
    }

    pub async fn get(&self, url: &str, args: RequestArgs) -> Result<HttpResponse, HttpError> {
        self.request("GET", url, args).await
    }

    pub async fn post(&self, url: &str, args: RequestArgs) -> Result<HttpResponse, HttpError> {
        self.request("POST", url, args).await
    }

    pub async fn put(&self, url: &str, args: RequestArgs) -> Result<HttpResponse, HttpError> {
        self.request("PUT", url, args).await
    }

    pub async fn delete(&self, url: &str, args: RequestArgs) -> Result<HttpResponse, HttpError> {
        self.request("DELETE", url, args).await
    }

    /// Session requests reuse the client built at construction, so connection
    /// and timeout settings are those of the session; per-call headers, body and
    /// query arguments still apply.
    pub async fn request(
        &self,
        method: &str,
        url: &str,
        args: RequestArgs,
    ) -> Result<HttpResponse, HttpError> {
        let stealthy_headers = args
            .stealthy_headers
            .unwrap_or(self.config.stealthy_headers);
        dispatch_parts(
            &self.client,
            method,
            url,
            &args,
            &self.config.headers,
            stealthy_headers,
        )
        .await
    }
}

fn headers_for_parts(
    session_headers: &BTreeMap<String, String>,
    stealthy_headers: bool,
    request_headers: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut has_referer = false;
    let mut headers: BTreeMap<String, String> = if request_headers.is_empty() {
        let map = session_headers.clone();
        if stealthy_headers {
            has_referer = map.keys().any(|name| name.eq_ignore_ascii_case("referer"));
        }
        map
    } else if session_headers.is_empty() {
        let map = request_headers.clone();
        if stealthy_headers {
            has_referer = map.keys().any(|name| name.eq_ignore_ascii_case("referer"));
        }
        map
    } else {
        let mut map = BTreeMap::new();
        for (name, value) in session_headers {
            if !request_headers
                .keys()
                .any(|other| other.eq_ignore_ascii_case(name))
            {
                if stealthy_headers && !has_referer && name.eq_ignore_ascii_case("referer") {
                    has_referer = true;
                }
                map.insert(name.clone(), value.clone());
            }
        }
        for (name, value) in request_headers {
            if stealthy_headers && !has_referer && name.eq_ignore_ascii_case("referer") {
                has_referer = true;
            }
            map.insert(name.clone(), value.clone());
        }
        map
    };
    if stealthy_headers && !has_referer {
        headers.insert("referer".into(), STEALTH_REFERER.into());
    }
    headers
}

async fn dispatch(
    client: &HttpClient,
    method: &str,
    url: &str,
    args: &RequestArgs,
    config: &FetcherConfig,
) -> Result<HttpResponse, HttpError> {
    dispatch_parts(
        client,
        method,
        url,
        args,
        &config.headers,
        config.stealthy_headers,
    )
    .await
}

async fn dispatch_parts(
    client: &HttpClient,
    method: &str,
    url: &str,
    args: &RequestArgs,
    session_headers: &BTreeMap<String, String>,
    stealthy_headers: bool,
) -> Result<HttpResponse, HttpError> {
    let url = with_params(url, &args.params);
    let mut headers = headers_for_parts(session_headers, stealthy_headers, &args.headers);
    if !args.cookies.is_empty()
        && !headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("cookie"))
    {
        let total_len: usize = args
            .cookies
            .iter()
            .map(|(k, v)| k.len() + 1 + v.len())
            .sum::<usize>()
            + args.cookies.len().saturating_sub(1) * 2;
        let mut cookie = String::with_capacity(total_len);
        for (idx, (name, value)) in args.cookies.iter().enumerate() {
            if idx > 0 {
                cookie.push_str("; ");
            }
            cookie.push_str(name);
            cookie.push('=');
            cookie.push_str(value);
        }
        headers.insert("cookie".into(), cookie);
    }
    let (body, content_type) = build_body(args)?;
    if let Some(content_type) = content_type {
        if !headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("content-type"))
        {
            headers.insert("Content-Type".into(), content_type.to_owned());
        }
    }
    let mut request = HttpRequest::new(method, url);
    request.headers = headers;
    request.body = body;
    client.request(request).await
}

fn build_body(args: &RequestArgs) -> Result<(Option<Vec<u8>>, Option<&'static str>), HttpError> {
    if let Some(json) = &args.json {
        let body = serde_json::to_vec(json).map_err(|_| {
            HttpError::new(ErrorKind::InvalidRequest, "json body is not serialisable")
        })?;
        return Ok((Some(body), Some("application/json")));
    }
    match &args.data {
        Some(FormData::Text(text)) => Ok((Some(text.clone().into_bytes()), None)),
        Some(FormData::Map(pairs)) => Ok((
            Some(encode_form(pairs).into_bytes()),
            Some("application/x-www-form-urlencoded"),
        )),
        None => Ok((None, None)),
    }
}

fn with_params(url: &str, params: &[(String, FormValue)]) -> String {
    if params.is_empty() {
        return url.to_owned();
    }
    let query = encode_form(params);
    if query.is_empty() {
        return url.to_owned();
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}{query}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn form_values_follow_python_urlencode() {
        let pairs = vec![
            ("tags".to_string(), FormValue::from(vec!["a", "b"])),
            ("ids".to_string(), FormValue::from(vec![1i64, 2])),
            ("opt".to_string(), FormValue::None),
            ("a b".to_string(), FormValue::from("x y")),
        ];
        let decoded: Vec<(String, String)> =
            url::form_urlencoded::parse(encode_form(&pairs).as_bytes())
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
        assert_eq!(
            decoded,
            vec![
                ("tags".to_string(), "a".to_string()),
                ("tags".to_string(), "b".to_string()),
                ("ids".to_string(), "1".to_string()),
                ("ids".to_string(), "2".to_string()),
                ("opt".to_string(), "None".to_string()),
                ("a b".to_string(), "x y".to_string()),
            ]
        );
    }

    #[test]
    fn defaults_match_the_upstream_session() {
        let config = FetcherConfig::default();
        assert_eq!(config.impersonate.as_deref(), Some("chrome"));
        assert!(!config.http3);
        assert!(config.stealthy_headers);
        assert_eq!(config.timeout, Some(Duration::from_secs(30)));
        assert_eq!(config.retries, 3);
        assert_eq!(config.retry_delay, Some(Duration::from_secs(1)));
        assert_eq!(config.follow_redirects, FollowRedirects::Safe);
        assert_eq!(config.max_redirects, Some(30));
        assert!(config.verify);
        let options = config.to_http_options().unwrap();
        assert_eq!(options.retries, 2);
        assert_eq!(options.max_redirects, Some(30));
        assert!(options.safe_redirects && options.follow_redirects);
        assert!(!options.retry_on_status);
    }

    #[test]
    fn parser_config_rejects_unknown_and_empty_calls() {
        let mut config = ParserConfig::default();
        let error = config
            .configure("explicitly_not_a_keyword", Value::Bool(true))
            .unwrap_err();
        assert!(matches!(error, ParserConfigError::UnknownKeyword { .. }));
        assert!(matches!(
            config.configure_many(BTreeMap::new()).unwrap_err(),
            ParserConfigError::Empty
        ));
        config
            .configure(" Adaptive_Domain ", Value::String("a.test".into()))
            .unwrap();
        assert_eq!(config.adaptive_domain, "a.test");
        assert_eq!(config.response_url("https://real.test/"), "a.test");
    }

    #[test]
    fn legacy_init_only_warns() {
        let warning = legacy_init_warning(
            "Fetcher",
            &["positional".to_string()],
            &[("adaptive".to_string(), "True".to_string())],
        );
        assert!(warning.contains("deprecated"));
        assert!(warning.contains("Fetcher.configure(positional, adaptive=True)"));
    }

    #[test]
    fn static_and_rotating_proxies_are_exclusive() {
        let config = FetcherConfig {
            proxy: Some("http://127.0.0.1:1".into()),
            proxies: [("http".to_string(), "http://127.0.0.1:2".to_string())]
                .into_iter()
                .collect(),
            ..FetcherConfig::default()
        };
        let error = config.to_http_options().err().expect("must reject");
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
    }
}
