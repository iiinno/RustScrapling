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
//! ## Resource limits
//!
//! A hostile page can fire subresources in a loop, so the proxy is a shared
//! resource and propounds its own ceilings (review of D-027, medium):
//!
//! - [`MAX_CONCURRENT_CONNECTIONS`] connections are served at once; the next
//!   one is refused with `503 Service Unavailable` before a relay task or an
//!   upstream socket exists.
//! - A relayed connection is closed after [`RELAY_IDLE_TIMEOUT`] without a
//!   byte in either direction, and unconditionally after
//!   [`RELAY_MAX_LIFETIME`].
//! - One dial spends at most [`DIAL_BUDGET`] across every checked address, so
//!   a name that resolves to many hanging addresses cannot hold a request
//!   open for `answers × CONNECT_TIMEOUT`.
//!
//! ## Who may use the proxy
//!
//! Linux loopback is shared by every user of the host, so the listen address
//! alone does not identify the browser the guard was started for:
//!
//! - Every accepted connection is checked against the owner of the peer's own
//!   socket (`/proc/net/tcp` on Linux: the `uid` column of the socket whose
//!   local address is the peer we accepted). Linux does not implement
//!   `SO_PEERCRED` for TCP — it answers with an all-zero `ucred` — so the table
//!   lookup is the working equivalent. Other platforms have none here
//!   (documented in `docs/THREAT_MODEL.md`).
//! - [`NetGuard::with_proxy_token`] additionally requires a per-guard random
//!   token in `Proxy-Authorization` (407, `Proxy-Authenticate: Basic`, constant
//!   time compare). It is offered for callers whose client can send proxy
//!   credentials; neither shipped launch path does: Chrome's `--proxy-server`
//!   cannot carry credentials at all, and the pinned Obscura v0.2.7 stealth
//!   build does not send `Proxy-Authorization` for a plain-http request even
//!   when its `--proxy` URL has userinfo (measured in CI: the guard answered
//!   407). Both therefore rely on the owner gate above, which the token cannot
//!   improve on for a same-uid process (D-027).
//!
//! Limits of this mechanism are documented in `docs/THREAT_MODEL.md` and
//! D-027: the guard covers what the browser sends through its network stack
//! (HTTP/1.1, HTTP/2 and WebSocket via the proxy, TLS inside a `CONNECT`
//! tunnel). It cannot inspect plaintext inside a tunnel, so redirect policy
//! for HTTPS still applies per origin (each hop is a new `CONNECT`), and
//! non-proxied transports are disabled by the launch flags the caller adds.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::ad_domains::is_ad_domain;
use crate::proxy::base64;
use crate::transport::BrowserError;

/// Largest request head the proxy accepts before refusing the connection.
const MAX_HEAD_BYTES: usize = 64 * 1024;
/// Time a client has to send a complete request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Time one checked address has to accept a connection.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Total time one dial may spend across every checked address (review of
/// D-027: answers × per-address timeout would otherwise be unbounded).
const DIAL_BUDGET: Duration = Duration::from_secs(30);
/// Connections the guard serves at once. A page can open subresource
/// connections in a loop, so this is the ceiling on relay tasks and sockets.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 256;
/// A relayed connection is closed after this long without traffic.
pub const RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Hard ceiling on one relayed connection's lifetime, idle or busy.
pub const RELAY_MAX_LIFETIME: Duration = Duration::from_secs(15 * 60);
/// How often a running relay re-checks its idle and lifetime budgets.
const RELAY_POLL: Duration = Duration::from_secs(2);
/// Buffer for one relay direction (16 KiB matches the TLS record ceiling and
/// keeps Peak RSS 4x lower under concurrent subresource tunnels).
const RELAY_BUFFER_BYTES: usize = 16 * 1024;
/// Refused host names kept for the caller; a page cannot grow this without
/// bound. The record is a sliding window over the newest refusals so that a
/// flood of distinct names cannot hide the refusal that made a call fail.
const MAX_BLOCKED_HOSTS: usize = 32;
/// User name of the proxy credential the guard accepts.
const AUTH_USER: &str = "rustscrapling";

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

/// Time budgets for relayed connections and dialling.
///
/// [`Default`] is the production policy ([`RELAY_IDLE_TIMEOUT`],
/// [`RELAY_MAX_LIFETIME`], [`DIAL_BUDGET`]). A caller may shorten them; the
/// regression tests do, so the timeout paths are exercised in seconds instead
/// of minutes.
#[derive(Clone, Copy, Debug)]
pub struct RelayLimits {
    /// Close a relayed connection after this long without traffic.
    pub idle: Duration,
    /// Hard ceiling on one relayed connection's lifetime.
    pub lifetime: Duration,
    /// Total time one dial may spend across every checked address.
    pub dial: Duration,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            idle: RELAY_IDLE_TIMEOUT,
            lifetime: RELAY_MAX_LIFETIME,
            dial: DIAL_BUDGET,
        }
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
    allowed_hosts_set: Arc<HashSet<String>>,
    /// When true, block built-in ad/tracker domains (and their subdomains) in
    /// O(1) via right-to-left domain-suffix lookup against `AD_DOMAIN_SET`.
    block_ads: bool,
    /// When true, block non-essential renderer assets (fonts, media, large
    /// binary/3D archives, analytics/beacons) via zero-alloc URL/resource-type
    /// matching while preserving scripts/XHR/fetch needed for SPA hydration.
    block_non_essential_assets: bool,
    /// Optional custom blocked domains (and their subdomains), normalized to
    /// lowercase without leading/trailing dots, checked in O(1).
    blocked_domains: Arc<HashSet<String>>,
    /// True if `blocked_domains` contains any single-label hostname (no `.`).
    blocked_domains_has_single_label: bool,
    /// Length bounds of `blocked_domains` entries so out-of-range suffixes skip
    /// `HashSet` hashing altogether.
    blocked_domains_min_len: usize,
    blocked_domains_max_len: usize,
    blocked: Arc<Mutex<Vec<String>>>,
    limits: RelayLimits,
    /// Require [`NetGuard`]'s per-guard token in `Proxy-Authorization`.
    require_token: bool,
    /// Set by [`NetGuard::start`]: the guard's own listener, which is never a
    /// dial target even when its host is allowlisted.
    listener: Arc<OnceLock<SocketAddr>>,
    /// The token of a started guard; `None` unless `require_token` was set.
    token: Option<GuardToken>,
    /// Live relayed connections, so tests can wait for the ceiling to be
    /// reached (or released) instead of racing the accept loop.
    active: Arc<AtomicUsize>,
}

/// A guard's random proxy credential.
#[derive(Clone)]
struct GuardToken {
    /// The secret part of the `user:secret` pair.
    secret: String,
    /// The full `Proxy-Authorization` value the proxy accepts.
    header: String,
}

impl fmt::Debug for GuardToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print the secret: `Debug` output ends up in logs.
        f.write_str("GuardToken(<redacted>)")
    }
}

impl fmt::Debug for NetGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetGuard")
            .field("allowed_hosts", &self.allowed_hosts)
            .field("blocked", &self.blocked_hosts())
            .field("limits", &self.limits)
            .field("require_token", &self.require_token)
            .finish_non_exhaustive()
    }
}

/// A relayed-connection slot: releases the semaphore permit and keeps the
/// live-connection count in step when the relay task ends.
struct PermitGuard {
    _permit: tokio::sync::OwnedSemaphorePermit,
    active: Arc<AtomicUsize>,
}

impl Drop for PermitGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }
}

impl NetGuard {
    /// A guard with the system resolver and no allowed hosts.
    pub fn new(policy: Arc<dyn AddressPolicy>) -> Self {
        Self {
            resolver: Arc::new(SystemResolver),
            policy,
            allowed_hosts: Vec::new(),
            allowed_hosts_set: Arc::new(HashSet::new()),
            block_ads: false,
            block_non_essential_assets: false,
            blocked_domains: Arc::new(HashSet::new()),
            blocked_domains_has_single_label: false,
            blocked_domains_min_len: usize::MAX,
            blocked_domains_max_len: 0,
            blocked: Arc::new(Mutex::new(Vec::new())),
            limits: RelayLimits::default(),
            require_token: false,
            listener: Arc::new(OnceLock::new()),
            token: None,
            active: Arc::new(AtomicUsize::new(0)),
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
        let mut set = (*self.allowed_hosts_set).clone();
        for host in hosts {
            let host = normalize_host(host.as_ref());
            if !host.is_empty() && set.insert(host.clone()) {
                self.allowed_hosts.push(host);
            }
        }
        self.allowed_hosts_set = Arc::new(set);
        self
    }

    /// Enable or disable O(1) blocking of the built-in ad/tracker domain list
    /// (and all of their subdomains) at the guard layer.
    #[must_use]
    pub fn with_block_ads(mut self, block_ads: bool) -> Self {
        self.block_ads = block_ads;
        self
    }

    /// Enable or disable zero-alloc blocking of non-essential renderer assets
    /// (fonts, media, large binary/3D archives, analytics/beacons) while
    /// preserving scripts, XHR, fetch, and challenge URLs needed for hydration.
    #[must_use]
    pub fn with_block_non_essential_assets(mut self, enabled: bool) -> Self {
        self.block_non_essential_assets = enabled;
        self
    }

    /// Block `domains` (and all of their subdomains) in O(1) before DNS
    /// resolution or dialing.
    #[must_use]
    pub fn with_blocked_domains<I, S>(mut self, domains: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut set = (*self.blocked_domains).clone();
        for domain in domains {
            let normalized = normalize_domain_rule(domain.as_ref());
            if !normalized.is_empty() {
                let len = normalized.len();
                if len < self.blocked_domains_min_len {
                    self.blocked_domains_min_len = len;
                }
                if len > self.blocked_domains_max_len {
                    self.blocked_domains_max_len = len;
                }
                if !normalized.contains('.') {
                    self.blocked_domains_has_single_label = true;
                }
                set.insert(normalized);
            }
        }
        self.blocked_domains = Arc::new(set);
        self
    }

    /// Fast internal suffix lookup for a host that is already lowercased and
    /// stripped of leading/trailing dots and IPv6 brackets.
    #[inline]
    fn is_normalized_domain_blocked(&self, host: &str) -> bool {
        if !self.block_ads && self.blocked_domains.is_empty() {
            return false;
        }
        let check_single = self.blocked_domains_has_single_label;
        let block_ads = self.block_ads;
        let custom = &self.blocked_domains;
        let min_len = self.blocked_domains_min_len;
        let max_len = self.blocked_domains_max_len;
        let has_custom = max_len > 0;
        walk_suffixes_rtl(host, check_single, &mut |suffix| {
            (block_ads && is_ad_domain(suffix))
                || (has_custom
                    && suffix.len() >= min_len
                    && suffix.len() <= max_len
                    && custom.contains(suffix))
        })
    }

    /// Zero-allocation O(1) check whether `host` matches the built-in ad list
    /// (when `block_ads` is enabled) or any custom blocked domain (exact match
    /// or subdomain).
    #[inline]
    pub fn is_domain_blocked(&self, host: &str) -> bool {
        if !self.block_ads && self.blocked_domains.is_empty() {
            return false;
        }
        let check_single = self.blocked_domains_has_single_label;
        let block_ads = self.block_ads;
        let custom = &self.blocked_domains;
        let min_len = self.blocked_domains_min_len;
        let max_len = self.blocked_domains_max_len;
        let has_custom = max_len > 0;
        host_matches_normalized_suffixes(host, check_single, |suffix| {
            (block_ads && is_ad_domain(suffix))
                || (has_custom
                    && suffix.len() >= min_len
                    && suffix.len() <= max_len
                    && custom.contains(suffix))
        })
    }

    /// Zero-allocation O(1) check whether `url`'s host matches the guard's
    /// ad-block or custom blocked-domain rules without invoking `Url::parse`.
    #[inline]
    pub fn is_url_blocked(&self, url: &str) -> bool {
        if !self.block_ads && self.blocked_domains.is_empty() {
            return false;
        }
        let Some(host) = extract_url_host(url) else {
            return false;
        };
        self.is_domain_blocked(host)
    }

    /// Combined zero-allocation request gate checking ad/custom domain rules
    /// and (when enabled) non-essential resource-diet rules (fonts, media,
    /// large non-essential assets, analytics/beacons), while preserving
    /// challenge endpoints and scripts/XHR/fetch required for SPA hydration.
    #[inline]
    pub fn should_block_request(&self, url: &str, resource_type: Option<&str>) -> bool {
        if is_challenge_or_hydration_exempt_url(url) {
            return false;
        }
        if self.is_url_blocked(url) {
            return true;
        }
        self.block_non_essential_assets && is_non_essential_resource(url, resource_type)
    }

    /// Shorten the relay and dial budgets (see [`RelayLimits`]).
    #[must_use]
    pub fn with_relay_limits(mut self, limits: RelayLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Require a fresh random token on every connection to the started proxy.
    ///
    /// For clients whose proxy configuration can carry credentials. The
    /// browser launches in this crate do not use it (Chrome cannot send proxy
    /// credentials; the pinned Obscura build does not send them for
    /// plain-http requests), so they rely on the peer-owner gate instead.
    #[must_use]
    pub fn with_proxy_token(mut self) -> Self {
        self.require_token = true;
        self
    }

    /// Host names refused so far, oldest first (at most 32, newest kept).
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
    /// name again (D-023 applied to the browser). The guard's own listener is
    /// refused here as well, allowlisted or not: a page that discovers the
    /// proxy port could otherwise make the guard dial itself and hold the
    /// sockets open.
    pub async fn check(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
        let mut stack_buf = [0u8; 256];
        let heap_buf;
        let host = if is_normalized_host(host) {
            host
        } else {
            let trimmed = trim_host_decorations(host);
            if trimmed.len() <= stack_buf.len() && trimmed.is_ascii() {
                for (dst, &src) in stack_buf.iter_mut().zip(trimmed.as_bytes()) {
                    *dst = src.to_ascii_lowercase();
                }
                // SAFETY: `trimmed` is ASCII and `to_ascii_lowercase` preserves ASCII/UTF-8.
                std::str::from_utf8(&stack_buf[..trimmed.len()]).unwrap_or_default()
            } else {
                heap_buf = trimmed.to_ascii_lowercase();
                heap_buf.as_str()
            }
        };
        if host.is_empty() {
            return Err("the request has no destination host".to_owned());
        }
        if self.is_normalized_domain_blocked(host) {
            self.record_blocked(host);
            return Err(format!("{host} is blocked by domain policy"));
        }
        let allowed = !self.allowed_hosts_set.is_empty() && self.allowed_hosts_set.contains(host);
        let host_bytes = host.as_bytes();
        let looks_like_ip = host_bytes[0].is_ascii_digit() || host_bytes.contains(&b':');
        let addresses = if looks_like_ip {
            match host.parse::<IpAddr>() {
                Ok(address) => vec![SocketAddr::new(address, port)],
                Err(_) => {
                    let addresses = self.resolver.resolve(host, port).await?;
                    if addresses.is_empty() {
                        return Err(format!("could not resolve {host}"));
                    }
                    addresses
                }
            }
        } else {
            let addresses = self.resolver.resolve(host, port).await?;
            if addresses.is_empty() {
                return Err(format!("could not resolve {host}"));
            }
            addresses
        };
        if let Some(&listener) = self.listener.get() {
            if addresses
                .iter()
                .any(|address| SocketAddr::new(address.ip(), port) == listener)
            {
                // Not recorded as a refused destination: the host may be a
                // perfectly good fixture origin on another port, and reporting
                // it would turn every later call into a policy error.
                return Err("the request targets the guard's own listener".to_owned());
            }
        }
        if !allowed
            && addresses
                .iter()
                .any(|address| self.policy.is_internal(address.ip()))
        {
            self.record_blocked(host);
            return Err(format!(
                "{host} is a loopback/private/internal address; this policy only reaches public destinations"
            ));
        }
        Ok(addresses)
    }

    /// Record a refused host, keeping the newest [`MAX_BLOCKED_HOSTS`].
    ///
    /// The record is what turns "the page tried to reach an internal address"
    /// into a typed error, so it must not stop recording once it is full: a
    /// page that refuses 33 distinct names would otherwise leave an empty
    /// record and be reported as a successful empty page.
    fn record_blocked(&self, host: &str) {
        if host.is_empty() {
            return;
        }
        let mut blocked = self
            .blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if blocked.iter().any(|entry| entry == host) {
            return;
        }
        if blocked.len() >= MAX_BLOCKED_HOSTS {
            blocked.remove(0);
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
        let local = listener
            .local_addr()
            .map_err(|error| BrowserError::Io(error.to_string()))?;
        let token = self.require_token.then(GuardToken::random);
        let credential = token.as_ref().map(|token| token.secret.clone());
        let mut guard = self;
        let _ = guard.listener.set(local);
        guard.token = token;
        let port = local.port();
        let blocked = Arc::clone(&guard.blocked);
        let limits = guard.limits;
        let guard = Arc::new(guard);
        let active = Arc::clone(&guard.active);
        let active_handle = Arc::clone(&guard.active);
        let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let permit = match Arc::clone(&permits).try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        // At the ceiling: no relay task, no upstream socket,
                        // just a typed refusal and a closed connection.
                        tokio::spawn(async move {
                            let mut stream = stream;
                            respond(&mut stream, 503).await;
                        });
                        continue;
                    }
                };
                active.fetch_add(1, Ordering::Relaxed);
                let permit = PermitGuard {
                    _permit: permit,
                    active: Arc::clone(&active),
                };
                let guard = Arc::clone(&guard);
                tokio::spawn(async move {
                    let _permit = permit;
                    guard.serve(stream, limits).await;
                });
            }
        });
        Ok(RunningNetGuard {
            port,
            blocked,
            credential,
            active: active_handle,
            task,
        })
    }

    async fn serve(self: Arc<Self>, mut stream: TcpStream, limits: RelayLimits) {
        // Linux loopback is shared by every user of the host: only the uid
        // that owns the guard may use it. Unforgeable, and checked before the
        // request is even read. `/proc/net/tcp` is generated per read, in
        // chunks: while many sockets open and close (a loaded runner, a page
        // with many connections) a socket can be skipped between two chunks.
        // A *miss* is re-read with a growing pause, about 0.26 s in all, before
        // the gate closes; 12 ms was not enough on CI. A definite other-uid
        // match is refused at once. Fail-closed stands either way.
        let mut pause = Duration::from_millis(1);
        let same_user = loop {
            match peer_gate(&stream) {
                PeerGate::SameUser => break true,
                PeerGate::OtherUser => break false,
                PeerGate::Unknown if pause > UID_LOOKUP_MAX_PAUSE => break false,
                PeerGate::Unknown => {
                    tokio::time::sleep(pause).await;
                    pause *= 2;
                }
            }
        };
        if !same_user {
            respond(&mut stream, 403).await;
            return;
        }
        let _ = stream.set_nodelay(true);
        let Ok(Some((head, tail))) = read_head(&mut stream).await else {
            return;
        };
        if !self.authorized(&head) {
            respond(&mut stream, 407).await;
            return;
        }
        let Some((method, target, _version)) = parse_request_line_borrowed(&head) else {
            respond(&mut stream, 400).await;
            return;
        };
        if method.eq_ignore_ascii_case("CONNECT") {
            self.tunnel(stream, target, limits).await;
        } else {
            self.forward(stream, &head, &tail, method, target, limits)
                .await;
        }
    }

    /// Whether `head` carries the token this guard requires.
    ///
    /// A guard without a token accepts every request that passed the uid gate.
    fn authorized(&self, head: &[u8]) -> bool {
        let Some(token) = &self.token else {
            return true;
        };
        let expected = token.header.as_bytes();
        for line in head.split_inclusive(|byte| *byte == b'\n') {
            let Some(colon) = line.iter().position(|byte| *byte == b':') else {
                continue;
            };
            if !line[..colon].eq_ignore_ascii_case(b"proxy-authorization") {
                continue;
            }
            // The value after the single separating space is what the token
            // compares against; only the line ending is removed here, because
            // the credential itself is compared byte for byte.
            let mut value = &line[colon + 1..];
            if let Some(stripped) = value.strip_prefix(b" ") {
                value = stripped;
            }
            if let Some(stripped) = value.strip_suffix(b"\n") {
                value = stripped;
            }
            if let Some(stripped) = value.strip_suffix(b"\r") {
                value = stripped;
            }
            return constant_time_eq(value, expected);
        }
        false
    }

    /// `CONNECT host:port`: check, dial the checked address, then relay the
    /// tunnel (TLS for HTTPS/WSS stays opaque, as it must).
    async fn tunnel(self: &Arc<Self>, mut stream: TcpStream, target: &str, limits: RelayLimits) {
        let Some((host, port)) = split_authority_borrowed(target) else {
            respond(&mut stream, 400).await;
            return;
        };
        let addresses = match self.check(host, port).await {
            Ok(addresses) => addresses,
            Err(_) => {
                respond(&mut stream, 403).await;
                return;
            }
        };
        let upstream = match dial(&addresses, port, limits.dial).await {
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
        relay(stream, upstream, limits).await;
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
        limits: RelayLimits,
    ) {
        if self.block_non_essential_assets
            && !is_challenge_or_hydration_exempt_url(target)
            && is_non_essential_resource(target, None)
        {
            respond(&mut stream, 403).await;
            return;
        }
        let Ok(url) = url::Url::parse(target) else {
            respond(&mut stream, 400).await;
            return;
        };
        if !matches!(url.scheme(), "http" | "ws") {
            respond(&mut stream, 400).await;
            return;
        }
        let Some(host) = url.host_str() else {
            respond(&mut stream, 400).await;
            return;
        };
        let port = url.port_or_known_default().unwrap_or(80);
        let addresses = match self.check(host, port).await {
            Ok(addresses) => addresses,
            Err(_) => {
                respond(&mut stream, 403).await;
                return;
            }
        };
        let mut upstream = match dial(&addresses, port, limits.dial).await {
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
        relay(stream, upstream, limits).await;
    }
}

/// A running loopback proxy bound to one [`NetGuard`].
///
/// Dropping the handle aborts the listener; requests already relayed end with
/// their connections.
pub struct RunningNetGuard {
    port: u16,
    blocked: Arc<Mutex<Vec<String>>>,
    /// The secret of the token this proxy demands, when it demands one.
    credential: Option<String>,
    /// Live relayed connections (see [`NetGuard`]'s `active`).
    active: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl RunningNetGuard {
    /// The loopback port the proxy listens on.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Live relayed connections, for tests that wait on the ceiling.
    pub fn active_connections(&self) -> usize {
        self.active.load(Ordering::Relaxed)
    }

    /// `host:port`, the value of Chrome's `--proxy-server`.
    pub fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// `http://host:port`, the value of Obscura's `--proxy`.
    ///
    /// A guard started with [`NetGuard::with_proxy_token`] puts the generated
    /// credential in the URL's userinfo instead, so the client sends it as
    /// `Proxy-Authorization`. Prefer an environment variable over argv for
    /// that form: argv is readable by every local user.
    pub fn endpoint(&self) -> String {
        match &self.credential {
            Some(secret) => format!("http://{AUTH_USER}:{secret}@127.0.0.1:{}", self.port),
            None => format!("http://127.0.0.1:{}", self.port),
        }
    }

    /// Host names the guard refused, oldest first (at most 32, newest kept).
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

    /// Whether the proxy demands `Proxy-Authorization` (407 otherwise).
    pub fn requires_authorization(&self) -> bool {
        self.credential.is_some()
    }
}

impl fmt::Debug for RunningNetGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunningNetGuard")
            .field("port", &self.port)
            .field("blocked_hosts", &self.blocked_hosts())
            .field("requires_authorization", &self.requires_authorization())
            .finish()
    }
}

impl Drop for RunningNetGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl GuardToken {
    /// A fresh `user:secret` credential with 32 random bytes of secret.
    fn random() -> Self {
        let secret = random_secret();
        Self {
            header: format!(
                "Basic {}",
                base64(format!("{AUTH_USER}:{secret}").as_bytes())
            ),
            secret,
        }
    }
}

/// 32 random bytes as hex, from `/dev/urandom`.
///
/// Where that is unavailable (non-Linux hosts) the value is time- and
/// pid-derived: it still separates concurrent guards, but it is not a secret
/// there. On those platforms the peer-owner gate does not exist either, which
/// `docs/THREAT_MODEL.md` records.
fn random_secret() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 32];
    let read = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !read {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        let mut state = nanos ^ (u64::from(std::process::id()) << 32);
        for chunk in bytes.chunks_mut(8) {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            chunk.copy_from_slice(&state.to_le_bytes()[..chunk.len()]);
        }
    }
    hex(&bytes)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Compare two byte strings without an early return on the first difference.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

/// Longest pause between two reads of the peer's uid; the pauses double from
/// 1 ms (1 + 2 + ... + 128 ms, about 0.26 s, before the gate closes).
const UID_LOOKUP_MAX_PAUSE: Duration = Duration::from_millis(128);

/// The uid gate's verdict for a single lookup.
enum PeerGate {
    SameUser,
    /// The peer's socket row carries another uid: a definite refusal.
    OtherUser,
    /// The peer's row was not found in `/proc/net/tcp` (or the peer address is
    /// unavailable): a transient miss on a loaded host, worth re-reading.
    Unknown,
}

#[cfg(target_os = "linux")]
fn peer_gate(stream: &TcpStream) -> PeerGate {
    let (Ok(peer), Ok(guard)) = (stream.peer_addr(), stream.local_addr()) else {
        return PeerGate::Unknown;
    };
    match peer_socket_uid(peer, guard) {
        Some(uid) if uid == current_uid() => PeerGate::SameUser,
        Some(_) => PeerGate::OtherUser,
        None => PeerGate::Unknown,
    }
}

/// No portable peer-credential equivalent outside Linux; documented in
/// `docs/THREAT_MODEL.md`.
#[cfg(not(target_os = "linux"))]
fn peer_gate(_stream: &TcpStream) -> PeerGate {
    PeerGate::SameUser
}

#[cfg(target_os = "linux")]
fn current_uid() -> u32 {
    // SAFETY: `getuid` has no preconditions and cannot fail.
    unsafe { getuid() }
}

// Declared directly instead of through the `libc` crate: adding a dependency
// would change `Cargo.lock` for one function that libc already links.
#[cfg(target_os = "linux")]
extern "C" {
    fn getuid() -> u32;
}

/// Owner uid of the client socket of the connection from `peer` to `guard`.
///
/// Linux does not implement `SO_PEERCRED` for TCP sockets (it answers with an
/// all-zero `ucred`), so the peer's own socket is looked up in `/proc/net/tcp`:
/// its `local_address` is the loopback address and ephemeral port we accepted,
/// its `rem_address` is the guard's listener, and its `uid` column is the uid
/// that created it. The guard only listens on `127.0.0.1`, so an IPv6 peer
/// cannot be one of its clients.
#[cfg(target_os = "linux")]
fn peer_socket_uid(peer: SocketAddr, guard: SocketAddr) -> Option<u32> {
    let (SocketAddr::V4(peer), SocketAddr::V4(guard)) = (peer, guard) else {
        return None;
    };
    let table = match std::fs::read_to_string("/proc/net/tcp") {
        Ok(table) => table,
        Err(error) => {
            eprintln!("net_guard: /proc/net/tcp read failed: {error}");
            return None;
        }
    };
    let uid = uid_in_table(&table, peer, guard);
    if uid.is_none() {
        eprintln!(
            "net_guard: uid row not found for {} among {} tcp rows",
            proc_address(peer),
            table.lines().count().saturating_sub(1)
        );
    }
    uid
}

/// TCP state `TIME_WAIT` in `/proc/net/tcp`.
#[cfg(target_os = "linux")]
const TCP_TIME_WAIT: &str = "06";

/// The uid in the `/proc/net/tcp` row of the socket at `peer` connected to
/// `guard`. Matching the local address alone is not enough: an earlier
/// connection from the same ephemeral port can linger in `TIME_WAIT`, and
/// such a row has no owner (uid 0), so taking it refused the guard's own
/// clients as another user. Both addresses are matched, and `TIME_WAIT`
/// rows are skipped.
#[cfg(target_os = "linux")]
fn uid_in_table(
    table: &str,
    peer: std::net::SocketAddrV4,
    guard: std::net::SocketAddrV4,
) -> Option<u32> {
    let local_buf = proc_address_bytes(peer);
    let remote_buf = proc_address_bytes(guard);
    let local = std::str::from_utf8(&local_buf).ok()?;
    let remote = std::str::from_utf8(&remote_buf).ok()?;
    for line in table.lines().skip(1) {
        let mut fields = line.split_ascii_whitespace();
        let (Some(_sl), Some(local_addr), Some(rem_addr), Some(state)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if local_addr != local || rem_addr != remote || state == TCP_TIME_WAIT {
            continue;
        }
        // Columns after st: tx_queue:rx_queue, tr:tm->when, retrnsmt, uid.
        return fields.nth(3).and_then(|uid| uid.parse().ok());
    }
    None
}

/// An IPv4 socket address as `/proc/net/tcp` prints it, formatted into a
/// 13-byte stack buffer with zero heap allocation.
#[cfg(target_os = "linux")]
fn proc_address_bytes(address: std::net::SocketAddrV4) -> [u8; 13] {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let ip = u32::from_le_bytes(address.ip().octets());
    let port = address.port();
    let mut out = [0u8; 13];
    for i in 0..8 {
        out[i] = HEX[((ip >> ((7 - i) * 4)) & 0xf) as usize];
    }
    out[8] = b':';
    for i in 0..4 {
        out[9 + i] = HEX[((port >> ((3 - i) * 4)) & 0xf) as usize];
    }
    out
}

/// An IPv4 socket address as `/proc/net/tcp` prints it: the address as a
/// little-endian 32-bit hex number, then the port in hex.
#[cfg(target_os = "linux")]
fn proc_address(address: std::net::SocketAddrV4) -> String {
    let buf = proc_address_bytes(address);
    std::str::from_utf8(&buf).unwrap_or_default().to_owned()
}

/// `host` without IPv6 brackets, trailing dot or uppercase.
///
/// The HTTP layer compares allowlists through
/// `rustscrapling_http::normalize_host`; this is the same rule, kept here
/// because the browser crate cannot depend on that crate (D-027).
#[inline]
fn is_normalized_host(host: &str) -> bool {
    !host.is_empty()
        && !host.starts_with('[')
        && !host.ends_with(']')
        && !host.ends_with('.')
        && host
            .bytes()
            .all(|b| !b.is_ascii_uppercase() && !b.is_ascii_whitespace())
}

#[inline]
fn trim_host_decorations(host: &str) -> &str {
    let host = host.trim().trim_end_matches('.');
    let host = host.strip_prefix('[').unwrap_or(host);
    host.strip_suffix(']').unwrap_or(host)
}

fn normalize_host(host: &str) -> String {
    trim_host_decorations(host).to_ascii_lowercase()
}

fn normalize_domain_rule(domain: &str) -> String {
    domain
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// Zero-allocation O(1) check whether `host` matches any built-in ad/tracker
/// domain in [`crate::AD_DOMAINS`] or any subdomain thereof, walking `.`
/// labels from right to left without heap allocation.
#[inline]
pub fn is_ad_domain_or_subdomain(host: &str) -> bool {
    host_matches_normalized_suffixes(host, false, is_ad_domain)
}

/// Walk `.` labels of `host` from right to left without heap allocation
/// (lowercasing into a 256-byte stack buffer when uppercase ASCII is present)
/// and invoke `lookup` on each candidate domain suffix.
#[inline]
pub(crate) fn host_matches_normalized_suffixes<F>(
    host: &str,
    check_single_label: bool,
    mut lookup: F,
) -> bool
where
    F: FnMut(&str) -> bool,
{
    let host = trim_host_decorations(host).trim_start_matches('.');
    if host.is_empty() {
        return false;
    }
    let bytes = host.as_bytes();
    if !bytes.iter().any(u8::is_ascii_uppercase) {
        return walk_suffixes_rtl(host, check_single_label, &mut lookup);
    }
    if bytes.len() <= 256 && host.is_ascii() {
        let mut stack_buf = [0u8; 256];
        for (dst, &src) in stack_buf.iter_mut().zip(bytes) {
            *dst = src.to_ascii_lowercase();
        }
        if let Ok(lower) = std::str::from_utf8(&stack_buf[..bytes.len()]) {
            return walk_suffixes_rtl(lower, check_single_label, &mut lookup);
        }
    }
    let lower = host.to_ascii_lowercase();
    walk_suffixes_rtl(&lower, check_single_label, &mut lookup)
}

#[inline]
fn walk_suffixes_rtl<F>(host: &str, check_single_label: bool, lookup: &mut F) -> bool
where
    F: FnMut(&str) -> bool,
{
    let bytes = host.as_bytes();
    let Some(last_dot) = bytes.iter().rposition(|&b| b == b'.') else {
        return check_single_label && lookup(host);
    };
    if check_single_label && lookup(&host[last_dot + 1..]) {
        return true;
    }
    let mut i = last_dot;
    while i > 0 {
        i -= 1;
        if bytes[i] == b'.' && lookup(&host[i + 1..]) {
            return true;
        }
    }
    lookup(host)
}

/// Extract the host slice from an absolute URL (`scheme://[user@]host[:port]/...`)
/// without allocating or calling `url::Url::parse`.
#[inline]
fn extract_url_host(url: &str) -> Option<&str> {
    let rest = if let Some(after) = url.strip_prefix("https://") {
        after
    } else if let Some(after) = url.strip_prefix("http://") {
        after
    } else {
        let scheme_end = url.find("://")?;
        &url[scheme_end + 3..]
    };
    let rest_bytes = rest.as_bytes();
    let mut auth_end = rest_bytes.len();
    for (i, &b) in rest_bytes.iter().enumerate() {
        if b == b'/' || b == b'?' || b == b'#' {
            auth_end = i;
            break;
        }
    }
    let authority = &rest[..auth_end];
    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    let host = if host_port.starts_with('[') {
        match host_port.find(']') {
            Some(end) => &host_port[1..end],
            None => host_port,
        }
    } else {
        match host_port.rfind(':') {
            Some(colon) => &host_port[..colon],
            None => host_port,
        }
    };
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// Extract the path slice of an absolute or relative URL (stopping at `?` or `#`)
/// without allocating.
#[inline]
fn extract_url_path(url: &str) -> &str {
    let after_scheme = if let Some(after) = url.strip_prefix("https://") {
        after
    } else if let Some(after) = url.strip_prefix("http://") {
        after
    } else if let Some(pos) = url.find("://") {
        &url[pos + 3..]
    } else {
        url
    };
    let bytes = after_scheme.as_bytes();
    let mut path_start = None;
    let mut path_end = bytes.len();
    for (i, &b) in bytes.iter().enumerate() {
        if path_start.is_none() {
            if b == b'/' {
                path_start = Some(i);
            } else if b == b'?' || b == b'#' {
                return "";
            }
        } else if b == b'?' || b == b'#' {
            path_end = i;
            break;
        }
    }
    match path_start {
        Some(start) => &after_scheme[start..path_end],
        None => "",
    }
}

#[inline]
fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    let n = needle_lower.len();
    if n == 0 {
        return true;
    }
    if haystack.len() < n {
        return false;
    }
    let first = needle_lower[0];
    let limit = haystack.len() - n;
    let mut i = 0;
    while i <= limit {
        if (haystack[i] | 0x20) == first && haystack[i..i + n].eq_ignore_ascii_case(needle_lower) {
            return true;
        }
        i += 1;
    }
    false
}

/// Zero-allocation check whether `url` belongs to a bot-challenge or
/// anti-abuse verification flow (Cloudflare Turnstile, hCaptcha, reCAPTCHA,
/// Arkose, DataDome, Incapsula, PerimeterX) that must never be blocked.
#[inline]
pub fn is_challenge_or_hydration_exempt_url(url: &str) -> bool {
    let bytes = url.as_bytes();
    if bytes.len() < 8 {
        return false;
    }
    let scan = if let Some(after) = bytes.strip_prefix(b"https://") {
        after
    } else if let Some(after) = bytes.strip_prefix(b"http://") {
        after
    } else {
        bytes
    };
    let mut i = 0;
    while i < scan.len() {
        let b = scan[i];
        if b == b'/' {
            if i + 9 <= scan.len() && scan[i..i + 9].eq_ignore_ascii_case(b"/cdn-cgi/") {
                return true;
            }
        } else if b == b'_' {
            if i + 19 <= scan.len() && scan[i..i + 19].eq_ignore_ascii_case(b"_incapsula_resource")
            {
                return true;
            }
        } else {
            match b | 0x20 {
                b'c' if (i + 25 <= scan.len()
                    && scan[i..i + 25].eq_ignore_ascii_case(b"challenges.cloudflare.com"))
                    || (i + 20 <= scan.len()
                        && scan[i..i + 20].eq_ignore_ascii_case(b"captcha-delivery.com")) =>
                {
                    return true;
                }
                b't' if i + 9 <= scan.len()
                    && scan[i..i + 9].eq_ignore_ascii_case(b"turnstile") =>
                {
                    return true;
                }
                b'h' if i + 8 <= scan.len() && scan[i..i + 8].eq_ignore_ascii_case(b"hcaptcha") => {
                    return true;
                }
                b'r' if i + 9 <= scan.len()
                    && scan[i..i + 9].eq_ignore_ascii_case(b"recaptcha") =>
                {
                    return true;
                }
                b'a' if i + 10 <= scan.len()
                    && scan[i..i + 10].eq_ignore_ascii_case(b"arkoselabs") =>
                {
                    return true;
                }
                b'd' if i + 8 <= scan.len() && scan[i..i + 8].eq_ignore_ascii_case(b"datadome") => {
                    return true;
                }
                b'p' if i + 10 <= scan.len()
                    && scan[i..i + 10].eq_ignore_ascii_case(b"perimeterx") =>
                {
                    return true;
                }
                _ => {}
            }
        }
        i += 1;
    }
    false
}

/// Zero-allocation check for analytics/beacon URL path patterns that are safe
/// to drop even on XHR/Fetch/Script subresources.
#[inline]
fn is_analytics_beacon_path(path: &[u8]) -> bool {
    if path.len() < 7 {
        return false;
    }
    let mut i = 0;
    while i < path.len() {
        if path[i] == b'/' && i + 2 < path.len() {
            let tail = &path[i..];
            let next = tail[1];
            if next == b'_' {
                if tail.len() >= 10 && tail[..10].eq_ignore_ascii_case(b"/__utm.gif") {
                    return true;
                }
            } else {
                match next | 0x20 {
                    b'g' if tail.len() >= 10 && tail[..10].eq_ignore_ascii_case(b"/g/collect") => {
                        return true;
                    }
                    b'j' if tail.len() >= 10 && tail[..10].eq_ignore_ascii_case(b"/j/collect") => {
                        return true;
                    }
                    b'r' if tail.len() >= 10 && tail[..10].eq_ignore_ascii_case(b"/r/collect") => {
                        return true;
                    }
                    b'p' if (tail.len() >= 8 && tail[..8].eq_ignore_ascii_case(b"/pagead/"))
                        || (tail.len() >= 10 && tail[..10].eq_ignore_ascii_case(b"/pixel.gif")) =>
                    {
                        return true;
                    }
                    b't' if (tail.len() >= 9 && tail[..9].eq_ignore_ascii_case(b"/trackimp"))
                        || (tail.len() >= 10 && tail[..10].eq_ignore_ascii_case(b"/telemetry")) =>
                    {
                        return true;
                    }
                    b'b' if tail.len() >= 7 && tail[..7].eq_ignore_ascii_case(b"/beacon") => {
                        return true;
                    }
                    b'v' if tail.len() >= 8 && tail[..8].eq_ignore_ascii_case(b"/v1/ping") => {
                        return true;
                    }
                    b'a' if tail.len() >= 16
                        && tail[..16].eq_ignore_ascii_case(b"/ads/measurement") =>
                    {
                        return true;
                    }
                    _ => {}
                }
            }
        }
        i += 1;
    }
    false
}

/// Zero-allocation check whether `path` ends with a non-essential font, media,
/// or large binary/3D/archive extension (case-insensitive ASCII, no alloc).
#[inline]
fn has_non_essential_asset_extension(path: &[u8]) -> bool {
    let Some(dot) = path.iter().rposition(|&b| b == b'.') else {
        return false;
    };
    let ext = &path[dot + 1..];
    if ext.len() < 2 || ext.len() > 5 || ext.contains(&b'/') {
        return false;
    }
    let mut lower = [0u8; 5];
    for (dst, &src) in lower.iter_mut().zip(ext) {
        *dst = src.to_ascii_lowercase();
    }
    matches!(
        &lower[..ext.len()],
        // Web fonts (Skia/FreeType glyph caches & font decoding RSS)
        b"woff2"
            | b"woff"
            | b"ttf"
            | b"otf"
            | b"eot"
            // Audio/video media streams (FFmpeg/Mojo demuxer & decoder RSS)
            | b"mp4"
            | b"m4v"
            | b"m4a"
            | b"webm"
            | b"ogv"
            | b"ogg"
            | b"mp3"
            | b"wav"
            | b"flac"
            | b"aac"
            | b"m3u8"
            | b"mpd"
            | b"avi"
            | b"mov"
            | b"mkv"
            // Large non-essential 3D/binary/archive payloads
            | b"glb"
            | b"gltf"
            | b"usdz"
            | b"fbx"
            | b"obj"
            | b"zip"
            | b"tar"
            | b"gz"
            | b"dmg"
            | b"exe"
            | b"iso"
            | b"apk"
    )
}

/// Zero-allocation resource-diet classifier for renderer memory reduction.
///
/// Drops fonts, media, large non-essential binary/3D archives, and
/// analytics/beacon endpoints while preserving `Document`, `Stylesheet`,
/// `WebSocket`, `EventSource`, and `Script`/`XHR`/`Fetch` required for SPA
/// hydration (as well as all challenge/Turnstile endpoints).
#[inline]
pub fn is_non_essential_resource(url: &str, resource_type: Option<&str>) -> bool {
    if is_challenge_or_hydration_exempt_url(url) {
        return false;
    }
    if let Some(rt) = resource_type {
        // Ultra-fast length + ASCII case-insensitive dispatch on CDP ResourceType.
        match rt.len() {
            4 if rt.eq_ignore_ascii_case("Font") || rt.eq_ignore_ascii_case("Ping") => {
                return true;
            }
            5 if rt.eq_ignore_ascii_case("Media") => return true,
            6 if rt.eq_ignore_ascii_case("Beacon") => return true,
            8 if rt.eq_ignore_ascii_case("Manifest") => return true,
            9 if rt.eq_ignore_ascii_case("CSPReport") || rt.eq_ignore_ascii_case("TextTrack") => {
                return true;
            }
            8 if rt.eq_ignore_ascii_case("Document") => return false,
            9 if rt.eq_ignore_ascii_case("WebSocket") => return false,
            10 if rt.eq_ignore_ascii_case("Stylesheet") => return false,
            11 if rt.eq_ignore_ascii_case("EventSource") => return false,
            // Preserve scripts/XHR/Fetch needed for SPA hydration; only drop
            // explicit analytics/beacon collection endpoints.
            3 if rt.eq_ignore_ascii_case("XHR") => {
                let path = extract_url_path(url).as_bytes();
                return is_analytics_beacon_path(path);
            }
            5 if rt.eq_ignore_ascii_case("Fetch") => {
                let path = extract_url_path(url).as_bytes();
                return is_analytics_beacon_path(path);
            }
            6 if rt.eq_ignore_ascii_case("Script") => {
                let path = extract_url_path(url).as_bytes();
                return is_analytics_beacon_path(path);
            }
            _ => {}
        }
    }
    let path = extract_url_path(url).as_bytes();
    has_non_essential_asset_extension(path)
        || is_analytics_beacon_path(path)
        || contains_ascii_ci(path, b"/collect?v=")
}

/// Zero-allocation split of `CONNECT`'s `host:port` authority.
///
/// A missing port is 443, which is what a browser means by a bare authority.
fn split_authority_borrowed(authority: &str) -> Option<(&str, u16)> {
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
    let host = trim_host_decorations(host);
    if host.is_empty() {
        return None;
    }
    Some((host, port))
}

/// Split `CONNECT`'s `host:port` authority.
///
/// A missing port is 443, which is what a browser means by a bare authority.
#[cfg(test)]
fn split_authority(authority: &str) -> Option<(String, u16)> {
    let (host, port) = split_authority_borrowed(authority)?;
    Some((host.to_ascii_lowercase(), port))
}

fn parse_request_line_borrowed(head: &[u8]) -> Option<(&str, &str, &str)> {
    let end = head.iter().position(|byte| *byte == b'\n')?;
    let line = std::str::from_utf8(&head[..end]).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next().unwrap_or("HTTP/1.1");
    Some((method, target, version))
}

#[cfg(test)]
fn parse_request_line(head: &[u8]) -> Option<(String, String, String)> {
    let (method, target, version) = parse_request_line_borrowed(head)?;
    Some((method.to_owned(), target.to_owned(), version.to_owned()))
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
        let name = &line[..name_end];
        if name.eq_ignore_ascii_case(b"proxy-connection")
            || name.eq_ignore_ascii_case(b"proxy-authorization")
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
    let mut scan_from = 0usize;
    loop {
        if buffer.len() >= 4 {
            if let Some(rel) = buffer[scan_from..]
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            {
                let end = scan_from + rel;
                let tail = buffer.split_off(end + 4);
                return Ok(Some((buffer, tail)));
            }
            scan_from = buffer.len().saturating_sub(3);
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
                ));
            }
        };
        if count == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..count]);
    }
}

const RESP_400: &[u8] = b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 23\r\nConnection: close\r\n\r\nmalformed proxy request";
const RESP_403: &[u8] = b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 29\r\nConnection: close\r\n\r\ndestination refused by policy";
const RESP_407: &[u8] = b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Type: text/plain; charset=utf-8\r\nProxy-Authenticate: Basic realm=\"rustscrapling-net-guard\"\r\nContent-Length: 25\r\nConnection: close\r\n\r\nproxy credential required";
const RESP_502: &[u8] = b"HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 23\r\nConnection: close\r\n\r\ndestination unreachable";
const RESP_503: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: 48\r\nConnection: close\r\n\r\nthe destination guard is at its connection limit";

async fn respond(stream: &mut TcpStream, status: u16) {
    let response: &'static [u8] = match status {
        400 => RESP_400,
        403 => RESP_403,
        407 => RESP_407,
        503 => RESP_503,
        _ => RESP_502,
    };
    let _ = stream.write_all(response).await;
    let _ = stream.flush().await;
}

/// Connect to the checked addresses in order, never the name (D-023).
///
/// The whole loop shares one budget: a name whose authority answers with many
/// addresses cannot hold the request open for `answers × CONNECT_TIMEOUT`.
async fn dial(
    addresses: &[SocketAddr],
    port: u16,
    budget: Duration,
) -> Result<TcpStream, io::Error> {
    let deadline = Instant::now() + budget;
    let mut last = None;
    for address in addresses {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            last = Some(io::Error::new(
                io::ErrorKind::TimedOut,
                "destination dial budget exhausted",
            ));
            break;
        }
        let target = SocketAddr::new(address.ip(), port);
        match tokio::time::timeout(remaining.min(CONNECT_TIMEOUT), TcpStream::connect(target)).await
        {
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

/// Copy both directions until both are finished, the idle budget runs out, or
/// the connection reaches its lifetime.
///
/// One direction finishing half-closes the other side (`shutdown`) and the
/// remaining direction keeps flowing, which is what a TLS tunnel needs.
async fn relay(client: TcpStream, upstream: TcpStream, limits: RelayLimits) {
    let (client_read, client_write) = client.into_split();
    let (upstream_read, upstream_write) = upstream.into_split();
    let activity = Arc::new(AtomicU64::new(0));
    let mut to_upstream = Box::pin(pump(client_read, upstream_write, Arc::clone(&activity)));
    let mut to_client = Box::pin(pump(upstream_read, client_write, Arc::clone(&activity)));
    let started = Instant::now();
    let mut last_activity = Instant::now();
    let mut seen = 0u64;
    let mut upstream_done = false;
    let mut client_done = false;
    loop {
        tokio::select! {
            () = &mut to_upstream, if !upstream_done => upstream_done = true,
            () = &mut to_client, if !client_done => client_done = true,
            () = tokio::time::sleep(RELAY_POLL) => {}
        }
        if upstream_done && client_done {
            return;
        }
        let current = activity.load(Ordering::Relaxed);
        if current != seen {
            seen = current;
            last_activity = Instant::now();
        }
        if last_activity.elapsed() >= limits.idle || started.elapsed() >= limits.lifetime {
            return;
        }
    }
}

/// Move bytes one way, counting them so the relay can tell idle from busy.
async fn pump<R, W>(mut read: R, mut write: W, activity: Arc<AtomicU64>)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; RELAY_BUFFER_BYTES];
    loop {
        let count = match read.read(&mut buffer).await {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => return,
        };
        if write.write_all(&buffer[..count]).await.is_err() {
            return;
        }
        activity.fetch_add(count as u64, Ordering::Relaxed);
    }
    let _ = write.flush().await;
    let _ = write.shutdown().await;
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
    fn refused_hosts_are_deduplicated_and_keep_the_newest() {
        let guard = NetGuard::new(Arc::new(|address: IpAddr| address.is_loopback()));
        for _ in 0..3 {
            guard.record_blocked("127.0.0.2");
        }
        for index in 0..MAX_BLOCKED_HOSTS + 5 {
            guard.record_blocked(&format!("host{index}.test"));
        }
        let blocked = guard.blocked_hosts();
        assert_eq!(blocked.len(), MAX_BLOCKED_HOSTS);
        assert_eq!(
            blocked.last().map(String::as_str),
            Some("host36.test"),
            "the newest refusal has to survive the window"
        );
        assert!(
            !blocked.iter().any(|host| host == "127.0.0.2"),
            "the oldest entries are the ones the window drops: {blocked:?}"
        );
        assert_eq!(
            blocked.iter().filter(|host| *host == "host36.test").count(),
            1
        );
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

    #[tokio::test]
    async fn a_started_token_guard_accepts_only_its_generated_credential() {
        let guard =
            NetGuard::new(Arc::new(|address: IpAddr| address.is_loopback())).with_proxy_token();
        assert!(format!("{guard:?}").contains("require_token: true"));
        let proxy = guard.start().await.unwrap();
        // The endpoint carries the credential; the Chrome address never does.
        assert!(proxy.requires_authorization());
        assert!(!proxy.address().contains('@'));
        assert!(proxy.endpoint().starts_with("http://rustscrapling:"));
        let token = proxy
            .endpoint()
            .trim_start_matches("http://rustscrapling:")
            .split('@')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(token.len(), 64, "32 random bytes as hex");
        assert!(proxy
            .endpoint()
            .ends_with(&format!("@127.0.0.1:{}", proxy.port())));
        // `Debug` must not print the secret.
        let debug = format!("{proxy:?}");
        assert!(!debug.contains(&token), "{debug}");
    }

    #[test]
    fn tokens_are_unique_hex_with_a_standard_basic_header() {
        let first = random_secret();
        let second = random_secret();
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_ne!(first, second);
        // RFC 4648 test vector: the header has to be standard base64 so
        // reqwest/wreq clients accept it.
        assert_eq!(
            base64(b"Aladdin:open sesame"),
            "QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        let token = GuardToken::random();
        assert!(token.header.starts_with("Basic "));
        assert!(!format!("{token:?}").contains(&token.secret));
    }

    #[test]
    fn credential_comparison_is_exact_and_constant_time() {
        assert!(constant_time_eq(b"Basic abc", b"Basic abc"));
        assert!(!constant_time_eq(b"Basic abc", b"Basic abd"));
        assert!(!constant_time_eq(b"Basic abc", b"Basic abcd"));
        assert!(!constant_time_eq(b"", b"Basic abc"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn peer_credentials_report_the_running_user() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let client = TcpStream::connect(address).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let peer = server.peer_addr().unwrap();
        assert_eq!(
            peer_socket_uid(peer, address),
            Some(current_uid()),
            "the peer socket in /proc/net/tcp belongs to this user"
        );
        assert!(matches!(peer_gate(&server), PeerGate::SameUser));
        assert_eq!(
            peer_socket_uid(SocketAddr::from(([127, 0, 0, 1], 1)), address),
            None,
            "a port with no socket has no owner"
        );
        drop(client);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lingering_time_wait_row_is_not_the_peer() {
        // 127.0.0.1:40960 connected to the guard on 127.0.0.1:9000 (uid
        // 1000). Rows a busy host also holds: the same port's earlier
        // connection to 8080 and to the guard itself, both in TIME_WAIT
        // with no owner (uid 0), listed first.
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 0100007F:A000 0100007F:1F90 06 00000000:00000000 03:00000F00 00000000     0        0 0 3 0000000000000000\n\
            \x20  1: 0100007F:A000 0100007F:2328 06 00000000:00000000 03:00000F00 00000000     0        0 0 3 0000000000000000\n\
            \x20  2: 0100007F:2328 0100007F:A000 01 00000000:00000000 00:00000000 00000000  1000        0 77 1 0000000000000000\n\
            \x20  3: 0100007F:A000 0100007F:2328 01 00000000:00000000 00:00000000 00000000  1000        0 78 1 0000000000000000\n";
        let peer = std::net::SocketAddrV4::new([127, 0, 0, 1].into(), 40960);
        let guard = std::net::SocketAddrV4::new([127, 0, 0, 1].into(), 9000);
        assert_eq!(proc_address(peer), "0100007F:A000");
        assert_eq!(uid_in_table(table, peer, guard), Some(1000));
        // Only the lingering rows: no live socket, no owner to compare.
        let lingering: String = table
            .lines()
            .take(3)
            .map(|line| format!("{line}\n"))
            .collect();
        assert_eq!(uid_in_table(&lingering, peer, guard), None);
    }

    #[test]
    fn o1_ad_domain_and_custom_suffix_blocking_handles_subdomains_and_case() {
        assert!(is_ad_domain_or_subdomain("doubleclick.net"));
        assert!(is_ad_domain_or_subdomain("ad.doubleclick.net"));
        assert!(is_ad_domain_or_subdomain("A.B.C.DOUBLECLICK.NET."));
        assert!(!is_ad_domain_or_subdomain("notdoubleclick.net"));
        assert!(!is_ad_domain_or_subdomain("example.com"));

        let guard = NetGuard::new(Arc::new(|ip: IpAddr| ip.is_loopback()))
            .with_block_ads(true)
            .with_blocked_domains([".Custom-Tracker.TEST.", "intranet"]);
        assert!(guard.is_url_blocked("https://PIXEL.ADS.DOUBLECLICK.NET/t.gif?a=1"));
        assert!(guard.is_url_blocked("https://sub.custom-tracker.test:8443/beacon"));
        assert!(guard.is_domain_blocked("intranet"));
        assert!(guard.is_domain_blocked("api.intranet"));
        assert!(!guard.is_url_blocked("https://www.example.com/article"));
        assert!(!guard.is_url_blocked("data:text/html,<h1>ok</h1>"));
    }

    #[tokio::test]
    async fn check_refuses_blocked_ad_domains_before_dns_resolution() {
        struct PanicResolver;
        impl DestinationResolver for PanicResolver {
            fn resolve(&self, host: &str, _port: u16) -> GuardResolving {
                let host = host.to_owned();
                Box::pin(async move { panic!("DNS must not be queried for blocked host {host}") })
            }
        }
        let guard = NetGuard::new(Arc::new(|ip: IpAddr| ip.is_loopback()))
            .with_resolver(Arc::new(PanicResolver))
            .with_block_ads(true)
            .with_blocked_domains(["custom.blocked.test"]);
        let err = guard.check("ads.doubleclick.net", 443).await.unwrap_err();
        assert!(err.contains("blocked"), "{err}");
        let err2 = guard
            .check("sub.custom.blocked.test", 443)
            .await
            .unwrap_err();
        assert!(err2.contains("blocked"), "{err2}");
        assert_eq!(
            guard.blocked_hosts(),
            vec!["ads.doubleclick.net", "sub.custom.blocked.test"]
        );
    }

    #[test]
    fn resource_diet_blocks_fonts_media_archives_beacons_and_preserves_hydration() {
        let guard = NetGuard::new(Arc::new(|ip: IpAddr| ip.is_loopback()))
            .with_block_ads(true)
            .with_block_non_essential_assets(true);

        // Non-essential fonts, media, large 3D/archive assets, and analytics/beacons are blocked.
        for (url, rtype) in [
            (
                "https://fonts.gstatic.com/s/inter/v13/inter.woff2",
                Some("Font"),
            ),
            ("https://cdn.example.com/fonts/Regular.TTF?v=2", None),
            ("https://video.example.com/hero/promo.mp4", Some("Media")),
            ("https://stream.example.com/live/master.m3u8", None),
            ("https://cdn.example.com/models/scene.glb", None),
            ("https://example.com/v1/ping?ts=1", Some("Ping")),
            (
                "https://www.example.com/g/collect?v=2&tid=G-123",
                Some("Fetch"),
            ),
            ("https://www.example.com/__utm.gif?utmac=1", Some("Image")),
            (
                "https://ad.doubleclick.net/ddm/trackimp/N123",
                Some("Image"),
            ),
        ] {
            assert!(
                guard.should_block_request(url, rtype),
                "expected non-essential resource ({url}, {rtype:?}) to be blocked"
            );
        }

        // Hydration scripts, XHR/fetch APIs, documents, stylesheets, and challenge endpoints stay allowed.
        for (url, rtype) in [
            ("https://www.example.com/articles/rust", Some("Document")),
            (
                "https://cdn.redditstatic.com/desktop2x/runtime~Reddit.js",
                Some("Script"),
            ),
            (
                "https://api.github.com/repos/rust-lang/rust/issues",
                Some("Fetch"),
            ),
            ("https://api.example.com/v2/hydration-state", Some("XHR")),
            ("https://cdn.example.com/app.css", Some("Stylesheet")),
            (
                "https://challenges.cloudflare.com/turnstile/v0/api.js",
                Some("Script"),
            ),
            (
                "https://protected.example/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1",
                Some("Script"),
            ),
            (
                "https://example.com/_incapsula_resource?SWJIYLWA=1",
                Some("Script"),
            ),
        ] {
            assert!(
                !guard.should_block_request(url, rtype),
                "expected essential/challenge resource ({url}, {rtype:?}) to be preserved"
            );
        }
    }

    /// Release micro-benchmark: 10,000 combined `should_block_request` evaluations
    /// (ad/custom domain filter + zero-alloc resource diet).
    /// Run with:
    ///   ./scripts/cargo-safe test --release -p rustscrapling-browser --lib bench_net_guard_resource_diet_10k -- --ignored --nocapture
    #[test]
    #[ignore]
    fn bench_net_guard_resource_diet_10k() {
        use std::hint::black_box;

        const TEMPLATES: &[(&str, Option<&str>)] = &[
            (
                "https://www.example.com/articles/rust-performance-2026",
                Some("Document"),
            ),
            (
                "https://cdn.redditstatic.com/desktop2x/runtime~Reddit.js",
                Some("Script"),
            ),
            (
                "https://api.github.com/repos/rust-lang/rust/issues?per_page=50",
                Some("Fetch"),
            ),
            (
                "https://images.unsplash.com/photo-1518770660439?auto=format&w=1200",
                Some("Image"),
            ),
            (
                "https://fonts.gstatic.com/s/inter/v13/inter.woff2",
                Some("Font"),
            ),
            ("https://cdn.example.com/video/intro.mp4", Some("Media")),
            (
                "https://ad.doubleclick.net/ddm/trackimp/N12345.site/B67890",
                Some("Image"),
            ),
            (
                "https://www.google-analytics.com/g/collect?v=2&tid=G-12345",
                Some("Fetch"),
            ),
            (
                "https://challenges.cloudflare.com/turnstile/v0/api.js",
                Some("Script"),
            ),
            (
                "https://telemetry.corp-internal.example/v1/ping",
                Some("Ping"),
            ),
        ];

        let guard = NetGuard::new(Arc::new(|ip: IpAddr| ip.is_loopback()))
            .with_block_ads(true)
            .with_block_non_essential_assets(true)
            .with_blocked_domains(["corp-internal.example", "custom-tracker.test"]);
        let _ = guard.is_url_blocked("https://doubleclick.net/");

        let iters = 10_000usize;
        let t0 = Instant::now();
        let mut blocked = 0usize;
        for i in 0..iters {
            let (u, rt) = TEMPLATES[i % TEMPLATES.len()];
            if guard.should_block_request(black_box(u), black_box(rt)) {
                blocked += 1;
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
        println!("=== bench_net_guard_resource_diet_10k (10,000 reqs, release) ===");
        println!(
            "NetGuard::should_block_request: {elapsed_ms:.3} ms ({:.1} ns/req, blocked={blocked})",
            elapsed_ms * 1e6 / iters as f64
        );
        assert_eq!(blocked, 5_000);
    }
}
