//! HTTP acquisition for RustScrapling. TLS verification remains enabled for every request.
//!
//! `HttpClient` retains connection pools across requests. `HttpOptions` configures the
//! client's network identity and policies; `HttpRequest` carries each request's data.

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use url::Url;
use wreq::header::{HeaderMap, HeaderName, HeaderValue, OrigHeaderMap};
use wreq::redirect::Policy;
use wreq::tls::AlpnProtocol;
use wreq::{Client, IntoEmulation, Method, Proxy};
use wreq_util::{Emulation, Profile};

mod coherence;
mod conformance;
mod decode;
mod doh;
mod error;
mod guard;
mod markdown;
mod metrics;
mod pacer;
mod quic;
mod retry_after;
mod trust;
mod web_bot_auth;

pub mod fetcher;
pub mod proxy_rotation;

pub use coherence::{
    check_header_coherence_zero_alloc, infer_ua_mobile, infer_ua_platform, parse_ua_token_major,
    validate_header_coherence, validate_request_coherence, BrowserFamily, CoherenceMismatch,
    CoherentFingerprintProfile, HandoffCookie, HeaderCoherenceIssue, HeaderCoherenceReport,
    PlatformMetadata, SessionHandoffJar, CHROME_ACCEPT_ENCODING, CHROME_NAVIGATION_ACCEPT,
    CHROME_NAVIGATION_HEADER_ORDER, SESSION_HANDOFF_JAR_SCHEMA_VERSION,
};
pub use conformance::{
    apply_conditional_headers, ensure_accept_encoding, extract_conditional_validators,
    is_h2_forbidden_header_name, is_not_modified, is_supported_accept_encoding,
    is_valid_h2_te_value, parse_cache_control, parse_cache_control_from_pairs,
    parse_content_signal_value, parse_content_signals_from_headers,
    parse_content_signals_from_robots_txt, parse_content_usage_value,
    sanitize_header_map_for_http2, sanitize_headers_for_http2, validate_h2_headers_zero_alloc,
    CacheControlDirectives, ConditionalValidatorStore, ConditionalValidators, ContentSignals,
    H2HeaderViolation, SignalPreference, CONFORMANT_ACCEPT_ENCODING,
};
pub(crate) use decode::header_value_to_string;
pub use decode::{
    charset_from_headers, decode_body, decode_body_cow, decode_body_owned, decode_with_label,
    decode_with_label_cow,
};
pub use doh::DohResolver;
pub use error::{
    is_connection_refused_message, is_tls_cert_verification_error, ErrorKind, HttpError,
};
pub use fetcher::{
    encode_form, Fetcher, FetcherConfig, FetcherSession, FollowRedirects, FormData, FormValue,
    ParserConfig, RequestArgs,
};
pub use guard::{normalize_host, DestinationResolver, Resolving, SystemResolver};
pub use markdown::{
    detect_alternate_markdown_href, detect_alternate_markdown_url, detect_native_markdown_source,
    fetch_llms_txt, has_markdown_content_type, is_etag_stripped_by_edge, is_markdown_content_type,
    is_usable_llms_txt, llms_txt_candidates, llms_txt_source_for_url, parse_agent_markdown,
    AgentMarkdownDocument, NativeMarkdownSource, MARKDOWN_ACCEPT_HEADER,
};
pub use metrics::{TRACE_ENV, TRACE_HEADERS_ENV, TRACE_PROBE_ENV};
pub use pacer::{
    builtin_api_pacing_profile, HostPacer, HostPacerConfig, HostPacerSnapshot, HostPermit,
    TryAcquireOutcome, ARXIV_API_INTERVAL, CROSSREF_POLITE_INTERVAL, GITHUB_API_INTERVAL,
    OPENALEX_FREE_INTERVAL, WIKIPEDIA_API_INTERVAL, WIKIPEDIA_COMPLIANT_USER_AGENT,
};
pub use proxy_rotation::{cyclic_rotation, is_proxy_error, PROXY_ERROR_INDICATORS};
pub use retry_after::{
    now_unix_secs, parse_http_date_unix, parse_retry_after, parse_retry_after_bytes,
    parse_retry_after_from_headers, parse_retry_after_from_pairs, parse_retry_after_value,
    RetryAfterValue, RetryBackoffPolicy,
};
pub use trust::default_store as default_tls_cert_store;
pub use web_bot_auth::{
    encode_base64_standard, format_signature_agent, validate_signature_agent,
    validate_signature_agent_url, SignedWebBotAuthHeaders, WebBotAuthError, WebBotAuthParams,
    DEFAULT_SIGNATURE_LABEL, WEB_BOT_AUTH_ALG, WEB_BOT_AUTH_TAG,
};

pub const DEFAULT_BODY_LIMIT: usize = 32 * 1024 * 1024;

/// Explicit protocol policy. `Http3Preferred` may use a verified HTTP/2 or HTTP/1.1
/// connection when the separate QUIC transport is not available.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    #[default]
    Auto,
    Http1,
    Http2,
    Http3Preferred,
    /// Require a verified QUIC connection. Never silently use TCP fallback.
    /// Useful for protocol tests and callers that demand HTTP/3.
    Http3Only,
}

/// Network IP address family for dual-stack resolution and failover (Issue #135).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpFamily {
    Ipv4,
    Ipv6,
}

impl IpFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ipv4 => "ipv4",
            Self::Ipv6 => "ipv6",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ipv4" | "v4" | "4" => Some(Self::Ipv4),
            "ipv6" | "v6" | "6" => Some(Self::Ipv6),
            _ => None,
        }
    }

    pub fn from_ip(ip: std::net::IpAddr) -> Self {
        match ip {
            std::net::IpAddr::V4(_) => Self::Ipv4,
            std::net::IpAddr::V6(_) => Self::Ipv6,
        }
    }

    pub fn alternate(self) -> Self {
        match self {
            Self::Ipv4 => Self::Ipv6,
            Self::Ipv6 => Self::Ipv4,
        }
    }

    pub fn matches_ip(self, ip: std::net::IpAddr) -> bool {
        matches!(
            (self, ip),
            (Self::Ipv4, std::net::IpAddr::V4(_)) | (Self::Ipv6, std::net::IpAddr::V6(_))
        )
    }
}

impl fmt::Display for IpFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Deterministic round-robin proxy selection shared across clones of a client.
#[derive(Clone)]
pub struct ProxyRotator {
    urls: Arc<Vec<String>>,
    cursor: Arc<AtomicUsize>,
}

impl ProxyRotator {
    pub fn new(urls: Vec<String>) -> Result<Self, HttpError> {
        if urls.is_empty() {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "proxy list is empty",
            ));
        }
        for url in &urls {
            validate_proxy_url(url)?;
        }
        Ok(Self {
            urls: Arc::new(urls),
            cursor: Arc::new(AtomicUsize::new(0)),
        })
    }

    pub fn next_index(&self) -> usize {
        self.cursor.fetch_add(1, Ordering::Relaxed) % self.urls.len()
    }

    pub fn len(&self) -> usize {
        self.urls.len()
    }
    pub fn is_empty(&self) -> bool {
        self.urls.is_empty()
    }
    fn urls(&self) -> &[String] {
        &self.urls
    }
}

/// Cookie jar shared by HTTP clients of one session.
pub use wreq::cookie::Jar as CookieJar;

#[derive(Clone)]
pub struct HttpOptions {
    pub impersonate: Option<String>,
    pub stealthy_headers: bool,
    pub proxy: Option<String>,
    /// Scheme-specific proxies; keys `http` and `https` only.
    pub proxies: BTreeMap<String, String>,
    pub proxy_rotator: Option<ProxyRotator>,
    pub retries: u32,
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    /// Maximum time spent attempting UDP/QUIC before falling back to wreq.
    pub http3_probe_timeout: Duration,
    pub follow_redirects: bool,
    pub protocol: Protocol,
    pub max_body_bytes: usize,
    pub retry_non_idempotent: bool,
    /// PEM CA bundle: system CA trust is used when unset (also respects SSL_CERT_FILE).
    pub ca_bundle: Option<PathBuf>,
    /// Disable all proxies, including those from the environment.
    pub direct: bool,
    /// Verify TLS certificates (upstream `verify`). Disabling it is an
    /// explicit, dangerous opt-in; it is never the default.
    pub verify_tls: bool,
    /// Keep cookies between requests of this client (HTTP sessions).
    pub cookie_store: bool,
    /// Shared cookie jar; lets several clients (e.g. one per request
    /// configuration) keep one HTTP session's cookies.
    pub cookie_jar: Option<Arc<CookieJar>>,
    /// Follow redirects only to public addresses (upstream / curl
    /// `follow_redirects="safe"`): every redirect target host is resolved
    /// and loopback, private, link-local, CGNAT, unspecified, multicast and
    /// unique-local addresses are rejected.
    pub safe_redirects: bool,
    /// Redirect limit when following; `None` means the safety cap of 100.
    pub max_redirects: Option<usize>,
    /// Fixed delay between attempts (upstream `retry_delay`); `None` keeps
    /// the exponential backoff.
    pub retry_delay: Option<Duration>,
    /// Retry 408/429/5xx responses. Upstream only retries transport errors.
    pub retry_on_status: bool,
    /// Refuse destinations that are, or resolve to, a loopback, private,
    /// link-local, CGNAT, documentation or otherwise internal address. The
    /// check covers the first request and every redirect hop, and the checked
    /// addresses become the ones the connection uses, so a name that answers
    /// differently on a second lookup (DNS rebinding) cannot be checked as
    /// public and dialled as internal (D-014, D-023). `false` is the upstream
    /// default; servers reachable by other machines turn it on. A proxy is
    /// refused while this is set: the proxy would resolve the destination
    /// itself, so the checked addresses would not be the dialled ones
    /// (D-024).
    pub block_internal_destinations: bool,
    /// Host names (exact, case-insensitive) exempt from the internal-address
    /// verdict above. They are still resolved once and pinned, so their
    /// addresses cannot change between the check and the connection.
    pub allowed_internal_hosts: Vec<String>,
    /// Resolver used by the destination guard. `None` uses the system
    /// resolver; tests inject a resolver that rebinds to reproduce DNS
    /// rebinding deterministically.
    pub destination_resolver: Option<Arc<dyn DestinationResolver>>,
    /// RFC 8484 DNS-over-HTTPS endpoint, e.g.
    /// `https://cloudflare-dns.com/dns-query`. When set, every name the client
    /// resolves goes through this endpoint and a failed lookup is a typed
    /// error, never a system-DNS fallback. The endpoint's own host is
    /// bootstrapped by the system resolver once, as browsers do. Cannot be
    /// combined with `destination_resolver`.
    pub dns_over_https: Option<String>,
    /// Pin connections to a specific IP address family (IPv4 or IPv6).
    /// `None` uses the resolver's natural dual-stack order.
    pub ip_family: Option<IpFamily>,
    /// Automatically retry once on the alternate IP family (IPv4 <-> IPv6)
    /// when a direct request encounters a WAF/IP-reputation block (403/429)
    /// and the target host resolves to both A and AAAA records (Issue #135).
    pub ip_family_failover: bool,
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            impersonate: Some("chrome".into()),
            stealthy_headers: true,
            proxy: None,
            proxies: BTreeMap::new(),
            proxy_rotator: None,
            retries: 2,
            timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(20),
            http3_probe_timeout: Duration::from_secs(2),
            follow_redirects: true,
            protocol: Protocol::Auto,
            max_body_bytes: DEFAULT_BODY_LIMIT,
            retry_non_idempotent: false,
            ca_bundle: None,
            direct: false,
            verify_tls: true,
            cookie_store: false,
            cookie_jar: None,
            safe_redirects: false,
            max_redirects: Some(10),
            retry_delay: None,
            retry_on_status: true,
            block_internal_destinations: false,
            allowed_internal_hosts: Vec::new(),
            destination_resolver: None,
            dns_over_https: None,
            ip_family: None,
            ip_family_failover: true,
        }
    }
}

/// The IPv4 address carried by two halves of an IPv6 address.
fn embedded_ipv4(high: u16, low: u16) -> std::net::IpAddr {
    std::net::IpAddr::V4(std::net::Ipv4Addr::new(
        (high >> 8) as u8,
        high as u8,
        (low >> 8) as u8,
        low as u8,
    ))
}

/// Classify an address as internal/private/reserved and return the matched
/// category and CIDR range, or `None` for a public address.
///
/// Covers loopback, private, link-local, CGNAT, unspecified, multicast,
/// broadcast, documentation, reserved and benchmarking (`198.18.0.0/15`)
/// IPv4 ranges, and on the IPv6 side the IPv4-mapped, IPv4-compatible
/// (`::/96`), NAT64 (`64:ff9b::/96`), 6to4 (`2002::/16`), unique-local,
/// link-local, site-local, documentation (`2001:db8::/32`) and multicast
/// ranges (D-024). Embedded IPv4 addresses are checked recursively.
pub fn internal_address_category(address: std::net::IpAddr) -> Option<&'static str> {
    match address {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, ..] = v4.octets();
            if v4.is_unspecified() || a == 0 {
                Some("unspecified 0.0.0.0/8")
            } else if v4.is_loopback() {
                Some("loopback 127.0.0.0/8")
            } else if v4.is_private() {
                match a {
                    10 => Some("private 10.0.0.0/8"),
                    172 => Some("private 172.16.0.0/12"),
                    192 => Some("private 192.168.0.0/16"),
                    _ => Some("private"),
                }
            } else if v4.is_link_local() {
                Some("link-local 169.254.0.0/16")
            } else if a == 100 && (64..=127).contains(&b) {
                Some("CGNAT 100.64.0.0/10")
            } else if a == 192 && b == 0 && c == 0 {
                Some("IETF protocol assignments 192.0.0.0/24")
            } else if v4.is_documentation() {
                match a {
                    192 => Some("documentation 192.0.2.0/24"),
                    198 => Some("documentation 198.51.100.0/24"),
                    203 => Some("documentation 203.0.113.0/24"),
                    _ => Some("documentation"),
                }
            } else if a == 198 && (b == 18 || b == 19) {
                // RFC 2544 benchmarking; never a real destination (also used
                // by TUN/fake-IP proxies).
                Some("benchmarking 198.18.0.0/15")
            } else if v4.is_broadcast() {
                Some("broadcast 255.255.255.255/32")
            } else if v4.is_multicast() {
                Some("multicast 224.0.0.0/4")
            } else if a >= 240 {
                Some("reserved 240.0.0.0/4")
            } else {
                None
            }
        }
        std::net::IpAddr::V6(v6) => {
            let segments = v6.segments();
            // D-042: reject the entire IPv4-mapped IPv6 range (`::ffff:0:0/96`)
            // so IPv6 resolution or failover can never smuggle IPv4 destinations.
            if v6.to_ipv4_mapped().is_some() {
                return Some("IPv4-mapped IPv6 ::ffff:0:0/96");
            }
            if v6.is_unspecified() {
                return Some("unspecified ::/128");
            }
            if v6.is_loopback() {
                return Some("loopback ::1/128");
            }
            // `::/96` is the deprecated IPv4-compatible space. Nothing in it
            // is a public destination.
            if segments[..6].iter().all(|segment| *segment == 0) {
                return Some("IPv4-compatible ::/96");
            }
            // NAT64 (`64:ff9b::/96`) and 6to4 (`2002::/16`) carry an IPv4
            // address that a gateway would dial on the caller's behalf.
            if segments[0] == 0x0064
                && segments[1] == 0xff9b
                && segments[2..6].iter().all(|segment| *segment == 0)
                && internal_address_category(embedded_ipv4(segments[6], segments[7])).is_some()
            {
                return Some("NAT64 64:ff9b::/96");
            }
            if segments[0] == 0x2002
                && internal_address_category(embedded_ipv4(segments[1], segments[2])).is_some()
            {
                return Some("6to4 2002::/16");
            }
            let first = segments[0];
            if v6.is_multicast() {
                Some("multicast ff00::/8")
            } else if (first & 0xfe00) == 0xfc00 {
                Some("unique-local fc00::/7")
            } else if (first & 0xffc0) == 0xfe80 {
                Some("link-local fe80::/10")
            } else if (first & 0xffc0) == 0xfec0 {
                // Deprecated site-local `fec0::/10`.
                Some("site-local fec0::/10")
            } else if first == 0x2001 && segments[1] == 0x0db8 {
                // Documentation `2001:db8::/32`, the IPv6 counterpart of
                // `is_documentation` on the IPv4 side.
                Some("documentation 2001:db8::/32")
            } else {
                None
            }
        }
    }
}

/// Redirect target addresses that `safe_redirects` refuses.
pub fn is_internal_address(address: std::net::IpAddr) -> bool {
    internal_address_category(address).is_some()
}

/// Hostnames that are unambiguously internal/reserved by name alone, even when
/// DNS resolution is delegated to a proxy.
///
/// Matches are case-insensitive after normalizing (stripping whitespace,
/// IPv6 brackets, and trailing `.`).
pub fn internal_hostname_category(host: &str) -> Option<&'static str> {
    let normalized = guard::normalize_host(host);
    if normalized == "localhost" || normalized.ends_with(".localhost") {
        Some("localhost (RFC 6761)")
    } else if normalized == "internal" || normalized.ends_with(".internal") {
        Some("reserved internal domain (*.internal)")
    } else if normalized == "local" || normalized.ends_with(".local") {
        Some("mDNS local domain (*.local, RFC 6762)")
    } else if normalized == "home.arpa" || normalized.ends_with(".home.arpa") {
        Some("residential home network (*.home.arpa, RFC 8375)")
    } else {
        None
    }
}

/// Whether two HTTP(S) URLs share the exact same origin (scheme, normalized
/// host, and effective port). Returns `false` for non-HTTP(S) schemes or
/// hostless URLs.
pub fn is_same_origin(a: &Url, b: &Url) -> bool {
    if !matches!(a.scheme(), "http" | "https") || a.scheme() != b.scheme() {
        return false;
    }
    let (Some(host_a), Some(host_b)) = (a.host_str(), b.host_str()) else {
        return false;
    };
    a.port_or_known_default() == b.port_or_known_default()
        && guard::normalize_host(host_a) == guard::normalize_host(host_b)
}

/// Strip credential-bearing headers (`Authorization`, `Proxy-Authorization`,
/// `Cookie`) when a redirect crosses origins.
pub fn strip_cross_origin_headers(headers: &mut BTreeMap<String, String>) {
    headers.retain(|name, _| {
        !name.eq_ignore_ascii_case("authorization")
            && !name.eq_ignore_ascii_case("proxy-authorization")
            && !name.eq_ignore_ascii_case("cookie")
    });
}

#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self::new("GET", url)
    }
    pub fn new(method: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: BTreeMap::new(),
            body: None,
        }
    }

    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    pub fn body(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.body = Some(bytes.into());
        self
    }

    /// Advertise `text/markdown` ahead of `text/html` via the HTTP `Accept`
    /// header (Rung -1 content negotiation, Issue #298) unless an explicit
    /// `Accept` header is already present.
    pub fn prefer_markdown(mut self) -> Self {
        if !self
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("accept"))
        {
            self.headers.insert(
                "Accept".to_owned(),
                markdown::MARKDOWN_ACCEPT_HEADER.to_owned(),
            );
        }
        self
    }

    /// Set `If-None-Match` conditional header (RFC 9110 §13.1.2).
    pub fn with_if_none_match(mut self, etag: impl Into<String>) -> Self {
        self.headers.insert("If-None-Match".to_owned(), etag.into());
        self
    }

    /// Set `If-Modified-Since` conditional header (RFC 9110 §13.1.3).
    pub fn with_if_modified_since(mut self, http_date: impl Into<String>) -> Self {
        self.headers
            .insert("If-Modified-Since".to_owned(), http_date.into());
        self
    }

    /// Attach `If-None-Match` / `If-Modified-Since` headers from prior response
    /// validators when the request method is `GET` or `HEAD`.
    pub fn with_conditional_validators(mut self, validators: &ConditionalValidators) -> Self {
        conformance::apply_conditional_headers(&mut self, validators);
        self
    }

    /// Ensure `Accept-Encoding` advertises the decoders supported by this crate.
    pub fn ensure_accept_encoding(mut self) -> Self {
        conformance::ensure_accept_encoding(&mut self.headers);
        self
    }

    /// Strip HTTP/1.1 connection-specific headers prohibited in HTTP/2.
    pub fn sanitize_for_http2(mut self) -> Self {
        conformance::sanitize_headers_for_http2(&mut self.headers);
        self
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HttpResponse {
    pub status: u16,
    pub final_url: String,
    /// Header pairs retain duplicate names (including Set-Cookie).
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Actual negotiated protocol, e.g. `HTTP/1.1` or `HTTP/2.0`.
    pub http_version: String,
    pub attempts: u32,
    /// True only when a genuine HTTP/3 connection was attempted.
    pub http3_attempted: bool,
    /// IP address family used for the final response, when known (Issue #135).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_family: Option<IpFamily>,
    /// True when the response succeeded after automatic IPv4 <-> IPv6 failover (Issue #135).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ip_family_failed_over: bool,
}

impl HttpResponse {
    pub fn status_error_kind(&self) -> Option<ErrorKind> {
        match self.status {
            403 | 429 => Some(ErrorKind::Blocked),
            400..=599 => Some(ErrorKind::HttpStatus),
            _ => None,
        }
    }

    pub fn require_success(&self) -> Result<(), HttpError> {
        if let Some(kind) = self.status_error_kind() {
            Err(HttpError {
                kind,
                status: Some(self.status),
                message: format!("HTTP {}", self.status),
            })
        } else {
            Ok(())
        }
    }

    /// Parse the `Retry-After` header (delta-seconds or RFC 7231 HTTP-date)
    /// relative to the current UTC time.
    pub fn retry_after(&self) -> Option<Duration> {
        retry_after::parse_retry_after_from_pairs(&self.headers, retry_after::now_unix_secs())
    }

    /// Parse RFC 9111 `Cache-Control` directives from response headers.
    pub fn cache_control(&self) -> CacheControlDirectives {
        conformance::parse_cache_control_from_pairs(&self.headers)
    }

    /// Extract `ETag`, `Last-Modified`, and `Cache-Control` validators for
    /// future conditional revalidation (`If-None-Match` / `If-Modified-Since`).
    pub fn conditional_validators(&self) -> ConditionalValidators {
        conformance::extract_conditional_validators(&self.headers)
    }

    /// Returns `true` when the server answered `304 Not Modified`.
    pub fn is_not_modified(&self) -> bool {
        conformance::is_not_modified(self.status)
    }

    /// Parse Cloudflare `Content-Signal` and IETF AIPREF `Content-Usage`
    /// directives from response headers (zero allocations).
    pub fn content_signals(&self) -> ContentSignals {
        conformance::parse_content_signals_from_headers(&self.headers)
    }

    /// Returns `true` when `Content-Type: text/markdown` was delivered without
    /// `ETag` or `Last-Modified` validators (edge conversion stripped them).
    pub fn etag_stripped_by_edge(&self) -> bool {
        markdown::is_etag_stripped_by_edge(&self.headers)
    }
}

/// Reuses pooled HTTP/1.1 and HTTP/2 connections. Proxy rotation selects one pool
/// for each attempt, including retries; HTTP/3 is never falsely reported as negotiated.
#[derive(Clone)]
pub struct HttpClient {
    options: HttpOptions,
    clients: Arc<Vec<Client>>,
    /// Addresses that passed the destination check, and the resolver every
    /// client of this instance uses (D-023).
    pins: guard::DestinationPins,
    /// The resolver the destination check and the pin fallback both use.
    resolver: Arc<dyn DestinationResolver>,
    /// Opt-in per-request tracing (`RUSTSCRAPLING_HTTP_TRACE`). `None` adds no
    /// work to the request path.
    trace: Option<metrics::Tracer>,
    /// When true, leave HTTP 429/503 retries to the caller (`rustscrapling-fetch`)
    /// so it can honor `Retry-After`, WAF classification, and AIMD backoff.
    suppress_rate_limit_retries: bool,
    /// Optional explicit TLS ↔ Chrome coherent fingerprint profile bound to this client.
    coherent_profile: Option<Arc<CoherentFingerprintProfile>>,
    /// Optional bounded browser-to-HTTP session handoff jar shared across clones.
    handoff_jar: Option<SessionHandoffJar>,
    /// Optional sharded per-host AIMD concurrency and polite pacing controller.
    host_pacer: Option<Arc<HostPacer>>,
    /// Policy for jittered exponential backoff and `Retry-After` clamping.
    backoff_policy: RetryBackoffPolicy,
    /// Optional bounded store of conditional validators (`ETag` / `Last-Modified`).
    validator_store: Option<Arc<ConditionalValidatorStore>>,
}

/// The production resolver, used when neither a DoH endpoint nor a test
/// resolver is configured.
const SYSTEM_RESOLVER: SystemResolver = SystemResolver;

impl HttpClient {
    pub fn new(options: HttpOptions) -> Result<Self, HttpError> {
        if options.retries > 10 {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "retries must be 0..=10",
            ));
        }
        if options.timeout.is_zero()
            || options.connect_timeout.is_zero()
            || options.read_timeout.is_zero()
            || options.http3_probe_timeout.is_zero()
        {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "timeouts must be positive",
            ));
        }
        if options.max_body_bytes == 0 {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "body limit must be positive",
            ));
        }
        if options.direct
            && (options.proxy.is_some()
                || !options.proxies.is_empty()
                || options.proxy_rotator.is_some())
        {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "direct and explicit proxy settings conflict",
            ));
        }
        if options.proxy.is_some()
            && (!options.proxies.is_empty() || options.proxy_rotator.is_some())
            || !options.proxies.is_empty() && options.proxy_rotator.is_some()
        {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "choose one explicit proxy mechanism",
            ));
        }
        for key in options.proxies.keys() {
            if key != "http" && key != "https" {
                return Err(HttpError::new(
                    ErrorKind::InvalidRequest,
                    "proxy map keys must be http or https",
                ));
            }
        }
        // Proxy schemes resolve the destination at the proxy (http/https and
        // socks5h; socks5 resolves locally), so the addresses the guard
        // checked would not be the ones dialled. Refuse the combination
        // instead of claiming a guarantee that does not hold (D-024).
        if options.block_internal_destinations
            && (options.proxy.is_some()
                || !options.proxies.is_empty()
                || options.proxy_rotator.is_some())
        {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "a proxy cannot be combined with block_internal_destinations: \
                 the proxy would resolve the destination instead of the checked addresses",
            ));
        }
        if options.destination_resolver.is_some() && options.dns_over_https.is_some() {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                "choose one resolver: destination_resolver or dns_over_https",
            ));
        }
        let resolver: Arc<dyn DestinationResolver> =
            match (&options.destination_resolver, &options.dns_over_https) {
                (Some(resolver), _) => Arc::clone(resolver),
                (None, Some(endpoint)) => Arc::new(doh::DohResolver::with_timeouts(
                    endpoint,
                    options.connect_timeout,
                    options.timeout,
                )?),
                (None, None) => Arc::new(SYSTEM_RESOLVER),
            };

        let proxy_urls = options.proxy_rotator.as_ref().map(|r| r.urls().to_vec());
        let urls: Vec<Option<&str>> = match &proxy_urls {
            Some(urls) => urls.iter().map(|s| Some(s.as_str())).collect(),
            None => vec![options.proxy.as_deref()],
        };
        let mut clients = Vec::with_capacity(urls.len());
        let env_ca_bundle = std::env::var_os("SSL_CERT_FILE").map(PathBuf::from);
        let limit = options.max_redirects.unwrap_or(100).min(100);
        let trace = metrics::Tracer::from_env();
        let mut pins = guard::DestinationPins::default();
        // A test resolver is only consulted by `check_hop`, as before; DoH is
        // also the fallback for names the connector dials without a pin.
        if options.dns_over_https.is_some() {
            pins.set_resolver(Arc::clone(&resolver));
        }
        if let Some(trace) = trace.clone() {
            pins.set_tracer(trace);
        }
        // Redirect hops are walked by `request` whenever a hop needs the
        // destination check; otherwise the transport follows them itself.
        // A DoH endpoint or pinned IP family turns every hop into a checked hop.
        let guarded = options.safe_redirects
            || options.block_internal_destinations
            || options.dns_over_https.is_some()
            || options.ip_family.is_some();
        for url in urls {
            let mut builder = Client::builder()
                .timeout(options.timeout)
                .connect_timeout(options.connect_timeout)
                .read_timeout(options.read_timeout)
                // Every connection of this client resolves through the pin
                // map, so the addresses that passed the destination check are
                // the addresses that are dialled (D-023).
                .dns_resolver(pins.clone())
                .redirect(if options.follow_redirects && !guarded {
                    // Redirect targets are not trusted merely because the
                    // original request URL was validated. In particular, do
                    // not follow a Location containing embedded credentials.
                    // Retain wreq's existing ten-hop loop protection.
                    Policy::custom(move |attempt| {
                        let allowed = Url::parse(&attempt.uri.to_string()).is_ok_and(|url| {
                            matches!(url.scheme(), "http" | "https")
                                && url.username().is_empty()
                                && url.password().is_none()
                        });
                        if allowed {
                            Policy::limited(limit).redirect(attempt)
                        } else {
                            attempt.stop()
                        }
                    })
                } else {
                    Policy::none()
                });

            if let Some(profile) = &options.impersonate {
                builder = builder.emulation(emulation(
                    profile,
                    options.stealthy_headers,
                    options.protocol,
                )?);
            }
            if let Some(bundle) = options.ca_bundle.as_ref().or(env_ca_bundle.as_ref()) {
                let pem = std::fs::read(bundle)
                    .map_err(|_| HttpError::new(ErrorKind::Tls, "could not read CA bundle"))?;
                let store = trust::platform_roots()
                    .add_stack_pem_certs(&pem)
                    .build()
                    .map_err(|_| HttpError::new(ErrorKind::Tls, "invalid CA bundle"))?;
                builder = builder.tls_cert_store(store);
            } else if let Some(store) = trust::default_store()? {
                builder = builder.tls_cert_store(store);
            }
            if !options.verify_tls {
                builder = builder.tls_cert_verification(false);
            }
            if let Some(jar) = &options.cookie_jar {
                builder = builder.cookie_provider(Arc::clone(jar));
            } else if options.cookie_store {
                builder = builder.cookie_store(true);
            }
            if options.direct {
                builder = builder.no_proxy();
            } else if let Some(url) = url {
                builder = builder.proxy(proxy_from_url(url, ProxyScope::All)?);
            } else if !options.proxies.is_empty() {
                for (scheme, url) in &options.proxies {
                    let scope = if scheme == "http" {
                        ProxyScope::Http
                    } else {
                        ProxyScope::Https
                    };
                    builder = builder.proxy(proxy_from_url(url, scope)?);
                }
            }
            if options.protocol == Protocol::Http1 {
                builder = builder.http1_only();
            }
            if options.protocol == Protocol::Http2 {
                builder = builder.http2_only();
            }
            clients.push(builder.build().map_err(HttpError::from_wreq)?);
        }
        Ok(Self {
            options,
            clients: Arc::new(clients),
            pins,
            resolver,
            trace,
            suppress_rate_limit_retries: false,
            coherent_profile: None,
            handoff_jar: None,
            host_pacer: None,
            backoff_policy: RetryBackoffPolicy::default(),
            validator_store: None,
        })
    }

    /// Return the active [`CoherentFingerprintProfile`] for this client: either
    /// the explicitly bound profile (via [`Self::with_coherent_profile`]) or
    /// the profile deterministically derived from `options.impersonate`.
    pub fn coherent_profile(&self) -> Option<CoherentFingerprintProfile> {
        if let Some(ref profile) = self.coherent_profile {
            return Some((**profile).clone());
        }
        self.options
            .impersonate
            .as_deref()
            .and_then(|name| CoherentFingerprintProfile::from_impersonate(name).ok())
    }

    /// Build a sibling client whose TLS/HTTP2 impersonation profile and
    /// coherent header identity are locked to `profile`.
    pub fn with_coherent_profile(
        &self,
        profile: CoherentFingerprintProfile,
    ) -> Result<Self, HttpError> {
        let mut options = self.options.clone();
        options.impersonate = Some(profile.impersonate_profile.clone());
        let mut client = Self::new(options)?;
        client.suppress_rate_limit_retries = self.suppress_rate_limit_retries;
        client.coherent_profile = Some(Arc::new(profile));
        client.handoff_jar = self.handoff_jar.clone();
        client.host_pacer = self.host_pacer.clone();
        client.backoff_policy = self.backoff_policy;
        client.validator_store = self.validator_store.clone();
        Ok(client)
    }

    /// Clone this client (reusing its connection pools) with a shared per-host
    /// AIMD [`HostPacer`] attached.
    pub fn with_host_pacer(&self, pacer: Arc<HostPacer>) -> Self {
        let mut cloned = self.clone();
        cloned.host_pacer = Some(pacer);
        cloned
    }

    /// Return the attached per-host [`HostPacer`], if any.
    pub fn host_pacer(&self) -> Option<&Arc<HostPacer>> {
        self.host_pacer.as_ref()
    }

    /// Clone this client with a custom [`RetryBackoffPolicy`] for jittered
    /// exponential backoff and `Retry-After` clamping.
    pub fn with_backoff_policy(&self, policy: RetryBackoffPolicy) -> Self {
        let mut cloned = self.clone();
        cloned.backoff_policy = policy;
        cloned
    }

    /// Clone this client with a shared [`ConditionalValidatorStore`] that
    /// automatically attaches `If-None-Match` / `If-Modified-Since` on repeat
    /// `GET`/`HEAD` requests.
    pub fn with_conditional_validator_store(&self, store: Arc<ConditionalValidatorStore>) -> Self {
        let mut cloned = self.clone();
        cloned.validator_store = Some(store);
        cloned
    }

    /// Clone this client (reusing its connection pools) with a shared
    /// [`SessionHandoffJar`] attached so pages 2..N on browser-cleared origins
    /// automatically replay browser-earned cookies and coherent headers.
    pub fn with_handoff_jar(&self, jar: SessionHandoffJar) -> Self {
        let mut cloned = self.clone();
        cloned.handoff_jar = Some(jar);
        cloned
    }

    /// Return the attached [`SessionHandoffJar`], if any.
    pub fn handoff_jar(&self) -> Option<&SessionHandoffJar> {
        self.handoff_jar.as_ref()
    }

    /// Zero-allocation pre-flight check verifying that `request` headers are
    /// coherent with this client's TLS impersonation profile.
    pub fn validate_coherence(&self, request: &HttpRequest) -> Result<(), CoherenceMismatch> {
        if let Some(ref profile) = self.coherent_profile {
            return profile.check_request_zero_alloc(request);
        }
        if let Some(name) = self.options.impersonate.as_deref() {
            if let Ok(profile) = CoherentFingerprintProfile::from_impersonate_arc(name) {
                return profile.check_request_zero_alloc(request);
            }
        }
        check_header_coherence_zero_alloc(
            request
                .headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str())),
            None,
            None,
        )
    }

    /// Explicitly execute `request` with any matching [`SessionHandoffJar`]
    /// cookies and coherent profile headers applied.
    pub async fn request_with_handoff(
        &self,
        request: HttpRequest,
    ) -> Result<HttpResponse, HttpError> {
        self.request(request).await
    }

    fn prepare_request_for_send(&self, mut request: HttpRequest) -> Result<HttpRequest, HttpError> {
        let mut handoff_applied = false;
        if let Some(ref jar) = self.handoff_jar {
            if let Ok(parsed) = Url::parse(&request.url) {
                let now_unix = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                handoff_applied =
                    jar.apply_to_request_with_url(&mut request, &parsed, Instant::now(), now_unix)?;
            }
        }
        if !handoff_applied {
            if let Some(ref profile) = self.coherent_profile {
                profile.for_each_identity_header(|name, value| {
                    if !request.headers.keys().any(|k| k.eq_ignore_ascii_case(name)) {
                        request.headers.insert(name.to_owned(), value.to_owned());
                    }
                });
            }
        }
        if let Some(ref store) = self.validator_store {
            store.apply_to_request(&mut request);
        }
        Ok(request)
    }

    /// Clone this client with 429/503 status retries suppressed while preserving
    /// connection pools and transport retries.
    pub fn without_rate_limit_retries(&self) -> Self {
        let mut cloned = self.clone();
        cloned.suppress_rate_limit_retries = true;
        cloned
    }

    fn is_retryable_status(&self, status: u16) -> bool {
        if self.suppress_rate_limit_retries {
            matches!(status, 408 | 500 | 502 | 504)
        } else {
            matches!(status, 408 | 429 | 500 | 502 | 503 | 504)
        }
    }

    /// Options this client was constructed with.
    pub fn options(&self) -> &HttpOptions {
        &self.options
    }

    /// Build a sibling client sharing this client's options (TLS, timeout,
    /// destination policy, cookie jar) routed through an explicit `proxy`.
    /// Refuses when `block_internal_destinations` or `direct` forbids proxies.
    pub fn with_proxy(&self, proxy: impl Into<String>) -> Result<Self, HttpError> {
        let mut options = self.options.clone();
        options.proxy = Some(proxy.into());
        options.proxy_rotator = None;
        options.proxies.clear();
        Self::new(options)
    }

    /// Build a sibling client sharing this client's options, resolver, and
    /// cookie jar, pinned to `family` (IPv4 or IPv6) with its own connection
    /// pool so connections never cross-contaminate across IP families (Issue #135).
    pub fn with_ip_family(&self, family: IpFamily) -> Result<Self, HttpError> {
        let mut options = self.options.clone();
        options.ip_family = Some(family);
        Self::new(options)
    }

    /// The resolver the destination check uses.
    fn resolver(&self) -> &dyn DestinationResolver {
        self.resolver.as_ref()
    }

    /// Whether `host` is exempt from the internal-address verdict.
    fn internal_host_allowed(&self, host: &str) -> bool {
        if self.options.allowed_internal_hosts.is_empty() {
            return false;
        }
        let normalized_owned;
        let host_ref: &str = if guard::is_normalized_host(host) {
            host
        } else {
            normalized_owned = guard::normalize_host(host);
            &normalized_owned
        };
        self.options
            .allowed_internal_hosts
            .iter()
            .any(|allowed| guard::normalize_host(allowed) == host_ref)
    }

    /// The addresses that passed the destination check for `host`, without
    /// ports. Diagnostics and tests only: the connection machinery already
    /// uses exactly these.
    pub fn pinned_addresses(&self, host: &str) -> Option<Vec<std::net::IpAddr>> {
        self.pins.pinned_ips(host)
    }

    /// Whether per-request tracing is active for this client.
    pub fn tracing(&self) -> bool {
        self.trace.is_some()
    }

    /// Aggregate of the per-request timings this client recorded, or `None`
    /// when tracing is off (or nothing was requested). The per-request lines
    /// themselves are in the file named by [`TRACE_ENV`].
    pub fn trace_summary(&self) -> Option<serde_json::Value> {
        let mut summary = self.trace.as_ref()?.summary()?;
        summary["impersonate"] = match &self.options.impersonate {
            Some(profile) => serde_json::Value::String(profile.clone()),
            None => serde_json::Value::Null,
        };
        summary["stealthy_headers"] = serde_json::Value::Bool(self.options.stealthy_headers);
        summary["protocol"] =
            serde_json::to_value(self.options.protocol).unwrap_or(serde_json::Value::Null);
        Some(summary)
    }

    /// Resolve `url`'s host, apply the destination policy and pin the checked
    /// addresses without sending anything (D-014, D-023). A later request to
    /// the same client dials exactly these addresses.
    pub async fn check_destination(&self, url: &str) -> Result<(), HttpError> {
        let url = Url::parse(url)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid URL"))?;
        self.check_hop(&url, false).await
    }

    /// Resolve a redirect target `url`'s host, enforce both `safe_redirects`
    /// and `block_internal_destinations` (including reserved internal hostnames
    /// such as `localhost`, `*.internal`, `*.local`, `*.home.arpa`), and pin
    /// the checked addresses so the follow-up request cannot suffer DNS
    /// rebinding.
    pub async fn check_redirect_destination(&self, url: &str) -> Result<(), HttpError> {
        let url = Url::parse(url)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid URL"))?;
        self.check_hop(&url, true).await
    }

    /// Whether this client routes `url` through a configured or environment
    /// proxy (respecting `direct` and `NO_PROXY`/`no_proxy`).
    fn uses_proxy_for(&self, url: &Url) -> bool {
        if self.options.direct {
            return false;
        }
        let has_explicit_proxy = self.options.proxy.is_some()
            || self.options.proxy_rotator.is_some()
            || self.options.proxies.contains_key(url.scheme());
        let has_env_proxy = || {
            let keys: &[&str] = match url.scheme() {
                "http" => &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"],
                "https" => &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"],
                _ => return false,
            };
            keys.iter()
                .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
        };
        if !(has_explicit_proxy || has_env_proxy()) {
            return false;
        }
        if let Some(host) = url.host_str() {
            if matches_no_proxy_env(host) {
                return false;
            }
        }
        true
    }

    /// Resolve a URL's host once, apply the destination policy to the result and
    /// pin those addresses for the connection (D-014, D-023).
    ///
    /// `redirect` selects the refusal wording of the `follow_redirects="safe"`
    /// path. Called for the first request when `block_internal_destinations` is
    /// set, and for every redirect target when `safe_redirects` or
    /// `block_internal_destinations` is set. Each hop is resolved exactly once:
    /// the redirect walker checks a target before requesting it and marks the
    /// hop as checked, so `request_hop` does not resolve it again (D-024).
    async fn check_hop(&self, url: &Url, redirect: bool) -> Result<(), HttpError> {
        let policy = self.options.block_internal_destinations;
        let safe_redirect = redirect && self.options.safe_redirects;
        if !policy
            && !safe_redirect
            && self.options.dns_over_https.is_none()
            && self.options.ip_family.is_none()
        {
            return Ok(());
        }
        // DoH and IP-family pinning need this hop resolved and pinned even when
        // the internal-address policy is off; the refusal below belongs only to
        // the policy and to safe redirects.
        let enforce = policy || safe_redirect;
        let host = guard::normalize_host(
            url.host_str()
                .ok_or_else(|| HttpError::new(ErrorKind::InvalidRequest, "URL has no host"))?,
        );
        let allowed = self.internal_host_allowed(&host);
        let refusal = |ip: std::net::IpAddr, category: &'static str, literal: bool| {
            let message = if policy && !redirect {
                if literal {
                    format!(
                        "{host} ({category}) is a loopback/private/internal address and this client refuses internal destinations"
                    )
                } else {
                    format!(
                        "{host} resolved to {ip} ({category}), a loopback/private/internal address, and this client refuses internal destinations"
                    )
                }
            } else if literal {
                format!(
                    "redirect to internal or private address {ip} ({category}) was refused (follow_redirects=\"safe\")"
                )
            } else {
                format!(
                    "redirect to {host} (resolved to {ip}, {category}) was refused as an internal or private address (follow_redirects=\"safe\")"
                )
            };
            HttpError::new(ErrorKind::Blocked, message)
        };
        // A literal address has nothing to re-resolve, so the check is final
        // even when a proxy is configured.
        if let Ok(address) = host.parse::<std::net::IpAddr>() {
            if enforce && !allowed {
                if let Some(category) = internal_address_category(address) {
                    return Err(refusal(address, category, true));
                }
            }
            if let Some(family) = self.options.ip_family {
                if !family.matches_ip(address) {
                    return Err(HttpError::new(
                        ErrorKind::Dns,
                        format!(
                            "{host} does not match requested IP family {}",
                            family.as_str()
                        ),
                    ));
                }
            }
            return Ok(());
        }
        // Hostnames that are internal by name alone (e.g. `localhost`,
        // `*.localhost`, `*.internal`, `*.local`, `*.home.arpa`) must be
        // refused even when routing through a proxy, because a local proxy
        // would resolve them to the host machine or LAN.
        if enforce && !allowed {
            if let Some(category) = internal_hostname_category(&host) {
                let message = if policy && !redirect {
                    format!(
                        "{host} ({category}) is a reserved/internal hostname and this client refuses internal destinations"
                    )
                } else {
                    format!(
                        "redirect to reserved/internal hostname {host} ({category}) was refused (follow_redirects=\"safe\")"
                    )
                };
                return Err(HttpError::new(ErrorKind::Blocked, message));
            }
        }
        // When routing through a proxy under `safe_redirects` (without
        // `block_internal_destinations`), the proxy performs DNS resolution for
        // non-literal hostnames; local DNS may return fake/reserved IPs (such
        // as `198.18.0.0/15` under TUN/fake-IP proxies) or fail to resolve
        // external names altogether.
        if !policy && self.options.dns_over_https.is_none() && self.uses_proxy_for(url) {
            return Ok(());
        }
        let port = url.port_or_known_default().unwrap_or(443);
        let addresses = self.resolver().resolve(&host, port).await?;
        if addresses.is_empty() {
            let message = format!("could not resolve {host}");
            return Err(HttpError::new(ErrorKind::Dns, message));
        }
        if enforce && !allowed {
            if let Some((ip, category)) = addresses.iter().find_map(|address| {
                internal_address_category(address.ip()).map(|c| (address.ip(), c))
            }) {
                return Err(refusal(ip, category, false));
            }
        }
        if let Some(family) = self.options.ip_family {
            let filtered: Vec<std::net::SocketAddr> = addresses
                .into_iter()
                .filter(|address| family.matches_ip(address.ip()))
                .collect();
            if filtered.is_empty() {
                return Err(HttpError::new(
                    ErrorKind::Dns,
                    format!("could not resolve {host} for {}", family.as_str()),
                ));
            }
            self.pins.pin(&host, &filtered);
        } else {
            self.pins.pin(&host, &addresses);
        }
        Ok(())
    }

    pub async fn get(&self, url: impl Into<String>) -> Result<HttpResponse, HttpError> {
        self.request(HttpRequest::get(url)).await
    }

    pub async fn request(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        let request = if self.handoff_jar.is_some()
            || self.coherent_profile.is_some()
            || self.validator_store.is_some()
        {
            self.prepare_request_for_send(request)?
        } else {
            request
        };
        let deadline = tokio::time::Instant::now() + self.options.timeout;
        let response = self.request_inner(&request, false, deadline).await?;
        if self.options.ip_family_failover && matches!(response.status, 403 | 429) {
            return self
                .try_ip_family_failover(&request, response, deadline)
                .await;
        }
        Ok(response)
    }

    async fn try_ip_family_failover(
        &self,
        request: &HttpRequest,
        response: HttpResponse,
        deadline: tokio::time::Instant,
    ) -> Result<HttpResponse, HttpError> {
        // Explicit proxies resolve the target remotely, so local IPv4/IPv6 failover does not apply.
        if self.options.proxy.is_some()
            || !self.options.proxies.is_empty()
            || self.options.proxy_rotator.is_some()
        {
            return Ok(response);
        }
        let Ok(method) = Method::from_bytes(request.method.as_bytes()) else {
            return Ok(response);
        };
        let retry_allowed = self.options.retry_non_idempotent
            || matches!(
                method,
                Method::GET
                    | Method::HEAD
                    | Method::OPTIONS
                    | Method::TRACE
                    | Method::PUT
                    | Method::DELETE
            );
        if !retry_allowed {
            return Ok(response);
        }
        let Some(used_family) = response.ip_family.or(self.options.ip_family) else {
            return Ok(response);
        };
        let target_url = Url::parse(&response.final_url)
            .or_else(|_| Url::parse(&request.url))
            .ok();
        let Some(url) = target_url else {
            return Ok(response);
        };
        let Some(raw_host) = url.host_str() else {
            return Ok(response);
        };
        let host = guard::normalize_host(raw_host);
        // Literal IP destinations have only one family.
        if host.parse::<std::net::IpAddr>().is_ok() {
            return Ok(response);
        }
        let alt_family = used_family.alternate();
        let port = url.port_or_known_default().unwrap_or(443);

        // Reuse pinned dual-stack addresses when available (D-023); otherwise resolve.
        let addresses = match (self.options.ip_family, self.pins.pinned(&host)) {
            (None, Some(pinned)) => (*pinned).clone(),
            _ => match self.resolver().resolve(&host, port).await {
                Ok(addrs) => addrs,
                Err(_) => return Ok(response),
            },
        };

        // Strictly enforce D-042 SSRF protection on all resolved addresses during failover.
        if self.options.block_internal_destinations
            && !self.internal_host_allowed(&host)
            && addresses.iter().any(|addr| is_internal_address(addr.ip()))
        {
            return Err(HttpError::new(
                ErrorKind::Blocked,
                format!(
                    "{host} is a loopback/private/internal address and this client refuses internal destinations"
                ),
            ));
        }

        let alt_addrs: Vec<std::net::SocketAddr> = addresses
            .into_iter()
            .filter(|addr| alt_family.matches_ip(addr.ip()))
            .collect();
        if alt_addrs.is_empty() {
            return Ok(response);
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(response);
        }
        let mut alt_options = self.options.clone();
        alt_options.ip_family = Some(alt_family);
        alt_options.ip_family_failover = false;
        alt_options.retries = 0;
        alt_options.timeout = alt_options.timeout.min(remaining);
        alt_options.connect_timeout = alt_options.connect_timeout.min(remaining);
        alt_options.read_timeout = alt_options.read_timeout.min(remaining);
        alt_options.http3_probe_timeout = alt_options.http3_probe_timeout.min(remaining);
        let Ok(alt_client) = Self::new(alt_options) else {
            return Ok(response);
        };
        alt_client.pins.pin(&host, &alt_addrs);

        let mut retry_req = request.clone();
        retry_req.url = url.to_string();
        match tokio::time::timeout_at(
            deadline,
            alt_client.request_inner(&retry_req, true, deadline),
        )
        .await
        {
            Ok(Ok(mut alt_resp)) if !matches!(alt_resp.status, 403 | 429) => {
                alt_resp.attempts = response.attempts.saturating_add(alt_resp.attempts);
                alt_resp.ip_family = Some(alt_family);
                alt_resp.ip_family_failed_over = true;
                Ok(alt_resp)
            }
            _ => Ok(response),
        }
    }

    async fn request_inner(
        &self,
        request: &HttpRequest,
        first_hop_checked: bool,
        deadline: tokio::time::Instant,
    ) -> Result<HttpResponse, HttpError> {
        let initial_url = Url::parse(&request.url)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid URL"))?;
        // A client that must refuse internal destinations validates every hop,
        // so it has to walk redirects itself even when only the first request is
        // covered by the policy (`follow_redirects=true` acts like `safe`).
        // DoH and IP-family pinning also need every hop resolved and pinned.
        let guarded = self.options.safe_redirects
            || self.options.block_internal_destinations
            || self.options.dns_over_https.is_some()
            || self.options.ip_family.is_some();
        if !(self.options.follow_redirects && guarded) {
            return Box::pin(self.request_hop(request, &initial_url, first_hop_checked, deadline))
                .await;
        }
        let limit = self.options.max_redirects.unwrap_or(100).min(100);
        let origin = initial_url.origin();
        let mut current_url = initial_url;
        let mut owned_request: Option<HttpRequest> = None;
        for hop in 0.. {
            remaining_until(deadline)?;
            // The first URL is checked by `request_hop` unless already pre-checked;
            // every later hop was checked by the walker below, so it is never resolved twice.
            let active_request = owned_request.as_ref().unwrap_or(request);
            let response = Box::pin(self.request_hop(
                active_request,
                &current_url,
                first_hop_checked || hop > 0,
                deadline,
            ))
            .await?;
            let location = response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("location"))
                .map(|(_, value)| value.as_str());
            let (true, Some(location)) = ((300..400).contains(&response.status), location) else {
                return Ok(response);
            };
            if hop >= limit {
                return Err(HttpError::new(
                    ErrorKind::InvalidRequest,
                    format!("maximum of {limit} redirects exceeded"),
                ));
            }
            let next = current_url.join(location.trim()).map_err(|_| {
                HttpError::new(ErrorKind::InvalidRequest, "invalid redirect Location")
            })?;
            validate_hop_url(&next, true)?;
            // Resolve the target once, apply the destination policy and pin the
            // checked addresses for this hop (D-023).
            tokio::time::timeout_at(deadline, self.check_hop(&next, true))
                .await
                .map_err(|_| deadline_timeout_error())??;
            let req = owned_request.get_or_insert_with(|| request.clone());
            // 303 (and 301/302 for POST) switch to GET without a body.
            if (response.status == 303 && !req.method.eq_ignore_ascii_case("HEAD"))
                || (matches!(response.status, 301 | 302) && req.method.eq_ignore_ascii_case("POST"))
            {
                req.method = "GET".into();
                req.body = None;
                req.headers.retain(|name, _| {
                    !name.eq_ignore_ascii_case("content-type")
                        && !name.eq_ignore_ascii_case("content-length")
                });
            }
            // Never forward credentials to a different origin.
            if origin != next.origin() {
                req.headers.retain(|name, _| {
                    !name.eq_ignore_ascii_case("authorization")
                        && !name.eq_ignore_ascii_case("cookie")
                });
            }
            req.url = next.to_string();
            current_url = next;
        }
        unreachable!("redirect loop always returns")
    }

    async fn request_hop(
        &self,
        request: &HttpRequest,
        url: &Url,
        destination_checked: bool,
        deadline: tokio::time::Instant,
    ) -> Result<HttpResponse, HttpError> {
        validate_hop_url(url, false)?;
        let method = Method::from_bytes(request.method.as_bytes())
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid HTTP method"))?;
        // Policy for servers reachable by other machines (D-014): resolve once,
        // refuse internal addresses and pin what passed, for the first request
        // and every redirect hop (D-023). A hop the walker already checked is
        // not resolved again (D-024).
        if !destination_checked {
            tokio::time::timeout_at(deadline, self.check_hop(url, false))
                .await
                .map_err(|_| deadline_timeout_error())??;
        }
        let pinned = url.host_str().and_then(|host| self.pins.pinned_ips(host));
        let mut headers = HeaderMap::with_capacity(request.headers.len());
        for (name, value) in &request.headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid header name"))?;
            let value = HeaderValue::from_str(value)
                .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid header value"))?;
            headers.insert(name, value);
        }
        if self.options.protocol == Protocol::Http2 {
            conformance::sanitize_header_map_for_http2(&mut headers);
        }

        let retry_allowed = self.options.retry_non_idempotent
            || matches!(
                method,
                Method::GET
                    | Method::HEAD
                    | Method::OPTIONS
                    | Method::TRACE
                    | Method::PUT
                    | Method::DELETE
            );
        let max_attempts = if retry_allowed {
            self.options.retries.saturating_add(1)
        } else {
            1
        };
        // A genuine QUIC handshake runs only if no proxy must be honored. For
        // HTTP/3 failure, wreq negotiates HTTP/2 or HTTP/1.1 and the actual
        // negotiated version is always reflected in the response.
        let mut http3_attempted = false;
        if self.options.protocol == Protocol::Http3Only && !quic::can_attempt(&self.options, url) {
            return Err(HttpError::new(
                ErrorKind::UnsupportedProtocol,
                "HTTP/3 only requires HTTPS and a direct, non-proxied connection",
            ));
        }
        if matches!(
            self.options.protocol,
            Protocol::Http3Preferred | Protocol::Http3Only
        ) && quic::can_attempt(&self.options, url)
        {
            http3_attempted = true;
            let remaining = remaining_until(deadline)?;
            let timeout = self.options.http3_probe_timeout.min(remaining);
            let result = tokio::time::timeout(
                timeout,
                quic::fetch(
                    &self.options,
                    &method,
                    url,
                    &headers,
                    request.body.as_deref(),
                    pinned.as_deref(),
                    self.trace.as_ref(),
                ),
            )
            .await;
            match result {
                Ok(Ok(response)) => {
                    if (self.options.protocol == Protocol::Http3Only
                        || !self.options.follow_redirects
                        || !(300..=399).contains(&response.status))
                        && (self.options.protocol == Protocol::Http3Only
                            || !retry_allowed
                            || !self.is_retryable_status(response.status))
                    {
                        return Ok(response);
                    }
                }
                Ok(Err(error)) if self.options.protocol == Protocol::Http3Only => {
                    return Err(error);
                }
                Err(_) if self.options.protocol == Protocol::Http3Only => {
                    return Err(HttpError::new(ErrorKind::Timeout, "HTTP/3 probe timed out"));
                }
                _ => {}
            }
        }
        let mut last_error = None;
        // Trace-only values: only allocate when tracing is actually enabled.
        let trace_meta = self.trace.as_ref().map(|trace| {
            let host = url
                .host_str()
                .map(guard::normalize_host)
                .unwrap_or_default();
            let port = url.port_or_known_default().unwrap_or(443);
            let sent_headers = trace.with_headers().then(|| {
                request
                    .headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect::<Vec<_>>()
            });
            (host, port, sent_headers)
        });
        for attempt in 1..=max_attempts {
            let mut host_permit = match (&self.host_pacer, url.host_str()) {
                (Some(pacer), Some(host)) => Some(
                    pacer
                        .acquire(host, deadline)
                        .await
                        .ok_or_else(deadline_timeout_error)?,
                ),
                _ => None,
            };
            let remaining = remaining_until(deadline)?;
            let index = self
                .options
                .proxy_rotator
                .as_ref()
                .map_or(0, ProxyRotator::next_index);
            let attempt_headers = if attempt == max_attempts {
                std::mem::take(&mut headers)
            } else {
                headers.clone()
            };
            let mut builder = self.clients[index]
                .request(method.clone(), url.as_str())
                .headers(attempt_headers)
                .timeout(remaining);
            if let Some(ref body) = request.body {
                builder = builder.body(body.clone());
            }
            let started = Instant::now();
            // The probe measures a separate connection, so its cost is reported
            // next to the request instead of inside it. Opt-in only.
            let probe = match (&self.trace, &trace_meta) {
                (Some(trace), Some((host, port, _))) if trace.probes() => {
                    tokio::time::timeout_at(deadline, trace.probe(host, *port))
                        .await
                        .ok()
                        .flatten()
                }
                _ => None,
            };
            let sent = Instant::now();

            let send_outcome = match tokio::time::timeout_at(deadline, builder.send()).await {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(err)) => Err(HttpError::from_wreq(err)),
                Err(_) => Err(deadline_timeout_error()),
            };

            match send_outcome {
                Ok(response) => {
                    let headers_at = Instant::now();
                    let status = response.status().as_u16();
                    let retry_after = if matches!(status, 429 | 503) {
                        retry_after::parse_retry_after_from_headers(
                            response.headers(),
                            retry_after::now_unix_secs(),
                        )
                    } else {
                        None
                    };
                    if let Some(ref mut permit) = host_permit {
                        permit.record_response(status, retry_after);
                    }
                    if self.options.retry_on_status
                        && attempt < max_attempts
                        && self.is_retryable_status(status)
                    {
                        // Release the per-host slot before sleeping so other
                        // eligible work is not blocked by a sleeping retry.
                        drop(host_permit);
                        let delay = self.retry_delay_for_status(attempt, retry_after);
                        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                        if delay < left {
                            tokio::time::sleep(delay).await;
                            continue;
                        }
                    }
                    let final_url = response.uri().to_string();
                    let http_version = match response.version() {
                        http::Version::HTTP_11 => "HTTP/1.1".to_owned(),
                        http::Version::HTTP_2 => "HTTP/2.0".to_owned(),
                        http::Version::HTTP_10 => "HTTP/1.0".to_owned(),
                        http::Version::HTTP_09 => "HTTP/0.9".to_owned(),
                        http::Version::HTTP_3 => "HTTP/3.0".to_owned(),
                        other => format!("{other:?}"),
                    };
                    let remote = response.remote_addr();
                    let local = response.local_addr();
                    let content_length = response.content_length();
                    let mut response_headers = Vec::with_capacity(response.headers().len());
                    for (name, value) in response.headers().iter() {
                        response_headers
                            .push((name.as_str().to_owned(), header_value_to_string(value)));
                    }
                    response_headers.sort_unstable();
                    if content_length.is_some_and(|len| len > self.options.max_body_bytes as u64) {
                        return Err(HttpError::new(
                            ErrorKind::BodyTooLarge,
                            "response Content-Length exceeds configured limit",
                        )
                        .with_status(status));
                    }
                    let mut body: Vec<u8> = if let Some(len) = content_length {
                        if len == 0 {
                            Vec::new()
                        } else {
                            Vec::with_capacity(
                                len.min(self.options.max_body_bytes as u64)
                                    .min(decode::MAX_PRESIZED_BODY_CAP as u64)
                                    as usize,
                            )
                        }
                    } else {
                        Vec::new()
                    };
                    let mut stream = response.bytes_stream();
                    let mut first_deferred: Option<bytes::Bytes> = None;
                    while let Some(chunk) =
                        tokio::time::timeout_at(deadline, stream.next())
                            .await
                            .map_err(|_| deadline_timeout_error().with_status(status))?
                    {
                        let chunk = chunk
                            .map_err(|error| HttpError::from_wreq(error).with_status(status))?;
                        if chunk.is_empty() {
                            continue;
                        }
                        if body.is_empty() && first_deferred.is_none() {
                            if chunk.len() > self.options.max_body_bytes {
                                return Err(HttpError::new(
                                    ErrorKind::BodyTooLarge,
                                    "response exceeded configured body limit",
                                )
                                .with_status(status));
                            }
                            if content_length.is_none() {
                                // Defer allocation until we know whether the response is
                                // single-chunk (zero-copy `Vec::from`) or multi-chunk
                                // (pre-sized decompression buffer).
                                first_deferred = Some(chunk);
                                continue;
                            }
                            if content_length == Some(chunk.len() as u64) {
                                body = Vec::from(chunk);
                                continue;
                            }
                        }
                        if let Some(first) = first_deferred.take() {
                            let combined = first.len().saturating_add(chunk.len());
                            if combined > self.options.max_body_bytes {
                                return Err(HttpError::new(
                                    ErrorKind::BodyTooLarge,
                                    "response exceeded configured body limit",
                                )
                                .with_status(status));
                            }
                            let cap = decode::pre_sized_stream_capacity(
                                combined,
                                self.options.max_body_bytes,
                            )
                            .max(combined);
                            body = Vec::with_capacity(cap);
                            body.extend_from_slice(&first);
                            body.extend_from_slice(&chunk);
                            continue;
                        }
                        if chunk.len() > self.options.max_body_bytes.saturating_sub(body.len()) {
                            return Err(HttpError::new(
                                ErrorKind::BodyTooLarge,
                                "response exceeded configured body limit",
                            )
                            .with_status(status));
                        }
                        body.extend_from_slice(&chunk);
                    }
                    if let Some(first) = first_deferred {
                        body = Vec::from(first);
                    }
                    if let Some(trace) = &self.trace {
                        trace.request(metrics::Attempt {
                            method: request.method.as_str(),
                            url,
                            started,
                            sent,
                            headers_at,
                            finished: Instant::now(),
                            status: Some(status),
                            error: None,
                            http_version: &http_version,
                            attempts: attempt,
                            bytes: body.len(),
                            remote,
                            local,
                            sent_headers: trace_meta.as_ref().and_then(|(_, _, h)| h.as_deref()),
                            probe,
                            connect_ms: None,
                        });
                    }
                    let ip_family = remote
                        .map(|addr| IpFamily::from_ip(addr.ip()))
                        .or(self.options.ip_family);
                    if let Some(ref store) = self.validator_store {
                        if status == 200
                            && (request.method.eq_ignore_ascii_case("GET")
                                || request.method.eq_ignore_ascii_case("HEAD"))
                        {
                            store.record(&final_url, &response_headers);
                        }
                    }
                    return Ok(HttpResponse {
                        status,
                        final_url,
                        headers: response_headers,
                        body,
                        http_version,
                        attempts: attempt,
                        http3_attempted,
                        ip_family,
                        ip_family_failed_over: false,
                    });
                }
                Err(error) => {
                    if let Some(trace) = &self.trace {
                        trace.request(metrics::Attempt {
                            method: request.method.as_str(),
                            url,
                            started,
                            sent,
                            headers_at: Instant::now(),
                            finished: Instant::now(),
                            status: None,
                            error: Some(error.kind.as_str()),
                            http_version: "",
                            attempts: attempt,
                            bytes: 0,
                            remote: None,
                            local: None,
                            sent_headers: None,
                            probe,
                            connect_ms: None,
                        });
                    }
                    let no_proxy = self.options.proxy.is_none()
                        && self.options.proxies.is_empty()
                        && self.options.proxy_rotator.is_none();
                    let retry = !(no_proxy && error.is_connection_refused())
                        && matches!(
                            error.kind,
                            ErrorKind::Timeout
                                | ErrorKind::Dns
                                | ErrorKind::Proxy
                                | ErrorKind::ConnectionRefused
                                | ErrorKind::ConnectionReset
                                | ErrorKind::UnexpectedEof
                                | ErrorKind::Transport
                        );
                    let delay = self.retry_delay(attempt);
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if attempt == max_attempts
                        || !retry
                        || remaining.is_zero()
                        || delay >= remaining
                    {
                        return Err(error);
                    }
                    drop(host_permit);
                    last_error = Some(error);
                    tokio::time::sleep(delay).await;
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| HttpError::new(ErrorKind::Transport, "no HTTP attempts ran")))
    }
}

fn deadline_timeout_error() -> HttpError {
    HttpError::new(
        ErrorKind::Timeout,
        "request exceeded overall timeout deadline",
    )
}

fn remaining_until(deadline: tokio::time::Instant) -> Result<Duration, HttpError> {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        Err(deadline_timeout_error())
    } else {
        Ok(remaining)
    }
}

impl HttpClient {
    fn retry_delay(&self, attempt: u32) -> Duration {
        self.options
            .retry_delay
            .unwrap_or_else(|| self.backoff_policy.compute_delay(attempt, None))
    }

    fn retry_delay_for_status(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        if let Some(server_delay) = retry_after {
            return self
                .backoff_policy
                .compute_delay(attempt, Some(server_delay));
        }
        self.retry_delay(attempt)
    }
}

fn profile_map() -> &'static HashMap<String, Profile> {
    static MAP: OnceLock<HashMap<String, Profile>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut map = HashMap::with_capacity(Profile::VARIANTS.len());
        for &variant in Profile::VARIANTS {
            map.insert(format!("{variant:?}").to_ascii_lowercase(), variant);
        }
        map
    })
}

fn canonical_header_order(profile_key: &str) -> &'static [&'static str] {
    if profile_key.starts_with("firefox") {
        &[
            "user-agent",
            "accept",
            "accept-language",
            "accept-encoding",
            "referer",
            "upgrade-insecure-requests",
            "sec-fetch-dest",
            "sec-fetch-mode",
            "sec-fetch-site",
            "sec-fetch-user",
            "priority",
            "te",
            "cookie",
        ]
    } else if profile_key.starts_with("safari") {
        &[
            "sec-fetch-dest",
            "user-agent",
            "accept",
            "sec-fetch-site",
            "sec-fetch-mode",
            "referer",
            "accept-language",
            "priority",
            "accept-encoding",
            "cookie",
        ]
    } else {
        // Chromium family (Chrome, Edge, Opera).
        &[
            "sec-ch-ua",
            "sec-ch-ua-mobile",
            "sec-ch-ua-platform",
            "upgrade-insecure-requests",
            "user-agent",
            "accept",
            "sec-fetch-site",
            "sec-fetch-mode",
            "sec-fetch-user",
            "sec-fetch-dest",
            "referer",
            "accept-encoding",
            "accept-language",
            "priority",
            "cookie",
        ]
    }
}

pub(crate) fn resolve_impersonate_profile_ref(
    profile: &str,
) -> Result<(Cow<'_, str>, Profile), HttpError> {
    let trimmed = profile.trim();
    let needs_norm = trimmed
        .bytes()
        .any(|b| b == b'_' || b == b'-' || b.is_ascii_uppercase());
    let normalized: Cow<'_, str> = if needs_norm {
        let mut s = String::with_capacity(trimmed.len());
        for b in trimmed.bytes() {
            if b != b'_' && b != b'-' {
                s.push(b.to_ascii_lowercase() as char);
            }
        }
        Cow::Owned(s)
    } else {
        Cow::Borrowed(trimmed)
    };
    let canonical: Cow<'_, str> = match normalized.as_ref() {
        "chrome" => Cow::Borrowed("chrome149"),
        "firefox" => Cow::Borrowed("firefox151"),
        "safari" => Cow::Borrowed("safari26"),
        "edge" => Cow::Borrowed("edge148"),
        "opera" => Cow::Borrowed("opera130"),
        _ => normalized,
    };
    let Some(&wreq_profile) = profile_map().get(canonical.as_ref()) else {
        return Err(HttpError::new(
            ErrorKind::InvalidRequest,
            format!("unsupported impersonate profile: {canonical}"),
        ));
    };
    Ok((canonical, wreq_profile))
}

fn emulation(
    profile: &str,
    headers: bool,
    protocol: Protocol,
) -> Result<wreq::Emulation, HttpError> {
    let (key, profile) = resolve_impersonate_profile_ref(profile)?;

    let mut emu = Emulation::builder()
        .profile(profile)
        .headers(headers)
        .build()
        .into_emulation();

    // Reconcile ALPN/ALPS and HTTP/2 options with the explicit protocol policy.
    // Without this, `Protocol::Http1` restricts ALPN to `http/1.1` while Chrome
    // profiles still advertise ALPS for `h2` and attach HTTP/2 settings.
    match protocol {
        Protocol::Http1 => {
            if let Some(tls) = emu.tls_options.as_mut() {
                tls.alpn_protocols = Some(Cow::Borrowed(&[AlpnProtocol::HTTP1]));
                tls.alps_protocols = None;
            }
            emu.http2_options = None;
        }
        Protocol::Http2 => {
            if let Some(tls) = emu.tls_options.as_mut() {
                tls.alpn_protocols = Some(Cow::Borrowed(&[AlpnProtocol::HTTP2]));
            }
        }
        Protocol::Auto | Protocol::Http3Preferred | Protocol::Http3Only => {}
    }

    // `wreq-util` populates `default_headers` in a hash-ordered `HeaderMap` but
    // leaves `orig_headers` empty (or unaligned with navigation order). Enforce
    // exact canonical browser header order whenever browser headers are enabled
    // (only headers present on a request are emitted on the wire).
    if headers {
        let mut order = OrigHeaderMap::new();
        for name in canonical_header_order(key.as_ref()) {
            order.insert(*name);
        }
        emu.orig_headers = order;
    }

    Ok(emu)
}

fn validate_hop_url(url: &Url, redirect: bool) -> Result<(), HttpError> {
    let valid_scheme_and_host = matches!(url.scheme(), "http" | "https") && url.host().is_some();
    let has_credentials = !url.username().is_empty() || url.password().is_some();
    if redirect {
        if !valid_scheme_and_host || has_credentials {
            return Err(HttpError::new(
                ErrorKind::Blocked,
                "redirect to a non-HTTP or credential-bearing URL was refused",
            ));
        }
        return Ok(());
    }
    if !valid_scheme_and_host {
        return Err(HttpError::new(
            ErrorKind::InvalidRequest,
            "only HTTP and HTTPS URLs are accepted",
        ));
    }
    if has_credentials {
        return Err(HttpError::new(
            ErrorKind::InvalidRequest,
            "request URLs must not contain embedded credentials; use an explicit authorization header",
        ));
    }
    Ok(())
}

fn matches_no_proxy_env(host: &str) -> bool {
    let raw = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    if raw.is_empty() {
        return false;
    }
    let host = guard::normalize_host(host);
    for entry in raw.split(',') {
        let mut pattern = entry.trim();
        if pattern.is_empty() {
            continue;
        }
        if pattern == "*" {
            return true;
        }
        if let Some(rest) = pattern.strip_prefix('[') {
            if let Some((addr, _)) = rest.split_once(']') {
                pattern = addr;
            }
        } else if pattern.matches(':').count() == 1 {
            if let Some((name, _port)) = pattern.split_once(':') {
                pattern = name;
            }
        }
        let suffix = pattern.strip_prefix('.').unwrap_or(pattern);
        let suffix = guard::normalize_host(suffix);
        if suffix.is_empty() {
            continue;
        }
        if host == suffix
            || (host.len() > suffix.len()
                && host.ends_with(&suffix)
                && host.as_bytes()[host.len() - suffix.len() - 1] == b'.')
        {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy)]
enum ProxyScope {
    All,
    Http,
    Https,
}

fn validate_proxy_url(raw: &str) -> Result<(), HttpError> {
    let parsed = Url::parse(raw)
        .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid proxy URL"))?;
    if !matches!(
        parsed.scheme(),
        "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) || parsed.host().is_none()
    {
        return Err(HttpError::new(
            ErrorKind::InvalidRequest,
            "unsupported proxy URL",
        ));
    }
    Ok(())
}

fn proxy_from_url(raw: &str, scope: ProxyScope) -> Result<Proxy, HttpError> {
    validate_proxy_url(raw)?;
    let mut parsed = Url::parse(raw)
        .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid proxy URL"))?;
    let username = parsed.username().to_owned();
    let password = parsed.password().unwrap_or("").to_owned();
    if !username.is_empty() || parsed.password().is_some() {
        parsed
            .set_username("")
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid proxy credentials"))?;
        parsed
            .set_password(None)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid proxy credentials"))?;
    }
    let proxy = match scope {
        ProxyScope::All => Proxy::all(parsed.as_str()),
        ProxyScope::Http => Proxy::http(parsed.as_str()),
        ProxyScope::Https => Proxy::https(parsed.as_str()),
    }
    .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "could not configure proxy"))?;
    let proxy = if !username.is_empty() {
        proxy.basic_auth(&username, &password)
    } else {
        proxy
    };
    Ok(proxy.no_proxy(wreq::NoProxy::from_env()))
}

#[cfg(test)]
mod polite_bench;
#[cfg(test)]
mod tests;
