//! Opt-in per-request network tracing (G-05 diagnosis).
//!
//! Tracing is off by default. `RUSTSCRAPLING_HTTP_TRACE=<path>` writes one
//! NDJSON line per request attempt with
//!
//! * the time spent resolving the destination (D-023's pin table is consulted
//!   first; only a connection that needs an address resolves a name),
//! * the time until the response headers arrived (DNS, TCP, TLS negotiation and
//!   the server's first byte all happen inside it),
//! * the time spent streaming the body,
//! * whether the request reused a pooled connection or opened a new one, and
//! * the negotiated protocol (`HTTP/1.1`, `HTTP/2.0`, `HTTP/3`).
//!
//! `RUSTSCRAPLING_HTTP_TRACE_PROBE=1` additionally measures a separate TCP
//! connect and TLS handshake to the same origin, which separates a slow network
//! from a slow request path. The probe opens its own connection: it is a
//! diagnostic and never part of the request itself.
//! `RUSTSCRAPLING_HTTP_TRACE_HEADERS=1` adds the headers the caller set. The
//! emulation profile adds its own browser headers inside the transport, so the
//! effective set is read from a local echo server instead (see the G-05 job).
//!
//! No credentials are ever written: URLs are reduced to scheme, host, port and
//! path (a query may carry a token, so it is dropped), and the `authorization`,
//! `cookie`, `proxy-authorization` and `set-cookie` headers are omitted.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Write;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use url::Url;

/// Environment variable naming the NDJSON trace file (unset = tracing off).
pub const TRACE_ENV: &str = "RUSTSCRAPLING_HTTP_TRACE";
/// Environment variable that adds the TCP/TLS probe (`1` or `true`).
pub const TRACE_PROBE_ENV: &str = "RUSTSCRAPLING_HTTP_TRACE_PROBE";
/// Environment variable that adds the sanitized request headers (`1`/`true`).
pub const TRACE_HEADERS_ENV: &str = "RUSTSCRAPLING_HTTP_TRACE_HEADERS";

/// Most samples kept for the summary of one client; a long-lived traced
/// process stops collecting after this and keeps writing per-request lines.
const MAX_SAMPLES: usize = 100_000;

/// Header names that are never written to the trace.
const SECRET_HEADERS: [&str; 5] = [
    "authorization",
    "cookie",
    "proxy-authorization",
    "set-cookie",
    "x-api-key",
];

/// One request attempt, as the HTTP client observes it.
pub(crate) struct Attempt<'a> {
    pub method: &'a str,
    pub url: &'a Url,
    pub started: Instant,
    pub sent: Instant,
    pub headers_at: Instant,
    pub finished: Instant,
    pub status: Option<u16>,
    pub error: Option<&'a str>,
    pub http_version: &'a str,
    pub attempts: u32,
    pub bytes: usize,
    pub remote: Option<SocketAddr>,
    pub local: Option<SocketAddr>,
    pub sent_headers: Option<&'a [(String, String)]>,
    /// `(tcp connect, TLS handshake)` of the separate probe, in milliseconds.
    pub probe: Option<(f64, f64)>,
    /// Handshake duration the transport measured itself (HTTP/3 only).
    pub connect_ms: Option<f64>,
}

/// One name resolution, recorded by the destination resolver.
#[derive(Clone, Copy)]
struct DnsEvent {
    at: std::time::Duration,
    took: std::time::Duration,
    pinned: bool,
    addresses: usize,
}

#[derive(Default)]
struct Summary {
    requests: u64,
    new_connections: u64,
    reused_requests: u64,
    protocols: BTreeMap<String, u64>,
    dns_ms: Vec<f64>,
    ttfb_new_ms: Vec<f64>,
    ttfb_reused_ms: Vec<f64>,
    total_ms: Vec<f64>,
    probe_tcp_ms: Vec<f64>,
    probe_tls_ms: Vec<f64>,
}

impl Summary {
    fn push(samples: &mut Vec<f64>, value: f64) {
        if samples.len() < MAX_SAMPLES {
            samples.push(value);
        }
    }

    fn as_json(&self) -> Value {
        json!({
            "requests": self.requests,
            "new_connections": self.new_connections,
            "reused_requests": self.reused_requests,
            "protocols": self.protocols,
            "dns_ms": stats(&self.dns_ms),
            "ttfb_ms": {
                "new_connection": stats(&self.ttfb_new_ms),
                "reused": stats(&self.ttfb_reused_ms),
            },
            "total_ms": stats(&self.total_ms),
            "probe_tcp_ms": stats(&self.probe_tcp_ms),
            "probe_tls_ms": stats(&self.probe_tls_ms),
        })
    }
}

/// `p50`/`p90`/`p95`/`max`/`mean` of a sample list, or `null` when empty.
fn stats(values: &[f64]) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
    json!({
        "count": sorted.len(),
        "p50": percentile(&sorted, 50.0),
        "p90": percentile(&sorted, 90.0),
        "p95": percentile(&sorted, 95.0),
        "max": sorted[sorted.len() - 1],
        "mean": mean,
    })
}

/// Nearest-rank percentile of an already sorted sample list.
fn percentile(sorted: &[f64], q: f64) -> f64 {
    let rank = (q / 100.0 * (sorted.len() as f64 - 1.0)).round();
    let index = (rank as usize).min(sorted.len() - 1);
    sorted[index]
}

struct Sink {
    file: Option<File>,
    dns: HashMap<String, Vec<DnsEvent>>,
    local_addrs: HashMap<String, SocketAddr>,
    summary: Summary,
}

struct Inner {
    sink: Mutex<Sink>,
    probe: bool,
    headers: bool,
    started: Instant,
    seq: AtomicU64,
}

/// Handle to the optional tracer. `None` on the client means tracing is off.
#[derive(Clone)]
pub(crate) struct Tracer {
    inner: Arc<Inner>,
}

impl Tracer {
    /// Build a tracer when the environment asks for one.
    pub(crate) fn from_env() -> Option<Self> {
        let path = std::env::var_os(TRACE_ENV)?;
        if path.is_empty() {
            return None;
        }
        let probe = flag(TRACE_PROBE_ENV);
        let headers = flag(TRACE_HEADERS_ENV);
        Self::open(Path::new(&path), probe, headers)
    }

    /// Build a tracer that writes to `path`. Used by the tests.
    fn open(path: &Path, probe: bool, headers: bool) -> Option<Self> {
        let file = File::create(path).ok()?;
        Some(Self {
            inner: Arc::new(Inner {
                sink: Mutex::new(Sink {
                    file: Some(file),
                    dns: HashMap::new(),
                    local_addrs: HashMap::new(),
                    summary: Summary::default(),
                }),
                probe,
                headers,
                started: Instant::now(),
                seq: AtomicU64::new(0),
            }),
        })
    }

    /// Whether the separate TCP/TLS probe runs for each request.
    pub(crate) fn probes(&self) -> bool {
        self.inner.probe
    }

    /// Whether the request headers are added to each record.
    pub(crate) fn with_headers(&self) -> bool {
        self.inner.headers
    }

    fn elapsed(&self) -> Duration {
        self.inner.started.elapsed()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Sink> {
        self.inner
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record one name resolution. A pinned name was not resolved again, which
    /// is what a guarded client does after the destination check (D-023).
    pub(crate) fn resolved(&self, host: &str, took: Duration, pinned: bool, addresses: usize) {
        let at = self.elapsed();
        let event = DnsEvent {
            at,
            took,
            pinned,
            addresses,
        };
        let mut sink = self.lock();
        sink.dns.entry(host.to_owned()).or_default().push(event);
    }

    /// Structured facts about a request, written as one NDJSON line.
    pub(crate) fn request(&self, attempt: Attempt<'_>) {
        let host = attempt
            .url
            .host_str()
            .map(crate::normalize_host)
            .unwrap_or_default();
        let started = attempt
            .started
            .saturating_duration_since(self.inner.started);
        let ttfb = attempt.headers_at.saturating_duration_since(attempt.sent);
        let body = attempt
            .finished
            .saturating_duration_since(attempt.headers_at);
        let total = attempt.finished.saturating_duration_since(attempt.started);
        let mut sink = self.lock();
        // Only resolutions that happened after this request started can belong
        // to it: the pool asks for an address once per new connection.
        let mut dns_ms = 0.0;
        let mut dns_events = 0usize;
        let mut dns_addresses = 0usize;
        let mut pinned_hits = 0usize;
        if let Some(events) = sink.dns.get_mut(&host) {
            let mut kept = Vec::with_capacity(events.len());
            for event in events.drain(..) {
                if event.at >= started {
                    if event.pinned {
                        pinned_hits += 1;
                    } else {
                        dns_events += 1;
                        dns_addresses += event.addresses;
                        dns_ms += event.took.as_secs_f64() * 1000.0;
                    }
                } else {
                    kept.push(event);
                }
            }
            *events = kept;
        }
        let new_connection = dns_events > 0;
        let reused = match attempt.local {
            Some(local) if !new_connection => {
                sink.local_addrs.insert(host.clone(), local) == Some(local)
            }
            Some(local) => {
                sink.local_addrs.insert(host.clone(), local);
                false
            }
            None => false,
        };
        let summary = &mut sink.summary;
        summary.requests += 1;
        if new_connection {
            summary.new_connections += 1;
        }
        if reused {
            summary.reused_requests += 1;
        }
        *summary
            .protocols
            .entry(attempt.http_version.to_owned())
            .or_insert(0) += 1;
        Summary::push(&mut summary.dns_ms, dns_ms);
        let ttfb_ms = ttfb.as_secs_f64() * 1000.0;
        if new_connection {
            Summary::push(&mut summary.ttfb_new_ms, ttfb_ms);
        } else if reused {
            Summary::push(&mut summary.ttfb_reused_ms, ttfb_ms);
        }
        Summary::push(&mut summary.total_ms, total.as_secs_f64() * 1000.0);
        if let Some((tcp, tls)) = attempt.probe {
            Summary::push(&mut summary.probe_tcp_ms, tcp);
            Summary::push(&mut summary.probe_tls_ms, tls);
        }
        let mut record = json!({
            "kind": "request",
            "seq": self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1,
            "url": sanitized_url(attempt.url),
            "host": host,
            "method": attempt.method,
            "status": attempt.status,
            "error": attempt.error,
            "protocol": attempt.http_version,
            "attempts": attempt.attempts,
            "bytes": attempt.bytes,
            "new_connection": new_connection,
            "reused_connection": reused,
            "dns_events": dns_events,
            "dns_addresses": dns_addresses,
            "pinned_hits": pinned_hits,
            "dns_ms": round(dns_ms),
            "ttfb_ms": round(ttfb_ms),
            "body_ms": round(body.as_secs_f64() * 1000.0),
            "total_ms": round(total.as_secs_f64() * 1000.0),
            "remote_addr": attempt.remote.map(|addr| addr.to_string()),
            "local_addr": attempt.local.map(|addr| addr.to_string()),
            "probe_tcp_ms": attempt.probe.map(|(tcp, _)| round(tcp)),
            "probe_tls_ms": attempt.probe.map(|(_, tls)| round(tls)),
            "connect_ms": attempt.connect_ms.map(round),
        });
        let mut explicit = serde_json::Map::new();
        if self.inner.headers {
            for (name, value) in attempt.sent_headers.unwrap_or_default() {
                let lower = name.to_ascii_lowercase();
                if SECRET_HEADERS.contains(&lower.as_str()) {
                    continue;
                }
                explicit.insert(lower, Value::String(truncate(value, 200)));
            }
        }
        if !explicit.is_empty() {
            record["explicit_request_headers"] = Value::Object(explicit);
        }
        if let Some(file) = sink.file.as_mut() {
            let _ = writeln!(file, "{record}");
        }
    }

    /// Aggregate of everything this tracer recorded, or `None` when empty.
    pub(crate) fn summary(&self) -> Option<Value> {
        let sink = self.lock();
        let summary = sink.summary.as_json();
        if sink.summary.requests == 0 {
            return None;
        }
        Some(json!({
            "schema_version": 1,
            "source": "rustscrapling-http",
            "probe": self.inner.probe,
            "headers": self.inner.headers,
            "requests": summary["requests"],
            "new_connections": summary["new_connections"],
            "reused_requests": summary["reused_requests"],
            "protocols": summary["protocols"],
            "dns_ms": summary["dns_ms"],
            "ttfb_ms": summary["ttfb_ms"],
            "total_ms": summary["total_ms"],
            "probe_tcp_ms": summary["probe_tcp_ms"],
            "probe_tls_ms": summary["probe_tls_ms"],
        }))
    }

    /// Measure a TCP connect and a TLS handshake to the same origin on a
    /// separate connection (opt-in; never used for the real request).
    pub(crate) async fn probe(&self, host: &str, port: u16) -> Option<(f64, f64)> {
        let config = probe_config()?;
        let host = host.to_owned();
        tokio::task::spawn_blocking(move || probe_blocking(&config, &host, port))
            .await
            .ok()
            .flatten()
    }
}

/// `true` when the variable is set to a truthy value.
fn flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        let value = value.trim().to_ascii_lowercase();
        value == "1" || value == "true" || value == "on"
    })
}

/// The URL without credentials, query or fragment, so no secret can leak.
fn sanitized_url(url: &Url) -> String {
    let mut clean = url.clone();
    clean.set_query(None);
    clean.set_fragment(None);
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    clean.to_string()
}

fn truncate(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Client configuration for the probe: system roots, `h2` and `http/1.1` ALPN.
fn probe_config() -> Option<Arc<rustls::ClientConfig>> {
    static CONFIG: OnceLock<Option<Arc<rustls::ClientConfig>>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_native_certs::load_native_certs().certs {
                let _ = roots.add(cert);
            }
            if roots.is_empty() {
                return None;
            }
            let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .ok()?
            .with_root_certificates(roots)
            .with_no_client_auth();
            config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            Some(Arc::new(config))
        })
        .clone()
}

/// Blocking TCP connect followed by a TLS handshake, both timed separately.
fn probe_blocking(config: &Arc<rustls::ClientConfig>, host: &str, port: u16) -> Option<(f64, f64)> {
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs().ok()?.collect();
    let address = addrs
        .iter()
        .find(|addr| addr.is_ipv4())
        .or_else(|| addrs.first())?;
    let started = Instant::now();
    let mut socket = std::net::TcpStream::connect_timeout(address, Duration::from_secs(5)).ok()?;
    let tcp_ms = started.elapsed().as_secs_f64() * 1000.0;
    socket.set_nodelay(true).ok()?;
    socket.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    socket
        .set_write_timeout(Some(Duration::from_secs(5)))
        .ok()?;
    let name = rustls::pki_types::ServerName::try_from(host.to_owned()).ok()?;
    let mut connection = rustls::ClientConnection::new(Arc::clone(config), name).ok()?;
    let started = Instant::now();
    // `complete_io` drives the handshake on a blocking socket; the loop is
    // bounded so a stalled peer cannot hold the probe worker forever.
    for _ in 0..8 {
        if !connection.is_handshaking() {
            break;
        }
        connection.complete_io(&mut socket).ok()?;
    }
    if connection.is_handshaking() {
        return None;
    }
    Some((tcp_ms, started.elapsed().as_secs_f64() * 1000.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracer(name: &str) -> (Tracer, std::path::PathBuf) {
        let path =
            std::env::temp_dir().join(format!("http-trace-{name}-{}.ndjson", std::process::id()));
        let _ = std::fs::remove_file(&path);
        (Tracer::open(&path, false, true).unwrap(), path)
    }

    #[test]
    fn sanitized_urls_never_carry_credentials_or_queries() {
        let mut url = Url::parse("https://example.org/a/b?token=abc#frag").unwrap();
        url.set_username("user").unwrap();
        url.set_password(Some("hunter2")).unwrap();
        assert_eq!(sanitized_url(&url), "https://example.org/a/b");
        let url = Url::parse("http://example.org/").unwrap();
        assert_eq!(sanitized_url(&url), "http://example.org/");
    }

    #[test]
    fn a_request_record_reports_dns_reuse_and_protocol() {
        let (tracer, path) = tracer("record");
        let url = Url::parse("https://example.org/page?q=secret").unwrap();
        let started = Instant::now();
        tracer.resolved("example.org", Duration::from_millis(12), false, 2);
        let sent = started;
        let headers_at = sent + Duration::from_millis(120);
        let finished = headers_at + Duration::from_millis(5);
        let local: SocketAddr = "10.0.0.2:40000".parse().unwrap();
        let remote: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let headers = vec![
            ("user-agent".to_owned(), "chrome".to_owned()),
            ("Authorization".to_owned(), "Bearer secret".to_owned()),
        ];
        tracer.request(Attempt {
            method: "GET",
            url: &url,
            started,
            sent,
            headers_at,
            finished,
            status: Some(200),
            error: None,
            http_version: "HTTP/2.0",
            attempts: 1,
            bytes: 10,
            remote: Some(remote),
            local: Some(local),
            sent_headers: Some(&headers),
            probe: Some((3.0, 40.0)),
            connect_ms: None,
        });
        tracer.request(Attempt {
            method: "GET",
            url: &url,
            started,
            sent,
            headers_at: sent + Duration::from_millis(20),
            finished: sent + Duration::from_millis(25),
            status: Some(200),
            error: None,
            http_version: "HTTP/2.0",
            attempts: 1,
            bytes: 10,
            remote: Some(remote),
            local: Some(local),
            sent_headers: Some(&headers),
            probe: None,
            connect_ms: None,
        });
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["new_connection"], true);
        assert_eq!(lines[0]["reused_connection"], false);
        assert_eq!(lines[0]["dns_ms"], 12.0);
        assert_eq!(lines[0]["protocol"], "HTTP/2.0");
        assert_eq!(lines[0]["url"], "https://example.org/page");
        assert!(lines[0]["explicit_request_headers"]
            .get("authorization")
            .is_none());
        assert_eq!(lines[0]["explicit_request_headers"]["user-agent"], "chrome");
        assert_eq!(lines[1]["new_connection"], false);
        assert_eq!(lines[1]["reused_connection"], true);
        let summary = tracer.summary().unwrap();
        assert_eq!(summary["requests"], 2);
        assert_eq!(summary["new_connections"], 1);
        assert_eq!(summary["reused_requests"], 1);
        assert_eq!(summary["protocols"]["HTTP/2.0"], 2);
        assert_eq!(summary["ttfb_ms"]["reused"]["p50"], 20.0);
    }

    #[test]
    fn an_unused_tracer_has_no_summary() {
        let (tracer, path) = tracer("empty");
        assert!(tracer.summary().is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let values = [1.0, 2.0, 3.0, 4.0, 5.0];
        let json = stats(&values);
        assert_eq!(json["p50"], 3.0);
        assert_eq!(json["p95"], 5.0);
        assert!(stats(&[]).is_null());
    }
}
