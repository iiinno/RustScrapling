//! HTTP acquisition for RustScrapling. TLS verification remains enabled for every request.
//!
//! `HttpClient` retains connection pools across requests. `HttpOptions` configures the
//! client's network identity and policies; `HttpRequest` carries each request's data.

use encoding_rs::Encoding;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::error::Error as StdError;
use std::fmt;
use std::io;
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

mod doh;
mod guard;
mod metrics;
mod quic;
mod trust;

pub mod fetcher;
pub mod proxy_rotation;

pub use doh::DohResolver;
pub use fetcher::{
    encode_form, Fetcher, FetcherConfig, FetcherSession, FollowRedirects, FormData, FormValue,
    ParserConfig, RequestArgs,
};
pub use guard::{normalize_host, DestinationResolver, Resolving, SystemResolver};
pub use metrics::{TRACE_ENV, TRACE_HEADERS_ENV, TRACE_PROBE_ENV};
pub use proxy_rotation::{cyclic_rotation, is_proxy_error, PROXY_ERROR_INDICATORS};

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidRequest,
    Timeout,
    Dns,
    Tls,
    TlsHandshake,
    ConnectionRefused,
    ConnectionReset,
    UnexpectedEof,
    Proxy,
    HttpStatus,
    Blocked,
    BodyTooLarge,
    UnsupportedProtocol,
    Transport,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Timeout => "timeout",
            Self::Dns => "dns",
            Self::Tls => "tls",
            Self::TlsHandshake => "tls_handshake",
            Self::ConnectionRefused => "connection_refused",
            Self::ConnectionReset => "connection_reset",
            Self::UnexpectedEof => "unexpected_eof",
            Self::Proxy => "proxy",
            Self::HttpStatus => "http_status",
            Self::Blocked => "blocked",
            Self::BodyTooLarge => "body_too_large",
            Self::UnsupportedProtocol => "unsupported_protocol",
            Self::Transport => "transport",
        }
    }

    /// Whether this error is a transport-layer failure (generic or classified).
    pub fn is_transport(self) -> bool {
        matches!(
            self,
            Self::Transport | Self::ConnectionRefused | Self::ConnectionReset | Self::UnexpectedEof
        )
    }
}

#[derive(Debug)]
pub struct HttpError {
    pub kind: ErrorKind,
    pub message: String,
    pub status: Option<u16>,
}

impl HttpError {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
        }
    }

    fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    fn from_wreq(error: wreq::Error) -> Self {
        let (kind, is_tls_cert) = classify_wreq_error(&error);
        // Avoid accidentally exposing credentials in proxy/request URLs from library errors.
        let message = if kind == ErrorKind::ConnectionRefused {
            "HTTP transport failed (connection refused)".to_owned()
        } else if matches!(kind, ErrorKind::Tls | ErrorKind::TlsHandshake) && is_tls_cert {
            "HTTP transport failed (tls certificate verification)".to_owned()
        } else {
            format!("HTTP transport failed ({})", error_class_name(kind))
        };
        Self::new(kind, message)
    }

    /// Whether this error represents a TLS certificate verification or CA trust
    /// failure (expired, hostname/SAN mismatch, unknown issuer/CA, self-signed)
    /// rather than a TLS handshake alert/EOF/reset.
    pub fn is_tls_certificate_error(&self) -> bool {
        matches!(self.kind, ErrorKind::Tls | ErrorKind::TlsHandshake)
            && is_tls_cert_verification_error(&self.message.to_ascii_lowercase())
    }

    /// The upstream `is_proxy_error(str(error))` verdict for this client's own
    /// errors.
    ///
    /// The transport message is deliberately redacted (it never echoes the
    /// proxy URL or its credentials), so the type separates a proxy failure
    /// from a timeout or a TLS error instead of the message text. Raw library
    /// and browser messages still go through
    /// [`crate::proxy_rotation::is_proxy_error`].
    pub fn is_proxy_error(&self) -> bool {
        self.kind == ErrorKind::Proxy
    }

    /// Whether this error represents a direct TCP connection refusal.
    pub fn is_connection_refused(&self) -> bool {
        self.kind == ErrorKind::ConnectionRefused
            || (self.kind == ErrorKind::Transport
                && self
                    .message
                    .to_ascii_lowercase()
                    .contains("connection refused"))
    }

    /// Recovery guidance for machine-readable `error.hint` output.
    pub fn hint(&self) -> &'static str {
        match self.kind {
            ErrorKind::InvalidRequest => "Fix the URL, method, headers, or request options",
            ErrorKind::Timeout => "Increase timeout or retry later",
            ErrorKind::Dns => "Check DNS resolution and hostname",
            ErrorKind::Tls => "Check the server certificate and trusted CA bundle",
            ErrorKind::TlsHandshake => {
                "TLS handshake failed; check CA trust, TLS/ALPN compatibility, or try another impersonate profile or browser tier"
            }
            ErrorKind::ConnectionRefused => {
                "Target refused the TCP connection; check that the target host, port, and firewall are reachable and accepting connections"
            }
            ErrorKind::ConnectionReset => {
                "Server reset the connection after handshake (TCP RST or HTTP/2 reset); retry with another impersonate profile, HTTP/1.1, proxy, or browser tier"
            }
            ErrorKind::UnexpectedEof => {
                "Server closed the connection unexpectedly before completing the response; retry with another impersonate profile, HTTP/1.1, proxy, or browser tier"
            }
            ErrorKind::Proxy => "Verify proxy URL, credentials, and connectivity",
            ErrorKind::HttpStatus => "Inspect the HTTP status and response body",
            ErrorKind::Blocked => "Respect the source access restrictions",
            ErrorKind::BodyTooLarge => "Increase max_body_bytes or select a smaller resource",
            ErrorKind::UnsupportedProtocol => "Try HTTP/2 or HTTP/1.1",
            ErrorKind::Transport if self.is_connection_refused() => {
                "Check that the target host and port are reachable and accepting connections"
            }
            ErrorKind::Transport => "Check connectivity or retry with another proxy",
        }
    }
}

fn is_tls_cert_verification_error(lower: &str) -> bool {
    lower.contains("tls certificate")
        || lower.contains("certificate_verify_failed")
        || lower.contains("certificate verify failed")
        || lower.contains("self signed")
        || lower.contains("self-signed")
        || lower.contains("unable to get local issuer")
        || lower.contains("unable to verify the first certificate")
        || lower.contains("unknown issuer")
        || lower.contains("certificate has expired")
        || lower.contains("certificate is not yet valid")
        || lower.contains("expired certificate")
        || lower.contains("hostname mismatch")
        || lower.contains("ip address mismatch")
        || lower.contains("not valid for")
        || lower.contains("invalid peer certificate")
        || lower.contains("invalid certificate")
        || lower.contains("untrusted certificate")
        || lower.contains("cert_verify")
        || lower.contains("x509")
        || lower.contains("ca bundle")
        || lower.contains("ca certificate")
        || lower.contains("trusted root certificates")
}

#[cfg(test)]
fn classify_wreq_error_chain(
    lower: &str,
    is_timeout: bool,
    is_proxy_connect: bool,
) -> (ErrorKind, String) {
    let is_conn_refused = lower.contains("connection refused")
        || lower.contains("econnrefused")
        || lower.contains("os error 111")
        || lower.contains("os error 61");
    let is_tls_cert = is_tls_cert_verification_error(lower);
    let is_tls = is_tls_cert
        || lower.contains("certificate")
        || lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("handshake");
    let kind = if is_timeout {
        ErrorKind::Timeout
    } else if is_proxy_connect || lower.contains("proxy") {
        ErrorKind::Proxy
    } else if is_tls {
        ErrorKind::Tls
    } else if lower.contains("dns")
        || lower.contains("lookup")
        || lower.contains("resolve")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname")
        || lower.contains("no such host")
    {
        ErrorKind::Dns
    } else {
        ErrorKind::Transport
    };
    let message = if is_conn_refused && kind == ErrorKind::Transport {
        "HTTP transport failed (connection refused)".to_owned()
    } else if kind == ErrorKind::Tls {
        if is_tls_cert {
            "HTTP transport failed (tls certificate verification)".to_owned()
        } else {
            "HTTP transport failed (tls handshake)".to_owned()
        }
    } else {
        format!("HTTP transport failed ({})", error_class_name(kind))
    };
    (kind, message)
}

fn classify_wreq_error(error: &wreq::Error) -> (ErrorKind, bool) {
    if error.is_timeout() {
        return (ErrorKind::Timeout, false);
    }
    if error.is_proxy_connect() {
        return (ErrorKind::Proxy, false);
    }
    if error.is_dns() {
        return (ErrorKind::Dns, false);
    }

    let is_connect = error.is_connect();
    let is_https = error.uri().and_then(|u| u.scheme_str()) == Some("https");
    let mut has_io_refused = false;
    let mut has_io_reset = error.is_connection_reset();
    let mut has_io_eof = false;
    let mut has_other_io_error = false;
    let mut has_proxy_text = false;
    let mut has_dns_text = false;
    let mut has_tls_text = error.is_tls();
    let mut has_tls_cert_text = false;
    let mut has_refused_text = false;
    let mut has_reset_text = false;
    let mut has_eof_text = false;

    // Walk only `error.source()` (skipping the top-level `wreq::Error` Display
    // which includes the request URI) so URL path segments never misclassify errors.
    let mut current: Option<&(dyn StdError + 'static)> = error.source();
    while let Some(err) = current {
        if let Some(io_err) = err.downcast_ref::<io::Error>() {
            match io_err.kind() {
                io::ErrorKind::ConnectionRefused => has_io_refused = true,
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe => has_io_reset = true,
                io::ErrorKind::UnexpectedEof => has_io_eof = true,
                io::ErrorKind::TimedOut => {}
                _ => has_other_io_error = true,
            }
        }
        let lower = err.to_string().to_ascii_lowercase();
        if lower.contains("proxy") {
            has_proxy_text = true;
        }
        if lower.contains("dns")
            || lower.contains("failed to lookup address")
            || lower.contains("name or service not known")
            || lower.contains("nodename nor servname")
            || lower.contains("no such host")
        {
            has_dns_text = true;
        }
        if lower.contains("connection refused") {
            has_refused_text = true;
        }
        if is_tls_cert_verification_error(&lower) {
            has_tls_cert_text = true;
            has_tls_text = true;
        }
        if lower.contains("certificate")
            || lower.contains("handshake")
            || lower.contains("tls")
            || lower.contains("ssl")
            || lower.contains("openssl")
            || lower.contains("boring")
            || lower.contains("alpn")
            || lower.contains("wrong version number")
            || lower.contains("wrong_version_number")
            || lower.contains("http_request")
            || lower.contains("protocol_version")
            || lower.contains("bad_record_mac")
            || lower.contains("no_application_protocol")
            || lower.contains("unrecognized_name")
            || lower.contains("decrypt_error")
            || lower.contains("tlsv1")
            || lower.contains("sslv3")
            || lower.contains("unknown protocol")
            || lower.contains("close_notify")
        {
            has_tls_text = true;
        }
        if lower.contains("connection reset")
            || lower.contains("reset by peer")
            || lower.contains("connection aborted")
            || lower.contains("broken pipe")
            || lower.contains("stream reset")
            || lower.contains("http2 error")
            || lower.contains("goaway")
            || lower.contains("refused_stream")
            || lower.contains("protocol_error")
            || lower.contains("enhance_your_calm")
            || lower.contains("received a rst")
        {
            has_reset_text = true;
        }
        if lower.contains("unexpected eof")
            || lower.contains("unexpected_eof")
            || lower.contains("early eof")
            || lower.contains("incomplete message")
            || lower.contains("connection closed before message completed")
            || lower.contains("channel closed")
            || lower.contains("body write aborted")
            || lower.contains("eof while reading")
        {
            has_eof_text = true;
        }
        current = err.source();
    }

    if has_proxy_text {
        return (ErrorKind::Proxy, false);
    }
    if has_dns_text {
        return (ErrorKind::Dns, false);
    }
    if has_io_refused || has_refused_text {
        return (ErrorKind::ConnectionRefused, false);
    }
    // Errors during the connect/TLS-handshake phase (before an HTTP stream is
    // established) are TLS handshake failures rather than post-handshake drops.
    if is_connect
        && (has_tls_text
            || has_io_eof
            || has_eof_text
            || has_io_reset
            || has_reset_text
            || (is_https && !has_other_io_error))
    {
        return (ErrorKind::TlsHandshake, has_tls_cert_text);
    }
    // Post-handshake disconnects: prioritize reset / EOF before generic TLS/SSL
    // mentions because BoringSSL wraps post-handshake unclean closes (e.g.
    // UNEXPECTED_EOF_WHILE_READING or TCP RST on an established TLS stream).
    if has_io_reset || has_reset_text {
        return (ErrorKind::ConnectionReset, false);
    }
    if has_io_eof || has_eof_text {
        return (ErrorKind::UnexpectedEof, false);
    }
    if has_tls_text {
        return (ErrorKind::TlsHandshake, has_tls_cert_text);
    }
    (ErrorKind::Transport, false)
}

fn error_class_name(kind: ErrorKind) -> &'static str {
    kind.as_str()
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.message)
    }
}

impl std::error::Error for HttpError {}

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
        })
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
        let host = guard::normalize_host(host);
        self.options
            .allowed_internal_hosts
            .iter()
            .any(|allowed| guard::normalize_host(allowed) == host)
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
        let response = self.request_inner(request.clone(), false).await?;
        if self.options.ip_family_failover && matches!(response.status, 403 | 429) {
            return self.try_ip_family_failover(&request, response).await;
        }
        Ok(response)
    }

    async fn try_ip_family_failover(
        &self,
        request: &HttpRequest,
        response: HttpResponse,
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

        let mut alt_options = self.options.clone();
        alt_options.ip_family = Some(alt_family);
        alt_options.ip_family_failover = false;
        alt_options.retries = 0;
        let Ok(alt_client) = Self::new(alt_options) else {
            return Ok(response);
        };
        alt_client.pins.pin(&host, &alt_addrs);

        let mut retry_req = request.clone();
        retry_req.url = url.to_string();
        match alt_client.request_inner(retry_req, true).await {
            Ok(mut alt_resp) if !matches!(alt_resp.status, 403 | 429) => {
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
        request: HttpRequest,
        first_hop_checked: bool,
    ) -> Result<HttpResponse, HttpError> {
        // A client that must refuse internal destinations validates every hop,
        // so it has to walk redirects itself even when only the first request is
        // covered by the policy (`follow_redirects=true` acts like `safe`).
        // DoH and IP-family pinning also need every hop resolved and pinned.
        let guarded = self.options.safe_redirects
            || self.options.block_internal_destinations
            || self.options.dns_over_https.is_some()
            || self.options.ip_family.is_some();
        if !(self.options.follow_redirects && guarded) {
            return self.request_hop(request, first_hop_checked).await;
        }
        let limit = self.options.max_redirects.unwrap_or(100).min(100);
        let mut request = request;
        let origin = Url::parse(&request.url).ok();
        for hop in 0.. {
            // The first URL is checked by `request_hop` unless already pre-checked;
            // every later hop was checked by the walker below, so it is never resolved twice.
            let response = self
                .request_hop(request.clone(), first_hop_checked || hop > 0)
                .await?;
            let location = response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("location"))
                .map(|(_, value)| value.clone());
            let (true, Some(location)) = ((300..400).contains(&response.status), location) else {
                return Ok(response);
            };
            if hop >= limit {
                return Err(HttpError::new(
                    ErrorKind::InvalidRequest,
                    format!("maximum of {limit} redirects exceeded"),
                ));
            }
            let current = Url::parse(&request.url)
                .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid URL"))?;
            let next = current.join(location.trim()).map_err(|_| {
                HttpError::new(ErrorKind::InvalidRequest, "invalid redirect Location")
            })?;
            validate_hop_url(&next, true)?;
            // Resolve the target once, apply the destination policy and pin the
            // checked addresses for this hop (D-023).
            self.check_hop(&next, true).await?;
            // 303 (and 301/302 for POST) switch to GET without a body.
            let method = request.method.to_ascii_uppercase();
            if response.status == 303 && method != "HEAD"
                || matches!(response.status, 301 | 302) && method == "POST"
            {
                request.method = "GET".into();
                request.body = None;
                request.headers.retain(|name, _| {
                    !name.eq_ignore_ascii_case("content-type")
                        && !name.eq_ignore_ascii_case("content-length")
                });
            }
            // Never forward credentials to a different origin.
            if origin.as_ref().map(Url::origin) != Some(next.origin()) {
                request.headers.retain(|name, _| {
                    !name.eq_ignore_ascii_case("authorization")
                        && !name.eq_ignore_ascii_case("cookie")
                });
            }
            request.url = next.to_string();
        }
        unreachable!("redirect loop always returns")
    }

    async fn request_hop(
        &self,
        request: HttpRequest,
        destination_checked: bool,
    ) -> Result<HttpResponse, HttpError> {
        let url = Url::parse(&request.url)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid URL"))?;
        validate_hop_url(&url, false)?;
        let method = Method::from_bytes(request.method.as_bytes())
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid HTTP method"))?;
        // Policy for servers reachable by other machines (D-014): resolve once,
        // refuse internal addresses and pin what passed, for the first request
        // and every redirect hop (D-023). A hop the walker already checked is
        // not resolved again (D-024).
        if !destination_checked {
            self.check_hop(&url, false).await?;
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
        if self.options.protocol == Protocol::Http3Only && !quic::can_attempt(&self.options, &url) {
            return Err(HttpError::new(
                ErrorKind::UnsupportedProtocol,
                "HTTP/3 only requires HTTPS and a direct, non-proxied connection",
            ));
        }
        if matches!(
            self.options.protocol,
            Protocol::Http3Preferred | Protocol::Http3Only
        ) && quic::can_attempt(&self.options, &url)
        {
            http3_attempted = true;
            let timeout = self.options.http3_probe_timeout.min(self.options.timeout);
            let result = tokio::time::timeout(
                timeout,
                quic::fetch(
                    &self.options,
                    &method,
                    &url,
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
            let index = self
                .options
                .proxy_rotator
                .as_ref()
                .map_or(0, ProxyRotator::next_index);
            let mut builder = self.clients[index]
                .request(method.clone(), url.as_str())
                .headers(headers.clone());
            if let Some(ref body) = request.body {
                builder = builder.body(body.clone());
            }
            let started = Instant::now();
            // The probe measures a separate connection, so its cost is reported
            // next to the request instead of inside it. Opt-in only.
            let probe = match (&self.trace, &trace_meta) {
                (Some(trace), Some((host, port, _))) if trace.probes() => {
                    trace.probe(host, *port).await
                }
                _ => None,
            };
            let sent = Instant::now();

            match builder.send().await {
                Ok(response) => {
                    let headers_at = Instant::now();
                    let status = response.status().as_u16();
                    if self.options.retry_on_status
                        && attempt < max_attempts
                        && self.is_retryable_status(status)
                    {
                        tokio::time::sleep(self.retry_delay(attempt)).await;
                        continue;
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
                    let mut body = Vec::with_capacity(
                        content_length
                            .unwrap_or(0)
                            .min(self.options.max_body_bytes as u64)
                            as usize,
                    );
                    let mut stream = response.bytes_stream();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk
                            .map_err(|error| HttpError::from_wreq(error).with_status(status))?;
                        if chunk.len() > self.options.max_body_bytes.saturating_sub(body.len()) {
                            return Err(HttpError::new(
                                ErrorKind::BodyTooLarge,
                                "response exceeded configured body limit",
                            )
                            .with_status(status));
                        }
                        body.extend_from_slice(&chunk);
                    }
                    if let Some(trace) = &self.trace {
                        trace.request(metrics::Attempt {
                            method: request.method.as_str(),
                            url: &url,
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
                Err(err) => {
                    let error = HttpError::from_wreq(err);
                    if let Some(trace) = &self.trace {
                        trace.request(metrics::Attempt {
                            method: request.method.as_str(),
                            url: &url,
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
                    if attempt == max_attempts || !retry {
                        return Err(error);
                    }
                    last_error = Some(error);
                    tokio::time::sleep(self.retry_delay(attempt)).await;
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| HttpError::new(ErrorKind::Transport, "no HTTP attempts ran")))
    }
}

impl HttpClient {
    fn retry_delay(&self, attempt: u32) -> Duration {
        self.options
            .retry_delay
            .unwrap_or_else(|| retry_delay(attempt))
    }
}

fn retry_delay(attempt: u32) -> Duration {
    Duration::from_millis(50u64.saturating_mul(1u64 << attempt.min(5)))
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

fn emulation(
    profile: &str,
    headers: bool,
    protocol: Protocol,
) -> Result<wreq::Emulation, HttpError> {
    let trimmed = profile.trim();
    let mut normalized = String::with_capacity(trimmed.len());
    for b in trimmed.bytes() {
        if b != b'_' && b != b'-' {
            normalized.push(b.to_ascii_lowercase() as char);
        }
    }
    let key = match normalized.as_str() {
        "chrome" => "chrome149",
        "firefox" => "firefox151",
        "safari" => "safari26",
        "edge" => "edge148",
        "opera" => "opera130",
        other => other,
    };
    let Some(&profile) = profile_map().get(key) else {
        return Err(HttpError::new(
            ErrorKind::InvalidRequest,
            format!("unsupported impersonate profile: {key}"),
        ));
    };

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
    // leaves `orig_headers` empty. Preserve canonical browser header order when
    // browser headers are enabled (only headers present on a request are sent).
    if headers && emu.orig_headers.is_empty() {
        let mut order = OrigHeaderMap::new();
        for name in canonical_header_order(key) {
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

/// Maximum number of leading bytes scanned for an inline HTML `<meta charset>`
/// or `http-equiv` declaration without converting the body into a `String`.
const META_PRESCAN_LIMIT: usize = 2048;

pub(crate) fn header_value_to_string(value: &HeaderValue) -> String {
    match value.to_str() {
        Ok(s) => s.to_owned(),
        Err(_) => String::from_utf8_lossy(value.as_bytes()).into_owned(),
    }
}

/// Zero-allocation ASCII byte scan for `charset=...` within the leading
/// [`META_PRESCAN_LIMIT`] bytes of an HTML response.
fn sniff_meta_charset(body: &[u8]) -> Option<&'static Encoding> {
    let head = &body[..body.len().min(META_PRESCAN_LIMIT)];
    let mut i = 0;
    while i + 8 <= head.len() {
        let rel = head[i..head.len() - 7]
            .iter()
            .position(|&b| b == b'c' || b == b'C')?;
        i += rel;
        let boundary_ok = i == 0 || !(head[i - 1].is_ascii_alphanumeric() || head[i - 1] == b'_');
        if boundary_ok && head[i..i + 7].eq_ignore_ascii_case(b"charset") {
            let mut j = i + 7;
            while j < head.len() && head[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < head.len() && head[j] == b'=' {
                j += 1;
                while j < head.len() && head[j].is_ascii_whitespace() {
                    j += 1;
                }
                while j < head.len() && (head[j] == b'"' || head[j] == b'\'') {
                    j += 1;
                }
                let label_start = j;
                while j < head.len()
                    && (head[j].is_ascii_alphanumeric()
                        || matches!(head[j], b'-' | b'_' | b'.' | b':'))
                {
                    j += 1;
                }
                if j > label_start {
                    if let Some(enc) = Encoding::for_label(&head[label_start..j]) {
                        return Some(enc);
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    None
}

fn resolve_explicit_encoding(
    headers: &[(String, String)],
    body: &[u8],
) -> Option<&'static Encoding> {
    charset_from_headers_ref(headers)
        .and_then(|label| Encoding::for_label(label.trim().trim_matches(['"', '\'']).as_bytes()))
        .or_else(|| sniff_meta_charset(body))
        .or_else(|| Encoding::for_bom(body).map(|(encoding, _)| encoding))
}

/// Zero-copy variant of [`decode_body`]: borrows `body` directly when the
/// resolved encoding is UTF-8 (or unspecified) and the bytes are valid UTF-8.
pub fn decode_body_cow<'a>(
    headers: &[(String, String)],
    body: &'a [u8],
    url: &str,
) -> (Cow<'a, str>, &'static str) {
    let encoding = match resolve_explicit_encoding(headers, body) {
        Some(enc) => enc,
        None => {
            // `Encoding::for_bom` already ran and found no BOM, so we can
            // validate UTF-8 directly without stripping a prefix.
            if let Ok(utf8) = std::str::from_utf8(body) {
                return (Cow::Borrowed(utf8), encoding_rs::UTF_8.name());
            }
            let mut detector = chardetng::EncodingDetector::new();
            detector.feed(body, true);
            detector.guess(tld_hint_bytes(url), true)
        }
    };
    if encoding == encoding_rs::UTF_8 {
        let trimmed = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
        if let Ok(utf8) = std::str::from_utf8(trimmed) {
            return (Cow::Borrowed(utf8), encoding.name());
        }
    }
    let (text, _, _) = encoding.decode(body);
    (text, encoding.name())
}

/// Decode an HTTP body into text, resolving the charset from the response header,
/// an inline `<meta>` declaration in the first 2 KiB, a byte-order mark, valid
/// UTF-8, and finally a statistical guess biased by the URL's top-level domain.
///
/// Returns the decoded text and the name of the encoding that produced it, so
/// callers can report which path fired instead of silently mojibake-ing.
pub fn decode_body(headers: &[(String, String)], body: &[u8], url: &str) -> (String, &'static str) {
    let (text, encoding) = decode_body_cow(headers, body, url);
    (text.into_owned(), encoding)
}

/// Owned-buffer variant of [`decode_body`]: reuses the `Vec<u8>` allocation in
/// place without copying when the response is valid UTF-8 without a BOM.
pub fn decode_body_owned(
    headers: &[(String, String)],
    body: Vec<u8>,
    url: &str,
) -> (String, &'static str) {
    let explicit = resolve_explicit_encoding(headers, &body);
    let can_reuse_utf8 = match explicit {
        None => true,
        Some(enc) => enc == encoding_rs::UTF_8 && !body.starts_with(b"\xEF\xBB\xBF"),
    };
    if can_reuse_utf8 {
        match String::from_utf8(body) {
            Ok(utf8) => return (utf8, encoding_rs::UTF_8.name()),
            Err(err) => {
                let bytes = err.into_bytes();
                let encoding = explicit.unwrap_or_else(|| {
                    let mut detector = chardetng::EncodingDetector::new();
                    detector.feed(&bytes, true);
                    detector.guess(tld_hint_bytes(url), true)
                });
                let (text, _, _) = encoding.decode(&bytes);
                return (text.into_owned(), encoding.name());
            }
        }
    }
    let encoding = explicit.expect("explicit encoding is Some when can_reuse_utf8 is false");
    if encoding == encoding_rs::UTF_8 {
        let trimmed = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&body);
        if let Ok(utf8) = std::str::from_utf8(trimmed) {
            return (utf8.to_owned(), encoding.name());
        }
    }
    let (text, _, _) = encoding.decode(&body);
    (text.into_owned(), encoding.name())
}

fn charset_from_headers_ref(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, value)| {
            value.split(';').find_map(|part| {
                let trimmed = part.trim();
                let prefix = trimmed.get(..8)?;
                prefix
                    .eq_ignore_ascii_case("charset=")
                    .then(|| trimmed[8..].trim())
            })
        })
}

/// The `charset` parameter of the `Content-Type` header, if any. Upstream
/// `ResponseFactory._extract_encoding` reads the same parameter.
pub fn charset_from_headers(headers: &[(String, String)]) -> Option<String> {
    charset_from_headers_ref(headers).map(str::to_owned)
}

/// Zero-copy variant of [`decode_with_label`]: borrows `body` directly when
/// `label` resolves to UTF-8 and the bytes are valid UTF-8.
pub fn decode_with_label_cow<'a>(label: &str, body: &'a [u8]) -> Option<Cow<'a, str>> {
    let encoding = Encoding::for_label(label.trim().trim_matches(['"', '\'']).as_bytes())?;
    if encoding == encoding_rs::UTF_8 {
        let trimmed = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
        if let Ok(utf8) = std::str::from_utf8(trimmed) {
            return Some(Cow::Borrowed(utf8));
        }
    }
    Some(encoding.decode(body).0)
}

/// Decode `body` with an explicit encoding label, which is how upstream
/// `Response(encoding=...)` hands its charset to the parser. Returns `None` for
/// an unknown label so the caller can fall back to charset detection.
pub fn decode_with_label(label: &str, body: &[u8]) -> Option<String> {
    decode_with_label_cow(label, body).map(Cow::into_owned)
}

/// The top-level-domain label of the URL's host, used as a chardetng hint.
fn tld_hint_bytes(url: &str) -> Option<&[u8]> {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next()?
    } else {
        host_port.split(':').next()?
    };
    let label = host.rsplit('.').next()?;
    (!label.is_empty() && label.len() >= 2).then_some(label.as_bytes())
}

#[cfg(test)]
mod stealth_default_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_header_echo_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        req.len(),
                        req
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/")
    }

    // The client adds no referer of its own (D-051): upstream's Google
    // referer belongs to the upstream-compatible `Fetcher` (`FetcherConfig`),
    // and sent on every request it had nytimes refuse pages it serves without.
    #[tokio::test]
    async fn default_options_use_upstream_chrome_and_add_no_referer() {
        let defaults = HttpOptions::default();
        assert_eq!(defaults.impersonate.as_deref(), Some("chrome"));
        assert!(defaults.stealthy_headers);

        let url = spawn_header_echo_server().await;
        let client = HttpClient::new(HttpOptions {
            direct: true,
            retries: 0,
            ..HttpOptions::default()
        })
        .unwrap();
        let res = client.get(&url).await.unwrap();
        let echoed = String::from_utf8_lossy(&res.body).to_ascii_lowercase();
        assert!(
            !echoed.contains("referer:"),
            "the client must not add a referer:\n{echoed}"
        );

        let mut custom = HttpRequest::get(&url);
        custom
            .headers
            .insert("Referer".into(), "https://example.org/from".into());
        let res_custom = client.request(custom).await.unwrap();
        let echoed_custom = String::from_utf8_lossy(&res_custom.body).to_ascii_lowercase();
        assert!(
            echoed_custom.contains("referer: https://example.org/from"),
            "explicit referer was overwritten:\n{echoed_custom}"
        );

        let plain = HttpClient::new(HttpOptions {
            direct: true,
            retries: 0,
            stealthy_headers: false,
            ..HttpOptions::default()
        })
        .unwrap();
        let res_plain = plain.get(&url).await.unwrap();
        let echoed_plain = String::from_utf8_lossy(&res_plain.body).to_ascii_lowercase();
        assert!(
            !echoed_plain.contains("referer:"),
            "referer should be omitted when stealthy_headers=false:\n{echoed_plain}"
        );
    }

    #[test]
    fn tls_classification_distinguishes_cert_verification_from_handshake_failures() {
        for cert_case in [
            "error:1000007d:ssl routines:openssl_internal:certificate_verify_failed",
            "tls error: certificate has expired",
            "ssl error: hostname mismatch for localhost",
            "x509: certificate signed by unknown issuer",
            "self-signed certificate in certificate chain",
        ] {
            let (kind, msg) = classify_wreq_error_chain(cert_case, false, false);
            assert_eq!(kind, ErrorKind::Tls, "case={cert_case}");
            let err = HttpError::new(kind, msg);
            assert!(
                err.is_tls_certificate_error(),
                "expected cert verification error for {cert_case}, got {err:?}"
            );
        }

        for handshake_case in [
            "error:10000410:ssl routines:openssl_internal:sslv3_alert_handshake_failure",
            "error:10000438:ssl routines:openssl_internal:tlsv1_alert_internal_error",
            "tls handshake failed: unexpected eof",
            "ssl connection reset by peer during handshake",
        ] {
            let (kind, msg) = classify_wreq_error_chain(handshake_case, false, false);
            assert_eq!(kind, ErrorKind::Tls, "case={handshake_case}");
            let err = HttpError::new(kind, msg);
            assert!(
                !err.is_tls_certificate_error(),
                "expected handshake failure (not cert error) for {handshake_case}, got {err:?}"
            );
        }
    }
}

#[cfg(test)]
mod decode_perf_tests {
    use super::*;
    use std::borrow::Cow;
    use std::hint::black_box;
    use std::time::Instant;

    #[test]
    fn utf8_fast_path_is_zero_copy_for_cow_and_owned() {
        let html = "<!doctype html><html><head><title>高速テスト</title></head><body><p>Hello UTF-8 世界</p></body></html>";
        let bytes = html.as_bytes();
        let headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];

        // Explicit UTF-8 header: Cow::Borrowed pointing directly into `bytes`.
        let (cow_hdr, enc_hdr) = decode_body_cow(&headers, bytes, "https://example.com/");
        assert_eq!(enc_hdr, "UTF-8");
        assert!(matches!(cow_hdr, Cow::Borrowed(_)));
        assert_eq!(cow_hdr.as_ptr(), bytes.as_ptr());
        assert_eq!(cow_hdr.as_ref(), html);

        // Unspecified charset + valid UTF-8: Cow::Borrowed zero-copy.
        let (cow_none, enc_none) = decode_body_cow(&[], bytes, "https://example.com/");
        assert_eq!(enc_none, "UTF-8");
        assert!(matches!(cow_none, Cow::Borrowed(_)));
        assert_eq!(cow_none.as_ptr(), bytes.as_ptr());
        assert_eq!(cow_none.as_ref(), html);

        // UTF-8 BOM: strips BOM and borrows the remainder without copying.
        let mut with_bom = Vec::with_capacity(3 + bytes.len());
        with_bom.extend_from_slice(b"\xEF\xBB\xBF");
        with_bom.extend_from_slice(bytes);
        let (cow_bom, enc_bom) = decode_body_cow(&[], &with_bom, "https://example.com/");
        assert_eq!(enc_bom, "UTF-8");
        assert!(matches!(cow_bom, Cow::Borrowed(_)));
        assert_eq!(cow_bom.as_ptr(), with_bom[3..].as_ptr());
        assert_eq!(cow_bom.as_ref(), html);

        // Owned buffer reuse: pointer stays identical (zero allocation / zero copy).
        let owned_buf = html.as_bytes().to_vec();
        let orig_ptr = owned_buf.as_ptr();
        let (owned_text, enc_owned) =
            decode_body_owned(&headers, owned_buf, "https://example.com/");
        assert_eq!(enc_owned, "UTF-8");
        assert_eq!(owned_text.as_ptr(), orig_ptr);
        assert_eq!(owned_text, html);

        // Explicit label fast path.
        let labeled = decode_with_label_cow("UTF-8", bytes).expect("utf-8 label");
        assert!(matches!(labeled, Cow::Borrowed(_)));
        assert_eq!(labeled.as_ptr(), bytes.as_ptr());
    }

    #[test]
    fn meta_prescan_handles_charsets_and_respects_bound() {
        // Shift_JIS via <meta http-equiv="Content-Type" content="text/html; charset=Shift_JIS">
        let sjis_html = "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset = Shift_JIS\"></head><body>日本語シフトJIS</body></html>";
        let (sjis_bytes, _, _) = encoding_rs::SHIFT_JIS.encode(sjis_html);
        let (decoded, enc) = decode_body(&[], &sjis_bytes, "https://example.jp/");
        assert_eq!(enc, "Shift_JIS");
        assert_eq!(decoded, sjis_html);

        // EUC-JP after a decoy empty charset="" in an inline script.
        let euc_html = "<html><head><script>var charset='';</script><meta charset='EUC-JP'></head><body>日本語EUC-JP</body></html>";
        let (euc_bytes, _, _) = encoding_rs::EUC_JP.encode(euc_html);
        let (decoded, enc) = decode_body(&[], &euc_bytes, "https://example.jp/");
        assert_eq!(enc, "EUC-JP");
        assert_eq!(decoded, euc_html);

        // GBK via <meta charset="gbk">
        let gbk_html = "<html><head><meta charset=\"gbk\"></head><body>中文编码测试</body></html>";
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode(gbk_html);
        let (decoded, enc) = decode_body(&[], &gbk_bytes, "https://example.cn/");
        assert_eq!(enc, "GBK");
        assert_eq!(decoded, gbk_html);

        // ISO-8859-1 (maps to windows-1252 per WHATWG Encoding Standard).
        let latin1_html =
            "<html><head><meta charset=\"iso-8859-1\"></head><body>Caf\u{00E9}</body></html>";
        let (latin1_bytes, _, _) = encoding_rs::WINDOWS_1252.encode(latin1_html);
        let (decoded, enc) = decode_body(&[], &latin1_bytes, "https://example.fr/");
        assert_eq!(enc, "windows-1252");
        assert_eq!(decoded, latin1_html);

        // A `<meta charset="Shift_JIS">` placed past META_PRESCAN_LIMIT (2048 bytes)
        // must be ignored by the bounded prescan, letting valid UTF-8 take the fast path.
        let mut late_meta = String::with_capacity(META_PRESCAN_LIMIT + 256);
        late_meta.push_str("<html><head><!-- ");
        late_meta.push_str(&"x".repeat(META_PRESCAN_LIMIT + 64));
        late_meta.push_str(" --><meta charset=\"Shift_JIS\"></head><body>UTF-8本文</body></html>");
        let (cow, enc) = decode_body_cow(&[], late_meta.as_bytes(), "https://example.com/");
        assert_eq!(enc, "UTF-8");
        assert!(matches!(cow, Cow::Borrowed(_)));
        assert_eq!(cow.as_ref(), late_meta);
    }

    #[test]
    fn microbench_fast_utf8_vs_non_utf8_charsets_parity() {
        let mut sample = String::with_capacity(64 * 1024);
        sample.push_str("<!doctype html><html><head><title>Bench</title></head><body>");
        while sample.len() < 60 * 1024 {
            sample.push_str(
                "<p>RustScrapling高速デコード検証: 日本語とASCIIの混在テキスト 0123456789.</p>",
            );
        }
        sample.push_str("</body></html>");

        let utf8_bytes = sample.as_bytes();
        let mut utf8_bom_bytes = Vec::with_capacity(3 + utf8_bytes.len());
        utf8_bom_bytes.extend_from_slice(b"\xEF\xBB\xBF");
        utf8_bom_bytes.extend_from_slice(utf8_bytes);

        let (sjis_bytes, _, _) = encoding_rs::SHIFT_JIS.encode(&sample);
        let (euc_bytes, _, _) = encoding_rs::EUC_JP.encode(&sample);

        let utf8_headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
        let sjis_headers = vec![("Content-Type".into(), "text/html; charset=Shift_JIS".into())];
        let euc_headers = vec![("Content-Type".into(), "text/html; charset=EUC-JP".into())];

        // Parity check against reference encoding_rs::Encoding::decode.
        let (ref_utf8, _, _) = encoding_rs::UTF_8.decode(utf8_bytes);
        let (ref_bom, _, _) = encoding_rs::UTF_8.decode(&utf8_bom_bytes);
        let (ref_sjis, _, _) = encoding_rs::SHIFT_JIS.decode(&sjis_bytes);
        let (ref_euc, _, _) = encoding_rs::EUC_JP.decode(&euc_bytes);

        let (fast_utf8, enc) = decode_body_cow(&utf8_headers, utf8_bytes, "https://example.jp/");
        assert_eq!(enc, "UTF-8");
        assert_eq!(fast_utf8.as_ref(), ref_utf8.as_ref());

        let (fast_bom, enc) = decode_body_cow(&[], &utf8_bom_bytes, "https://example.jp/");
        assert_eq!(enc, "UTF-8");
        assert_eq!(fast_bom.as_ref(), ref_bom.as_ref());

        let (dec_sjis, enc) = decode_body_cow(&sjis_headers, &sjis_bytes, "https://example.jp/");
        assert_eq!(enc, "Shift_JIS");
        assert_eq!(dec_sjis.as_ref(), ref_sjis.as_ref());

        let (dec_euc, enc) = decode_body_cow(&euc_headers, &euc_bytes, "https://example.jp/");
        assert_eq!(enc, "EUC-JP");
        assert_eq!(dec_euc.as_ref(), ref_euc.as_ref());

        // Timing harness (kept small so `cargo test` stays fast).
        const ITERS: usize = 200;
        let t0 = Instant::now();
        for _ in 0..ITERS {
            let (out, _) = decode_body_cow(
                black_box(&utf8_headers),
                black_box(utf8_bytes),
                "https://example.jp/",
            );
            black_box(out.len());
        }
        let utf8_fast_elapsed = t0.elapsed();

        let t1 = Instant::now();
        for _ in 0..ITERS {
            let (out, _) = decode_body_cow(
                black_box(&[]),
                black_box(&utf8_bom_bytes),
                "https://example.jp/",
            );
            black_box(out.len());
        }
        let bom_elapsed = t1.elapsed();

        let t2 = Instant::now();
        for _ in 0..ITERS {
            let (out, _) = decode_body_cow(
                black_box(&sjis_headers),
                black_box(&sjis_bytes),
                "https://example.jp/",
            );
            black_box(out.len());
        }
        let sjis_elapsed = t2.elapsed();

        let t3 = Instant::now();
        for _ in 0..ITERS {
            let (out, _) = decode_body_cow(
                black_box(&euc_headers),
                black_box(&euc_bytes),
                "https://example.jp/",
            );
            black_box(out.len());
        }
        let euc_elapsed = t3.elapsed();

        eprintln!(
            "[decode microbench {ITERS}x ~60KiB] utf8_zero_copy={utf8_fast_elapsed:?} utf8_bom={bom_elapsed:?} shift_jis={sjis_elapsed:?} euc_jp={euc_elapsed:?}"
        );
    }
}
