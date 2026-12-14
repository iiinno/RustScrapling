//! X (Twitter) backends health inspection and live reachability probes (Issue #377).
//!
//! Reports configured X backends (Yahoo! Realtime Search, FxTwitter/FxEmbed,
//! X Syndication, and Nitter fallback instances), their roles (`read`,
//! `search`, `trends`, `profile`, `comments`), and optional live reachability
//! (`reachable`, `http_status`, `latency_ms`, error classification) in both
//! human-readable text and structured JSON.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustscrapling_http::HttpClient;
use serde_json::{json, Value};
use tokio::task::JoinSet;

use super::http_and_nitter::{build_http_client, fetch_checked, load_nitter_cache};
use super::yahoo_realtime::DEFAULT_YAHOO_REALTIME_BASE;
use super::{
    default_nitter_cache_path, env_non_empty, load_instances_from_file, parse_instance_csv,
    XConfig, DEFAULT_FXEMBED_BASE, DEFAULT_MAX_BODY_BYTES, DEFAULT_NITTER_INSTANCES,
    DEFAULT_SYNDICATION_URL,
};
use crate::sources_common::now_unix_secs;

const DEFAULT_X_PROBE_TIMEOUT_SECS: u64 = 5;
const MAX_X_PROBE_BODY_BYTES: usize = 512 * 1024;

/// Result of a live HTTP reachability probe against one X backend endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XBackendProbeResult {
    pub reachable: bool,
    pub http_status: Option<u16>,
    pub latency_ms: u64,
    pub error_kind: Option<String>,
    pub error: Option<String>,
}

impl XBackendProbeResult {
    pub fn to_json(&self) -> Value {
        json!({
            "reachable": self.reachable,
            "http_status": self.http_status,
            "latency_ms": self.latency_ms,
            "error_kind": self.error_kind,
            "error": self.error,
        })
    }

    fn format_short(&self) -> String {
        let status_part = match self.http_status {
            Some(code) => format!("HTTP {code}"),
            None => "no HTTP status".to_owned(),
        };
        if self.reachable {
            format!("OK ({status_part}, {}ms)", self.latency_ms)
        } else {
            let reason = match (&self.error_kind, &self.error) {
                (Some(kind), Some(err)) => format!(", {kind}: {err}"),
                (Some(kind), None) => format!(", {kind}"),
                (None, Some(err)) => format!(", {err}"),
                (None, None) => String::new(),
            };
            format!("FAIL ({status_part}, {}ms{reason})", self.latency_ms)
        }
    }
}

/// Configured primary X backend entry (Yahoo! Realtime Search, FxEmbed, Syndication).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XBackendHealthEntry {
    pub id: String,
    pub name: String,
    pub url: String,
    pub probe_url: String,
    pub roles: Vec<String>,
    pub config_source: String,
    pub probe: Option<XBackendProbeResult>,
}

impl XBackendHealthEntry {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "url": self.url,
            "probe_url": self.probe_url,
            "roles": self.roles,
            "config_source": self.config_source,
            "probe": self.probe.as_ref().map(XBackendProbeResult::to_json),
        })
    }
}

/// Configured or fallback Nitter instance health entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XNitterInstanceHealth {
    pub url: String,
    pub probe_url: String,
    pub cached_healthy: Option<bool>,
    pub cached_latency_ms: Option<u64>,
    pub demoted: bool,
    pub probe: Option<XBackendProbeResult>,
}

impl XNitterInstanceHealth {
    pub fn to_json(&self) -> Value {
        json!({
            "url": self.url,
            "probe_url": self.probe_url,
            "cached_healthy": self.cached_healthy,
            "cached_latency_ms": self.cached_latency_ms,
            "demoted": self.demoted,
            "probe": self.probe.as_ref().map(XBackendProbeResult::to_json),
        })
    }
}

/// Full X backends configuration and optional live reachability report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XBackendsHealthReport {
    pub schema_version: u32,
    pub probed: bool,
    pub backends: Vec<XBackendHealthEntry>,
    pub nitter_source: String,
    pub nitter_roles: Vec<String>,
    pub nitter_instances: Vec<XNitterInstanceHealth>,
}

impl XBackendsHealthReport {
    /// Count reachable primary backends when probed.
    pub fn reachable_backends_count(&self) -> Option<usize> {
        if !self.probed {
            return None;
        }
        Some(
            self.backends
                .iter()
                .filter(|b| b.probe.as_ref().is_some_and(|p| p.reachable))
                .count(),
        )
    }

    /// Count reachable Nitter instances when probed.
    pub fn reachable_nitter_count(&self) -> Option<usize> {
        if !self.probed {
            return None;
        }
        Some(
            self.nitter_instances
                .iter()
                .filter(|i| i.probe.as_ref().is_some_and(|p| p.reachable))
                .count(),
        )
    }

    /// Serialize the report to structured JSON for `rscr doctor` and `rscr x doctor`.
    pub fn to_json(&self) -> Value {
        let reachable_backends = self.reachable_backends_count();
        let reachable_nitter = self.reachable_nitter_count();
        json!({
            "schema_version": self.schema_version,
            "probed": self.probed,
            "backends": self.backends.iter().map(XBackendHealthEntry::to_json).collect::<Vec<_>>(),
            "nitter": {
                "config_source": self.nitter_source,
                "roles": self.nitter_roles,
                "count": self.nitter_instances.len(),
                "reachable_count": reachable_nitter,
                "instances": self.nitter_instances.iter().map(XNitterInstanceHealth::to_json).collect::<Vec<_>>(),
            },
            "summary": {
                "configured_backends": self.backends.len(),
                "configured_nitter_instances": self.nitter_instances.len(),
                "reachable_backends": reachable_backends,
                "reachable_nitter_instances": reachable_nitter,
            },
        })
    }

    /// Format the report as concise human-readable text.
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "X Backends Health (probed: {})",
            if self.probed { "yes" } else { "no" }
        );
        out.push_str("Primary backends:\n");
        for backend in &self.backends {
            let roles = backend.roles.join(", ");
            let status = match &backend.probe {
                Some(probe) => probe.format_short(),
                None => "not probed".to_owned(),
            };
            let _ = writeln!(
                out,
                "- {} [{}] ({}): {} -> {}",
                backend.name, roles, backend.config_source, backend.url, status
            );
        }

        let nitter_roles = self.nitter_roles.join(", ");
        let _ = writeln!(
            out,
            "Nitter fallback instances [{}] ({}, {} configured):",
            nitter_roles,
            self.nitter_source,
            self.nitter_instances.len()
        );
        for inst in &self.nitter_instances {
            let status = if let Some(probe) = &inst.probe {
                probe.format_short()
            } else if inst.demoted {
                "not probed (cached: demoted)".to_owned()
            } else if let Some(healthy) = inst.cached_healthy {
                match inst.cached_latency_ms {
                    Some(ms) => format!(
                        "not probed (cached: {}, {ms}ms)",
                        if healthy { "healthy" } else { "unhealthy" }
                    ),
                    None => format!(
                        "not probed (cached: {})",
                        if healthy { "healthy" } else { "unhealthy" }
                    ),
                }
            } else {
                "not probed".to_owned()
            };
            let _ = writeln!(out, "- {} -> {}", inst.url, status);
        }

        if let (Some(ok_b), Some(ok_n)) = (
            self.reachable_backends_count(),
            self.reachable_nitter_count(),
        ) {
            let _ = writeln!(
                out,
                "Summary: {}/{} primary backends reachable, {}/{} Nitter instances reachable",
                ok_b,
                self.backends.len(),
                ok_n,
                self.nitter_instances.len()
            );
        } else {
            let _ = writeln!(
                out,
                "Summary: {} primary backends configured, {} Nitter instances configured (pass --probe or set RUSTSCRAPLING_DOCTOR_PROBE_X=1 for live checks)",
                self.backends.len(),
                self.nitter_instances.len()
            );
        }
        out
    }
}

fn yahoo_probe_url(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.contains('?') {
        format!("{trimmed}&p=test")
    } else {
        format!("{trimmed}?p=test")
    }
}

fn fxembed_probe_url(base: &str) -> String {
    format!("{}/2/status/20", base.trim_end_matches('/'))
}

fn syndication_probe_url(base: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.contains('?') {
        format!("{trimmed}&id=20&token=a")
    } else {
        format!("{trimmed}?id=20&token=a")
    }
}

fn nitter_probe_url(base: &str) -> String {
    format!("{}/search?f=tweets&q=test", base.trim_end_matches('/'))
}

/// Build an offline X backends health report from explicit endpoint values.
/// Useful for deterministic tests and CLI overrides.
#[allow(clippy::too_many_arguments)]
pub fn build_x_backends_health_report(
    yahoo_base: String,
    yahoo_source: &str,
    fx_base: String,
    fx_source: &str,
    syndication_base: String,
    syndication_source: &str,
    nitter_instances: Vec<String>,
    nitter_source: &str,
    cache_path: Option<&Path>,
) -> XBackendsHealthReport {
    let cache = cache_path.map(load_nitter_cache);
    let now = now_unix_secs();

    let backends = vec![
        XBackendHealthEntry {
            id: "yahoo_realtime".to_owned(),
            name: "Yahoo! Realtime Search".to_owned(),
            probe_url: yahoo_probe_url(&yahoo_base),
            url: yahoo_base,
            roles: vec!["search".into(), "trends".into(), "profile".into()],
            config_source: yahoo_source.to_owned(),
            probe: None,
        },
        XBackendHealthEntry {
            id: "fxembed".to_owned(),
            name: "FxTwitter / FxEmbed".to_owned(),
            probe_url: fxembed_probe_url(&fx_base),
            url: fx_base,
            roles: vec![
                "read".into(),
                "comments".into(),
                "profile".into(),
                "search".into(),
                "trends".into(),
            ],
            config_source: fx_source.to_owned(),
            probe: None,
        },
        XBackendHealthEntry {
            id: "syndication".to_owned(),
            name: "X Syndication".to_owned(),
            probe_url: syndication_probe_url(&syndication_base),
            url: syndication_base,
            roles: vec!["read".into()],
            config_source: syndication_source.to_owned(),
            probe: None,
        },
    ];

    let nitter_entries = nitter_instances
        .into_iter()
        .map(|url| {
            let trimmed = url.trim_end_matches('/').to_owned();
            let cached = cache.as_ref().and_then(|c| c.instances.get(&trimmed));
            let demoted = cached
                .and_then(|st| st.demoted_until_epoch)
                .is_some_and(|until| now < until);
            XNitterInstanceHealth {
                probe_url: nitter_probe_url(&trimmed),
                url: trimmed,
                cached_healthy: cached.map(|st| st.healthy),
                cached_latency_ms: cached.and_then(|st| st.latency_ms),
                demoted,
                probe: None,
            }
        })
        .collect();

    XBackendsHealthReport {
        schema_version: 1,
        probed: false,
        backends,
        nitter_source: nitter_source.to_owned(),
        nitter_roles: vec!["search".into(), "profile".into()],
        nitter_instances: nitter_entries,
    }
}

/// Collect configured X backends from environment variables and defaults without
/// performing any network requests (fast and deterministic for CI / default `rscr doctor`).
pub fn collect_x_backends_health() -> XBackendsHealthReport {
    let (yahoo_base, yahoo_source) = match env_non_empty("RUSTSCRAPLING_YAHOO_REALTIME_BASE_URL") {
        Some(v) => (v.trim_end_matches('/').to_owned(), "env"),
        None => (DEFAULT_YAHOO_REALTIME_BASE.to_owned(), "default"),
    };
    let (fx_base, fx_source) = match env_non_empty("RUSTSCRAPLING_X_FXEMBED_URL") {
        Some(v) => (v.trim_end_matches('/').to_owned(), "env"),
        None => (DEFAULT_FXEMBED_BASE.to_owned(), "default"),
    };
    let (syndication_base, syndication_source) =
        match env_non_empty("RUSTSCRAPLING_X_SYNDICATION_URL") {
            Some(v) => (v.trim_end_matches('/').to_owned(), "env"),
            None => (DEFAULT_SYNDICATION_URL.to_owned(), "default"),
        };

    let (nitter_instances, nitter_source) =
        if let Some(csv) = env_non_empty("RUSTSCRAPLING_X_NITTER_INSTANCES") {
            (normalize_nitter_list(parse_instance_csv(&csv)), "env")
        } else if let Some(path) = env_non_empty("RUSTSCRAPLING_X_NITTER_INSTANCES_FILE") {
            match load_instances_from_file(Path::new(&path)) {
                Ok(list) => (normalize_nitter_list(list), "file"),
                Err(_) => (
                    DEFAULT_NITTER_INSTANCES
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect(),
                    "default",
                ),
            }
        } else {
            (
                DEFAULT_NITTER_INSTANCES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                "default",
            )
        };

    let cache_path = env_non_empty("RUSTSCRAPLING_X_NITTER_CACHE_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(default_nitter_cache_path);

    build_x_backends_health_report(
        yahoo_base,
        yahoo_source,
        fx_base,
        fx_source,
        syndication_base,
        syndication_source,
        nitter_instances,
        nitter_source,
        Some(&cache_path),
    )
}

pub(super) fn collect_x_backends_health_from_xconfig(cfg: &XConfig) -> XBackendsHealthReport {
    let yahoo_source = if cfg.yahoo_realtime_base_url == DEFAULT_YAHOO_REALTIME_BASE {
        "default"
    } else {
        "override"
    };
    let fx_source = if cfg.fx_base_url == DEFAULT_FXEMBED_BASE {
        "default"
    } else {
        "override"
    };
    let syndication_source = if cfg.syndication_url == DEFAULT_SYNDICATION_URL {
        "default"
    } else {
        "override"
    };
    let nitter_source = if cfg.nitter_explicit {
        "override"
    } else {
        "default"
    };
    build_x_backends_health_report(
        cfg.yahoo_realtime_base_url.clone(),
        yahoo_source,
        cfg.fx_base_url.clone(),
        fx_source,
        cfg.syndication_url.clone(),
        syndication_source,
        cfg.nitter_instances.clone(),
        nitter_source,
        Some(&cfg.cache_path),
    )
}

fn normalize_nitter_list(raw: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim().trim_end_matches('/');
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let normalized = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            trimmed.to_owned()
        } else {
            format!("https://{trimmed}")
        };
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    out
}

async fn probe_single_url_with_client(
    client: Arc<HttpClient>,
    probe_url: String,
    accept: &'static str,
    max_bytes: usize,
) -> XBackendProbeResult {
    let started = Instant::now();
    match fetch_checked(&client, &probe_url, accept, max_bytes).await {
        Ok((resp, _body)) => XBackendProbeResult {
            reachable: true,
            http_status: Some(resp.status),
            latency_ms: started.elapsed().as_millis() as u64,
            error_kind: None,
            error: None,
        },
        Err(fail) => XBackendProbeResult {
            reachable: false,
            http_status: fail.status,
            latency_ms: started.elapsed().as_millis() as u64,
            error_kind: Some(fail.kind.as_str().to_owned()),
            error: Some(fail.detail),
        },
    }
}

/// Concurrently probe all configured X backends and Nitter instances using a
/// single shared HTTP client and `JoinSet`, populating live reachability, HTTP
/// status, and latency on the report in deterministic index order.
pub async fn probe_x_backends_health(
    mut report: XBackendsHealthReport,
    timeout: Duration,
    direct: bool,
) -> XBackendsHealthReport {
    let effective_timeout = timeout.max(Duration::from_secs(1));
    let max_bytes = MAX_X_PROBE_BODY_BYTES.min(DEFAULT_MAX_BODY_BYTES);
    let client = match build_http_client(effective_timeout, direct, max_bytes) {
        Ok(c) => Arc::new(c),
        Err(err) => {
            let init_fail = XBackendProbeResult {
                reachable: false,
                http_status: None,
                latency_ms: 0,
                error_kind: Some("transport".to_owned()),
                error: Some(err),
            };
            for entry in &mut report.backends {
                entry.probe = Some(init_fail.clone());
            }
            for inst in &mut report.nitter_instances {
                inst.probe = Some(init_fail.clone());
            }
            report.probed = true;
            return report;
        }
    };

    let mut join_set: JoinSet<(bool, usize, XBackendProbeResult)> = JoinSet::new();
    for (idx, backend) in report.backends.iter().enumerate() {
        let url = backend.probe_url.clone();
        let accept = if backend.id == "yahoo_realtime" {
            "text/html,application/xhtml+xml,*/*;q=0.8"
        } else {
            "application/json,text/html;q=0.9,*/*;q=0.8"
        };
        let c = Arc::clone(&client);
        join_set.spawn(async move {
            let res = probe_single_url_with_client(c, url, accept, max_bytes).await;
            (true, idx, res)
        });
    }

    for (idx, inst) in report.nitter_instances.iter().enumerate() {
        let url = inst.probe_url.clone();
        let c = Arc::clone(&client);
        join_set.spawn(async move {
            let res = probe_single_url_with_client(
                c,
                url,
                "text/html,application/xhtml+xml,*/*;q=0.8",
                max_bytes,
            )
            .await;
            (false, idx, res)
        });
    }

    while let Some(joined) = join_set.join_next().await {
        if let Ok((is_primary, idx, probe)) = joined {
            if is_primary {
                if let Some(entry) = report.backends.get_mut(idx) {
                    entry.probe = Some(probe);
                }
            } else if let Some(inst) = report.nitter_instances.get_mut(idx) {
                inst.probe = Some(probe);
            }
        }
    }

    report.probed = true;
    report
}

/// Blocking helper for `rscr doctor` when live X backend probing is requested
/// (e.g. via `RUSTSCRAPLING_DOCTOR_PROBE_X=1`).
pub fn collect_or_probe_x_backends_for_doctor(probe: bool) -> XBackendsHealthReport {
    let report = collect_x_backends_health();
    if !probe {
        return report;
    }
    let timeout = Duration::from_secs(DEFAULT_X_PROBE_TIMEOUT_SECS);
    match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt.block_on(probe_x_backends_health(report, timeout, false)),
        Err(_) => report,
    }
}

/// Whether `RUSTSCRAPLING_DOCTOR_PROBE_X` enables opt-in live X backend probing in `rscr doctor`.
pub fn doctor_probe_x_env_enabled() -> bool {
    std::env::var("RUSTSCRAPLING_DOCTOR_PROBE_X").is_ok_and(|v| {
        let low = v.trim().to_ascii_lowercase();
        matches!(low.as_str(), "1" | "true" | "yes" | "on")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x_backends_health_offline_report_covers_roles_and_nitter_in_text_and_json() {
        let report = build_x_backends_health_report(
            "https://search.yahoo.co.jp/realtime/search".into(),
            "default",
            "https://api.fxtwitter.com".into(),
            "default",
            "https://cdn.syndication.twimg.com/tweet-result".into(),
            "default",
            vec![
                "https://nitter.mie.foundation".into(),
                "https://xcancel.com".into(),
            ],
            "default",
            None,
        );

        assert!(!report.probed);
        assert_eq!(report.reachable_backends_count(), None);
        assert_eq!(report.reachable_nitter_count(), None);

        let json_val = report.to_json();
        assert_eq!(json_val["schema_version"], 1);
        assert_eq!(json_val["probed"], false);
        assert_eq!(json_val["summary"]["configured_backends"], 3);
        assert_eq!(json_val["summary"]["configured_nitter_instances"], 2);
        assert!(json_val["summary"]["reachable_backends"].is_null());

        let backends = json_val["backends"].as_array().expect("backends array");
        assert_eq!(backends.len(), 3);
        assert_eq!(backends[0]["id"], "yahoo_realtime");
        assert_eq!(backends[0]["roles"], json!(["search", "trends", "profile"]));
        assert_eq!(backends[1]["id"], "fxembed");
        assert_eq!(
            backends[1]["roles"],
            json!(["read", "comments", "profile", "search", "trends"])
        );
        assert_eq!(backends[2]["id"], "syndication");
        assert_eq!(backends[2]["roles"], json!(["read"]));
        assert_eq!(json_val["nitter"]["roles"], json!(["search", "profile"]));
        assert_eq!(json_val["nitter"]["count"], 2);

        let text = report.to_text();
        assert!(text.contains("X Backends Health (probed: no)"));
        assert!(text.contains("Yahoo! Realtime Search [search, trends, profile]"));
        assert!(text.contains("FxTwitter / FxEmbed [read, comments, profile, search, trends]"));
        assert!(text.contains("X Syndication [read]"));
        assert!(text.contains("Nitter fallback instances [search, profile]"));
        assert!(text.contains("https://nitter.mie.foundation -> not probed"));
        assert!(text.contains("https://xcancel.com -> not probed"));
    }

    #[test]
    fn x_backends_health_live_probe_reports_status_latency_and_bot_walls() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock X backends server");
        let addr = listener.local_addr().expect("local addr");
        let base = format!("http://{addr}");

        let server = thread::spawn(move || {
            for _ in 0..5 {
                if let Ok((mut stream, _)) = listener.accept() {
                    thread::spawn(move || {
                        let mut buf = [0u8; 2048];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (status_line, extra_headers, body) = if path.starts_with("/yahoo") {
                            (
                                "200 OK",
                                "Content-Type: text/html\r\n",
                                "<html><body>OK</body></html>",
                            )
                        } else if path.starts_with("/fx/") {
                            (
                                "200 OK",
                                "Content-Type: application/json\r\n",
                                "{\"code\":200}",
                            )
                        } else if path.starts_with("/syndication") {
                            (
                                "503 Service Unavailable",
                                "Content-Type: text/plain\r\n",
                                "unavailable",
                            )
                        } else if path.starts_with("/nitter-ok/") {
                            (
                                "200 OK",
                                "Content-Type: text/html\r\n",
                                "<html><body>OK</body></html>",
                            )
                        } else {
                            (
                                "403 Forbidden",
                                "Content-Type: text/html\r\ncf-mitigated: challenge\r\n",
                                "<html><title>Just a moment...</title></html>",
                            )
                        };
                        let resp = format!(
                            "HTTP/1.1 {status_line}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    });
                }
            }
        });

        let report = build_x_backends_health_report(
            format!("{base}/yahoo"),
            "override",
            format!("{base}/fx"),
            "override",
            format!("{base}/syndication"),
            "override",
            vec![format!("{base}/nitter-ok"), format!("{base}/nitter-cf")],
            "override",
            None,
        );

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let probed = rt.block_on(probe_x_backends_health(
            report,
            Duration::from_secs(5),
            true,
        ));
        let _ = server.join();

        assert!(probed.probed);
        assert_eq!(probed.reachable_backends_count(), Some(2));
        assert_eq!(probed.reachable_nitter_count(), Some(1));

        let j = probed.to_json();
        assert_eq!(j["probed"], true);
        assert_eq!(j["summary"]["reachable_backends"], 2);
        assert_eq!(j["summary"]["reachable_nitter_instances"], 1);
        assert_eq!(j["backends"][0]["probe"]["reachable"], true);
        assert_eq!(j["backends"][0]["probe"]["http_status"], 200);
        assert!(j["backends"][0]["probe"]["latency_ms"].is_u64());
        assert_eq!(j["backends"][1]["probe"]["reachable"], true);
        assert_eq!(j["backends"][1]["probe"]["http_status"], 200);
        assert_eq!(j["backends"][2]["probe"]["reachable"], false);
        assert_eq!(j["backends"][2]["probe"]["http_status"], 503);
        assert_eq!(j["backends"][2]["probe"]["error_kind"], "upstream_error");

        let nitter = j["nitter"]["instances"].as_array().expect("nitter array");
        assert_eq!(nitter[0]["probe"]["reachable"], true);
        assert_eq!(nitter[0]["probe"]["http_status"], 200);
        assert_eq!(nitter[1]["probe"]["reachable"], false);
        assert_eq!(nitter[1]["probe"]["http_status"], 403);
        assert_eq!(nitter[1]["probe"]["error_kind"], "bot_wall");

        let text = probed.to_text();
        assert!(text.contains("X Backends Health (probed: yes)"));
        assert!(text.contains("Yahoo! Realtime Search [search, trends, profile] (override):"));
        assert!(text.contains("OK (HTTP 200,"));
        assert!(text.contains("FAIL (HTTP 503,"));
        assert!(text.contains("FAIL (HTTP 403,"));
        assert!(text.contains("bot_wall:"));
        assert!(text
            .contains("Summary: 2/3 primary backends reachable, 1/2 Nitter instances reachable"));
    }
}
