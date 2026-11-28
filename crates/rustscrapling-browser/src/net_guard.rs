//! Browser egress guard (D-027).
//!
//! The MCP destination policy (D-014, D-023, D-024) used to inspect only the
//! first URL handed to a browser. Everything the browser fetched afterwards —
//! a redirect it follows itself, an `<img>`/`<iframe>`, a `fetch()` from page
//! JavaScript, a `location=` assignment — reached the network without a
//! destination check, and the one check that did run resolved the name
//! separately from the browser, so a rebinding answer could be checked as
//! public and dialled as loopback.
//!
//! [`NetGuard`] closes both gaps by putting a loopback HTTP proxy in front of
//! the browser. The browser is launched with that proxy as its only egress
//! (Chrome also loses its implicit loopback bypass), so every request — main
//! document, redirect hop, subresource, worker, WebSocket — arrives here as a
//! `CONNECT` authority or an absolute-form request line. The guard resolves
//! that host **once**, refuses the request when any answer is internal (unless
//! the host is explicitly allowed), and dials exactly the addresses it
//! checked. The browser's own resolver is never consulted for a destination,
//! which is the D-023 invariant applied to the browser.
//!
//! Refused hosts are recorded (host names only, no paths or queries) so the
//! caller can turn "the page tried to reach an internal address" into a typed
//! policy error instead of a silent empty page.
//!
//! Limits of this mechanism are documented in `docs/THREAT_MODEL.md` and
//! D-027: the guard covers what the browser sends through its network stack
//! (HTTP/1.1, HTTP/2 and WebSocket via the proxy, TLS inside a `CONNECT`
//! tunnel). It cannot inspect plaintext inside a tunnel, so redirect policy
//! for HTTPS still applies per origin (each hop is a new `CONNECT`), and
//! non-proxied transports are disabled by the launch flags the caller adds.

use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::transport::BrowserError;

/// Largest request head the proxy accepts before refusing the connection.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Time a client has to send a complete request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Time one checked address has to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Refused host names kept for the caller; a page cannot grow this without
/// bound.
const MAX_BLOCKED_HOSTS: usize = 32;

/// Boxed future returned by [`DestinationResolver`].
pub type GuardResolving = Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, String>> + Send>>;

/// Host-name resolution for the guard.
///
/// Implemented by [`SystemResolver`] in production and by test doubles that
/// answer differently on each query, which is how DNS rebinding is reproduced
/// without a DNS server.
pub trait DestinationResolver: Send + Sync + 'static {
    /// Resolve `host` for a destination port. Addresses may carry any port;
    /// the request's port always wins.
    fn resolve(&self, host: &str, port: u16) -> GuardResolving;
}

/// The resolver used by [`NetGuard::new`].
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemResolver;

impl DestinationResolver for SystemResolver {
    fn resolve(&self, host: &str, port: u16) -> GuardResolving {
        let host = host.to_owned();
        Box::pin(async move {
            let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                .await
                .map_err(|_| format!("could not resolve {host}"))?
                .collect();
            Ok(addresses)
        })
    }
}

/// Answers whether one resolved address is internal.
///
/// The MCP server implements this with
/// `rustscrapling_http::is_internal_address`, so the browser and the HTTP
/// layer classify destinations with one rule. The browser crate does not
/// depend on `rustscrapling-http` (that would rewrite `Cargo.lock`), which is
/// why the predicate is injected rather than imported.
pub trait AddressPolicy: Send + Sync + 'static {
    /// `true` when `address` is loopback, private, link-local, or otherwise
    /// not a public destination the policy may reach.
    fn is_internal(&self, address: IpAddr) -> bool;
}

impl<F> AddressPolicy for F
where
    F: Fn(IpAddr) -> bool + Send + Sync + 'static,
{
    fn is_internal(&self, address: IpAddr) -> bool {
        self(address)
    }
}

/// Checked-destination guard: the policy, the resolver and the record of
/// refused hosts.
///
/// Cloning shares the record, so a clone taken before [`NetGuard::start`] sees
/// the same refused hosts as the running proxy.
#[derive(Clone)]
pub struct NetGuard {
    resolver: Arc<dyn DestinationResolver>,
    policy: Arc<dyn AddressPolicy>,
    allowed_hosts: Vec<String>,
    blocked: Arc<Mutex<Vec<String>>>,
}

impl fmt::Debug for NetGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetGuard")
            .field("allowed_hosts", &self.allowed_hosts)
            .field("blocked", &self.blocked_hosts())
            .finish_non_exhaustive()
    }
}

impl NetGuard {
    /// A guard with the system resolver and no allowed hosts.
    pub fn new(policy: Arc<dyn AddressPolicy>) -> Self {
        Self {
            resolver: Arc::new(SystemResolver),
            policy,
            allowed_hosts: Vec::new(),
            blocked: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Resolve destinations with `resolver` instead of the system resolver.
    #[must_use]
    pub fn with_resolver(mut self, resolver: Arc<dyn DestinationResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    /// Exempt `hosts` from the internal-address check.
    ///
    /// Allowed hosts are still resolved once and pinned: the exemption covers
    /// the classification only, exactly like the HTTP layer's
    /// `allowed_internal_hosts` (D-023).
    #[must_use]
    pub fn with_allowed_hosts<I, S>(mut self, hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for host in hosts {
            let host = normalize_host(host.as_ref());
            if !host.is_empty() && !self.allowed_hosts.contains(&host) {
                self.allowed_hosts.push(host);
            }
        }
        self
    }

    /// Host names refused so far, oldest first.
    pub fn blocked_hosts(&self) -> Vec<String> {
        self.blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Resolve `host` once, refuse internal answers, and return the addresses
    /// the caller must dial.
    ///
    /// The returned addresses are the checked ones; callers never resolve the
    /// name again (D-023 applied to the browser).
    pub async fn check(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        let host = normalize_host(host);
        if host.is_empty() {
            return Err("the request has no destination host".to_owned());
        }
        let allowed = self.allowed_hosts.iter().any(|entry| *entry == host);
        let addresses = match host.parse::<IpAddr>() {
            Ok(address) => vec![SocketAddr::new(address, port)],
            Err(_) => {
                let addresses = self.resolver.resolve(&host, port).await?;
                if addresses.is_empty() {
                    return Err(format!("could not resolve {host}"));
                }
                addresses
            }
        };
        if !allowed
            && addresses
                .iter()
                .any(|address| self.policy.is_internal(address.ip()))
        {
            self.record_blocked(&host);
            return Err(format!(
                "{host} is a loopback/private/internal address; this policy only reaches public destinations"
            ));
        }
        Ok(addresses)
    }

    fn record_blocked(&self, host: &str) {
        if host.is_empty() {
            return;
        }
        let mut blocked = self
            .blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if blocked.iter().any(|entry| entry == host) || blocked.len() >= MAX_BLOCKED_HOSTS {
            return;
        }
        blocked.push(host.to_owned());
    }

    /// Bind the loopback proxy that enforces this guard.
    ///
    /// The listener is bound to `127.0.0.1` on a kernel-assigned port and stops
    /// when the returned handle is dropped.
    pub async fn start(self) -> Result<RunningNetGuard, BrowserError> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| BrowserError::Io(error.to_string()))?;
        let port = listener
            .local_addr()
            .map_err(|error| BrowserError::Io(error.to_string()))?
            .port();
        let blocked = Arc::clone(&self.blocked);
        let guard = Arc::new(self);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let guard = Arc::clone(&guard);
                tokio::spawn(async move { guard.serve(stream).await });
            }
        });
        Ok(RunningNetGuard {
            port,
            blocked,
            task,
        })
    }

    async fn serve(self: Arc<Self>, mut stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let Ok(Some((head, tail))) = read_head(&mut stream).await else {
            return;
        };
        let Some((method, target, _version)) = parse_request_line(&head) else {
            respond(&mut stream, 400).await;
            return;
        };
        if method.eq_ignore_ascii_case("CONNECT") {
            self.tunnel(stream, &target).await;
        } else {
            self.forward(stream, &head, &tail, &method, &target).await;
        }
    }

    /// `CONNECT host:port`: check, dial the checked address, then relay the
    /// tunnel (TLS for HTTPS/WSS stays opaque, as it must).
    async fn tunnel(self: &Arc<Self>, mut stream: TcpStream, target: &str) {
        let Some((host, port)) = split_authority(target) else {
            respond(&mut stream, 400).await;
            return;
        };
        let addresses = match self.check(&host, port).await {
            Ok(addresses) => addresses,
            Err(_) => {
                respond(&mut stream, 403).await;
                return;
            }
        };
        let upstream = match dial(&addresses, port).await {
            Ok(upstream) => upstream,
            Err(_) => {
                respond(&mut stream, 502).await;
                return;
            }
        };
        if stream
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .is_err()
        {
            return;
        }
        relay(stream, upstream).await;
    }

    /// Absolute-form request (`GET http://host/path HTTP/1.1`): check, dial,
    /// rewrite the target to origin form and relay.
    ///
    /// HTTP/1.1 connection pools are keyed by origin, so every request on one
    /// relayed connection addresses the origin that was checked when the
    /// connection was opened; a new origin means a new connection and a new
    /// check.
    async fn forward(
        self: &Arc<Self>,
        mut stream: TcpStream,
        head: &[u8],
        tail: &[u8],
        method: &str,
        target: &str,
    ) {
        let Ok(url) = url::Url::parse(target) else {
            respond(&mut stream, 400).await;
            return;
        };
        if !matches!(url.scheme(), "http" | "ws") {
            respond(&mut stream, 400).await;
            return;
        }
        let Some(host) = url.host_str().map(normalize_host) else {
            respond(&mut stream, 400).await;
            return;
        };
        let port = url.port_or_known_default().unwrap_or(80);
        let addresses = match self.check(&host, port).await {
            Ok(addresses) => addresses,
            Err(_) => {
                respond(&mut stream, 403).await;
                return;
            }
        };
        let mut upstream = match dial(&addresses, port).await {
            Ok(upstream) => upstream,
            Err(_) => {
                respond(&mut stream, 502).await;
                return;
            }
        };
        let mut origin_form = url.path().to_owned();
        if origin_form.is_empty() {
            origin_form.push('/');
        }
        if let Some(query) = url.query() {
            origin_form.push('?');
            origin_form.push_str(query);
        }
        let rewritten = rewrite_head(head, method, &origin_form);
        if upstream.write_all(&rewritten).await.is_err() || upstream.write_all(tail).await.is_err()
        {
            return;
        }
        relay(stream, upstream).await;
    }
}

/// A running loopback proxy bound to one [`NetGuard`].
///
/// Dropping the handle aborts the listener; requests already relayed end with
/// their connections.
pub struct RunningNetGuard {
    port: u16,
    blocked: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl RunningNetGuard {
    /// The loopback port the proxy listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// `host:port`, the value of Chrome's `--proxy-server`.
    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// `http://host:port`, the value of Obscura's `--proxy`.
    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Host names the guard refused, oldest first.
    pub fn blocked_hosts(&self) -> Vec<String> {
        self.blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Take the refused host names, leaving the record empty.
    pub fn take_blocked_hosts(&self) -> Vec<String> {
        let mut blocked = self
            .blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *blocked)
    }
}

impl fmt::Debug for RunningNetGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunningNetGuard")
            .field("port", &self.port)
            .field("blocked_hosts", &self.blocked_hosts())
            .finish()
    }
}

impl Drop for RunningNetGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// `host` without IPv6 brackets, trailing dot or uppercase.
///
/// The HTTP layer compares allowlists through
/// `rustscrapling_http::normalize_host`; this is the same rule, kept here
/// because the browser crate cannot depend on that crate (D-027).
fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.');
    let host = host.strip_prefix('[').unwrap_or(host);
    let host = host.strip_suffix(']').unwrap_or(host);
    host.to_ascii_lowercase()
}

/// Split `CONNECT`'s `host:port` authority.
///
/// A missing port is 443, which is what a browser means by a bare authority.
fn split_authority(authority: &str) -> Option<(String, u16)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest.split_once(']')?;
        let port = match rest.strip_prefix(':') {
            Some(port) => port.parse().ok()?,
            None => 443,
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, port.parse().ok()?),
            None => (authority, 443),
        }
    };
    let host = normalize_host(host);
    if host.is_empty() {
        return None;
    }
    Some((host, port))
}

fn parse_request_line(head: &[u8]) -> Option<(String, String, String)> {
    let end = head.iter().position(|byte| *byte == b'\n')?;
    let line = String::from_utf8_lossy(&head[..end]);
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let version = parts.next().unwrap_or("HTTP/1.1").to_owned();
    Some((method, target, version))
}

/// Replace the absolute-form request line with the origin form and drop
/// proxy-only headers, so the upstream sees an ordinary request.
fn rewrite_head(head: &[u8], method: &str, origin_form: &str) -> Vec<u8> {
    let mut output = Vec::with_capacity(head.len());
    let mut first = true;
    for line in head.split_inclusive(|byte| *byte == b'\n') {
        if first {
            first = false;
            output.extend_from_slice(method.as_bytes());
            output.push(b' ');
            output.extend_from_slice(origin_form.as_bytes());
            output.extend_from_slice(b" HTTP/1.1\r\n");
            continue;
        }
        let name_end = line
            .iter()
            .position(|byte| *byte == b':')
            .unwrap_or(line.len());
        let name = String::from_utf8_lossy(&line[..name_end]);
        if name.eq_ignore_ascii_case("proxy-connection")
            || name.eq_ignore_ascii_case("proxy-authorization")
        {
            continue;
        }
        output.extend_from_slice(line);
    }
    output
}

/// Read one request head, returning the head and any bytes that followed it.
async fn read_head(stream: &mut TcpStream) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let tail = buffer.split_off(end + 4);
            return Ok(Some((buffer, tail)));
        }
        if buffer.len() >= MAX_HEAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "request head is too large",
            ));
        }
        let count = match tokio::time::timeout(HEAD_TIMEOUT, stream.read(&mut chunk)).await {
            Ok(Ok(count)) => count,
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "request head timed out",
                ))
            }
        };
        if count == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..count]);
    }
}

async fn respond(stream: &mut TcpStream, status: u16) {
    let (reason, body) = match status {
        400 => ("Bad Request", "malformed proxy request"),
        403 => ("Forbidden", "destination refused by policy"),
        _ => ("Bad Gateway", "destination unreachable"),
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

/// Connect to the checked addresses in order, never the name (D-023).
async fn dial(addresses: &[SocketAddr], port: u16) -> Result<TcpStream, io::Error> {
    let mut last = None;
    for address in addresses {
        let target = SocketAddr::new(address.ip(), port);
        match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(target)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Ok(Err(error)) => last = Some(error),
            Err(_) => {
                last = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "destination connect timed out",
                ))
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no address")))
}

async fn relay(mut client: TcpStream, mut upstream: TcpStream) {
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_matches_the_http_layer_rule() {
        assert_eq!(normalize_host("[::1]"), "::1");
        assert_eq!(normalize_host("[::1]."), "::1");
        assert_eq!(normalize_host("EXAMPLE.com."), "example.com");
        assert_eq!(normalize_host("  example.com  "), "example.com");
    }

    #[test]
    fn allowed_hosts_are_normalized_and_deduplicated() {
        let guard = NetGuard::new(Arc::new(|address: IpAddr| address.is_loopback()))
            .with_allowed_hosts(["Fixtures.Test.", "[::1]", "fixtures.test", ""]);
        assert_eq!(guard.allowed_hosts, vec!["fixtures.test", "::1"]);
    }

    #[test]
    fn authorities_split_for_ipv4_ipv6_and_bare_hosts() {
        assert_eq!(
            split_authority("127.0.0.2:8080"),
            Some(("127.0.0.2".to_owned(), 8080))
        );
        assert_eq!(
            split_authority("[::1]:8443"),
            Some(("::1".to_owned(), 8443))
        );
        assert_eq!(
            split_authority("example.test"),
            Some(("example.test".to_owned(), 443))
        );
        assert_eq!(split_authority(":80"), None);
        assert_eq!(split_authority("example.test:port"), None);
        assert_eq!(split_authority(""), None);
    }

    #[test]
    fn request_lines_are_parsed_leniently() {
        assert_eq!(
            parse_request_line(b"GET http://example.test/ HTTP/1.1\r\nHost: x\r\n\r\n"),
            Some((
                "GET".to_owned(),
                "http://example.test/".to_owned(),
                "HTTP/1.1".to_owned()
            ))
        );
        assert_eq!(parse_request_line(b"\r\n\r\n"), None);
    }

    #[test]
    fn absolute_form_heads_are_rewritten_to_origin_form() {
        let head = b"GET http://host.test:8080/a?b=1 HTTP/1.1\r\nHost: host.test:8080\r\nProxy-Connection: keep-alive\r\nProxy-Authorization: Basic c2VjcmV0\r\nAccept: */*\r\n\r\n";
        let rewritten = rewrite_head(head, "GET", "/a?b=1");
        assert_eq!(
            String::from_utf8(rewritten).unwrap(),
            "GET /a?b=1 HTTP/1.1\r\nHost: host.test:8080\r\nAccept: */*\r\n\r\n"
        );
    }

    #[test]
    fn refused_hosts_are_recorded_once_and_bounded() {
        let guard = NetGuard::new(Arc::new(|address: IpAddr| address.is_loopback()));
        for _ in 0..3 {
            guard.record_blocked("127.0.0.2");
        }
        for index in 0..MAX_BLOCKED_HOSTS + 5 {
            guard.record_blocked(&format!("host{index}.test"));
        }
        let blocked = guard.blocked_hosts();
        assert_eq!(blocked[0], "127.0.0.2");
        assert_eq!(blocked.len(), MAX_BLOCKED_HOSTS);
    }

    #[tokio::test]
    async fn literal_internal_addresses_are_refused_without_resolving() {
        let guard = NetGuard::new(Arc::new(|address: IpAddr| address.is_loopback()));
        let error = guard.check("127.0.0.2", 80).await.unwrap_err();
        assert!(error.contains("127.0.0.2"), "{error}");
        assert_eq!(guard.blocked_hosts(), vec!["127.0.0.2"]);
        let allowed = NetGuard::new(Arc::new(|address: IpAddr| address.is_loopback()))
            .with_allowed_hosts(["127.0.0.1"]);
        assert_eq!(
            allowed.check("[::1]", 81).await,
            Err("::1 is a loopback/private/internal address; this policy only reaches public destinations".to_owned()),
            "the bracket form is the same destination, and ::1 is not allowlisted here"
        );
        assert_eq!(allowed.check("127.0.0.1", 81).await.unwrap().len(), 1);
    }
}
