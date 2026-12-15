//! `rscr persona` — inspect built-in personas, run cross-layer consistency
//! self-checks (#310), and verify/capture TLS & HTTP/2 transport profiles (#312).

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::{Args, Subcommand};
use rustscrapling_fetch::{
    audit_transport_alignment, parse_http2_client_frames, parse_tls_client_hello,
    ObservedHttp2Signals, ObservedTlsSignals, ObservedTransportSignals, Persona,
    PersonaAuditReport, TransportAuditReport, TransportProfile, HTTP2_CLIENT_PREFACE,
};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest, Protocol};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Args, Debug, Clone)]
pub struct PersonaArgs {
    #[command(subcommand)]
    pub action: PersonaAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum PersonaAction {
    /// List all built-in persona presets.
    List,
    /// Print the full JSON definition of a persona preset or JSON file.
    Show {
        /// Built-in preset name (e.g. chrome_mac_ja) or path to a persona JSON file.
        name: String,
    },
    /// Validate cross-layer consistency of a persona, optionally probing a local observation server.
    Check {
        /// Built-in preset name or path to a persona JSON file (defaults to chrome_win_en).
        #[arg(default_value = "chrome_win_en")]
        name: String,
        /// Optional TLS/HTTP2 impersonation override to test for contradictions.
        #[arg(long)]
        impersonate: Option<String>,
        /// Optional IANA timezone override to test for contradictions.
        #[arg(long)]
        timezone: Option<String>,
        /// Optional BCP 47 locale override to test for contradictions.
        #[arg(long)]
        locale: Option<String>,
        /// Optional Accept-Language override to test for contradictions.
        #[arg(long)]
        accept_language: Option<String>,
        /// Spin up a local loopback observation server and verify the actual HTTP headers sent on the wire.
        #[arg(long)]
        observe: bool,
        /// Spin up a local loopback TLS/HTTP2 observer and verify wire TLS ClientHello and HTTP/2 SETTINGS/pseudo-headers.
        #[arg(long)]
        observe_transport: bool,
        /// Optional path to a TransportProfile JSON/TOML file to audit against (defaults to the persona's built-in profile).
        #[arg(long)]
        profile: Option<PathBuf>,
        /// Exit non-zero if any error-level contradiction or transport mismatch is detected.
        #[arg(long)]
        strict: bool,
    },
    /// Capture a live loopback TLS/HTTP2 transport profile and save it to a JSON or TOML file.
    CaptureTransport {
        /// Built-in preset name or path to a persona JSON file (defaults to chrome_win_en).
        #[arg(default_value = "chrome_win_en")]
        name: String,
        /// Optional TLS/HTTP2 impersonation override to capture.
        #[arg(long)]
        impersonate: Option<String>,
        /// Output file path (.json or .toml) for the captured transport profile.
        #[arg(long)]
        out: PathBuf,
    },
}

fn typed_error(kind: &str, message: &str, hint: &str) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message,
            "hint": hint,
        }
    })
    .to_string()
}

pub fn run(args: PersonaArgs) -> Result<(), String> {
    match args.action {
        PersonaAction::List => run_list(),
        PersonaAction::Show { name } => run_show(&name),
        PersonaAction::Check {
            name,
            impersonate,
            timezone,
            locale,
            accept_language,
            observe,
            observe_transport,
            profile,
            strict,
        } => run_check(
            &name,
            impersonate.as_deref(),
            timezone.as_deref(),
            locale.as_deref(),
            accept_language.as_deref(),
            observe,
            observe_transport,
            profile.as_deref(),
            strict,
        ),
        PersonaAction::CaptureTransport {
            name,
            impersonate,
            out,
        } => run_capture_transport(&name, impersonate.as_deref(), &out),
    }
}

fn run_list() -> Result<(), String> {
    let presets: Vec<_> = Persona::preset_names()
        .iter()
        .filter_map(|name| {
            let p = Persona::preset(name).ok()?;
            Some(p.metadata())
        })
        .collect();
    let doc = json!({
        "schema_version": 1,
        "presets": presets,
    });
    println!("{doc}");
    Ok(())
}

fn run_show(name: &str) -> Result<(), String> {
    let persona = Persona::load(name).map_err(|e| {
        typed_error(
            "invalid_arguments",
            &e.to_string(),
            "Run `rscr persona list` to see available presets, or pass a valid persona JSON file",
        )
    })?;
    let audit = persona.audit();
    let doc = json!({
        "schema_version": 1,
        "persona": persona,
        "audit": audit,
    });
    println!("{doc}");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_check(
    name: &str,
    impersonate: Option<&str>,
    timezone: Option<&str>,
    locale: Option<&str>,
    accept_language: Option<&str>,
    observe: bool,
    observe_transport: bool,
    profile_path: Option<&Path>,
    strict: bool,
) -> Result<(), String> {
    let base = Persona::load(name).map_err(|e| {
        typed_error(
            "invalid_arguments",
            &e.to_string(),
            "Run `rscr persona list` to see available presets, or pass a valid persona JSON file",
        )
    })?;
    let persona = base.with_overrides(impersonate, timezone, locale, accept_language);
    let definition_audit = persona.audit();

    let (observed_headers, observed_audit): (
        Option<Vec<(String, String)>>,
        Option<PersonaAuditReport>,
    ) = if observe {
        let headers = observe_persona_over_loopback(&persona)?;
        let audit = persona.audit_observed_headers(&headers);
        (Some(headers), Some(audit))
    } else {
        (None, None)
    };

    let (declared_transport, observed_transport, transport_audit): (
        Option<TransportProfile>,
        Option<ObservedTransportSignals>,
        Option<TransportAuditReport>,
    ) = if observe_transport {
        let declared = match profile_path {
            Some(path) => TransportProfile::load_from_file(path).map_err(|e| {
                typed_error(
                    "invalid_arguments",
                    &e.to_string(),
                    "Pass a valid TransportProfile JSON or TOML file via --profile",
                )
            })?,
            None => TransportProfile::for_persona(&persona),
        };
        let observed = observe_transport_over_loopback(&persona)?;
        let audit = audit_transport_alignment(&declared, &observed);
        (Some(declared), Some(observed), Some(audit))
    } else {
        (None, None, None)
    };

    let ok = definition_audit.ok
        && observed_audit.as_ref().is_none_or(|a| a.ok)
        && transport_audit.as_ref().is_none_or(|a| a.ok);
    let consistent = definition_audit.consistent
        && observed_audit.as_ref().is_none_or(|a| a.consistent)
        && transport_audit.as_ref().is_none_or(|a| a.aligned);

    let total_errors = definition_audit.error_count
        + observed_audit.as_ref().map_or(0, |a| a.error_count)
        + transport_audit.as_ref().map_or(0, |a| a.error_count);

    let mut report = json!({
        "schema_version": 1,
        "ok": ok,
        "consistent": consistent,
        "persona": persona.metadata_from_audit(&definition_audit),
        "definition_audit": definition_audit,
    });
    if let Some(obs_audit) = observed_audit {
        report["observed_audit"] = json!(obs_audit);
    }
    if let Some(obs_headers) = observed_headers {
        report["observed_headers"] = json!(obs_headers);
    }
    if let Some(decl_tp) = declared_transport {
        report["transport_profile"] = json!(decl_tp);
    }
    if let Some(obs_tp) = observed_transport {
        report["observed_transport"] = json!(obs_tp);
    }
    if let Some(tp_audit) = transport_audit {
        report["transport_audit"] = json!(tp_audit);
    }
    println!("{report}");

    if strict && !ok {
        return Err(typed_error(
            "persona_inconsistent",
            &format!(
                "persona '{}' failed strict consistency check ({} error(s))",
                persona.id, total_errors
            ),
            "Fix the reported cross-layer contradictions or transport mismatches, or refresh the transport profile",
        ));
    }
    Ok(())
}

fn run_capture_transport(name: &str, impersonate: Option<&str>, out: &Path) -> Result<(), String> {
    let base = Persona::load(name).map_err(|e| {
        typed_error(
            "invalid_arguments",
            &e.to_string(),
            "Run `rscr persona list` to see available presets, or pass a valid persona JSON file",
        )
    })?;
    let persona = base.with_overrides(impersonate, None, None, None);
    let observed = observe_transport_over_loopback(&persona)?;
    let profile = TransportProfile::from_observed(&persona, &observed);
    profile.save_to_file(out).map_err(|e| {
        typed_error(
            "io",
            &e.to_string(),
            "Check that the --out path is writable",
        )
    })?;
    let doc = json!({
        "schema_version": 1,
        "ok": true,
        "out": out.display().to_string(),
        "profile": profile,
    });
    println!("{doc}");
    Ok(())
}

/// Bind a one-shot local loopback HTTP server, send a real request using
/// `HttpClient` configured with `persona`, and return the raw headers observed.
fn observe_persona_over_loopback(persona: &Persona) -> Result<Vec<(String, String)>, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| typed_error("transport", &e.to_string(), "Check Tokio runtime"))?;

    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| typed_error("transport", &e.to_string(), "Failed to bind loopback"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| typed_error("transport", &e.to_string(), "Failed to read local addr"))?;

        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = Vec::with_capacity(4096);
                let mut chunk = [0u8; 2048];
                while let Ok(n) = socket.read(&mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 16_384 {
                        break;
                    }
                }
                let raw = String::from_utf8_lossy(&buf);
                for line in raw.lines().skip(1) {
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        captured.push((k.trim().to_ascii_lowercase(), v.trim().to_owned()));
                    }
                }
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
                let _ = socket.shutdown().await;
            }
            captured
        });

        let opts = HttpOptions {
            impersonate: Some(persona.impersonate_profile().to_owned()),
            protocol: Protocol::Http1,
            direct: true,
            retries: 0,
            ..HttpOptions::default()
        };
        let client = HttpClient::new(opts).map_err(|e| {
            typed_error(
                e.kind.as_str(),
                &e.message,
                "Check persona.tls_profile matches a supported impersonate profile",
            )
        })?;
        let mut req = HttpRequest::get(format!("http://{addr}/observe"));
        persona.apply_to_http_request(&mut req);
        let _ = client.request(req).await.map_err(|e| {
            typed_error(
                e.kind.as_str(),
                &e.message,
                "Local loopback observation request failed",
            )
        })?;

        server
            .await
            .map_err(|e| typed_error("transport", &e.to_string(), "Observation server join failed"))
    })
}

/// Bind one-shot local loopback TLS and HTTP/2 observers, connect using
/// `HttpClient` configured with `persona`, and parse the real wire signals.
fn observe_transport_over_loopback(persona: &Persona) -> Result<ObservedTransportSignals, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| typed_error("transport", &e.to_string(), "Check Tokio runtime"))?;

    runtime.block_on(async {
        let tls = observe_tls_client_hello(persona).await?;
        let http2 = observe_http2_preface_and_frames(persona).await?;
        Ok(ObservedTransportSignals {
            tls: Some(tls),
            http2: Some(http2),
            http3_attempted: false,
        })
    })
}

async fn observe_tls_client_hello(persona: &Persona) -> Result<ObservedTlsSignals, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| typed_error("transport", &e.to_string(), "Failed to bind TLS observer"))?;
    let addr = listener.local_addr().map_err(|e| {
        typed_error(
            "transport",
            &e.to_string(),
            "Failed to read TLS observer addr",
        )
    })?;

    let server = tokio::spawn(async move {
        let mut buf = Vec::with_capacity(2048);
        if let Ok(Ok((mut socket, _))) =
            tokio::time::timeout(Duration::from_secs(5), listener.accept()).await
        {
            let mut chunk = [0u8; 2048];
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, socket.read(&mut chunk)).await {
                    Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                    Ok(Ok(n)) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() >= 5 {
                            let record_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
                            if buf.len() >= 5 + record_len || buf.len() >= 16_384 {
                                break;
                            }
                        }
                    }
                }
            }
            // Send a TLS fatal alert (internal_error) so the client terminates immediately.
            let _ = socket
                .write_all(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x50])
                .await;
            let _ = socket.shutdown().await;
        }
        buf
    });

    let opts = HttpOptions {
        impersonate: Some(persona.impersonate_profile().to_owned()),
        protocol: Protocol::Auto,
        direct: true,
        verify_tls: false,
        retries: 0,
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(3),
        read_timeout: Duration::from_secs(3),
        ..HttpOptions::default()
    };
    let client = HttpClient::new(opts).map_err(|e| {
        typed_error(
            e.kind.as_str(),
            &e.message,
            "Check persona.tls_profile matches a supported impersonate profile",
        )
    })?;
    let mut req = HttpRequest::get(format!("https://{addr}/observe-tls"));
    persona.apply_to_http_request(&mut req);
    // Expected to fail with TLS alert after ClientHello is sent.
    let _ = client.request(req).await;

    let raw = server
        .await
        .map_err(|e| typed_error("transport", &e.to_string(), "TLS observer join failed"))?;
    parse_tls_client_hello(&raw).map_err(|e| {
        typed_error(
            "transport",
            &e.to_string(),
            "Local TLS observer failed to parse ClientHello",
        )
    })
}

async fn observe_http2_preface_and_frames(
    persona: &Persona,
) -> Result<ObservedHttp2Signals, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| typed_error("transport", &e.to_string(), "Failed to bind H2 observer"))?;
    let addr = listener.local_addr().map_err(|e| {
        typed_error(
            "transport",
            &e.to_string(),
            "Failed to read H2 observer addr",
        )
    })?;

    let server = tokio::spawn(async move {
        let mut buf = Vec::with_capacity(4096);
        if let Ok(Ok((mut socket, _))) =
            tokio::time::timeout(Duration::from_secs(5), listener.accept()).await
        {
            let mut chunk = [0u8; 2048];
            let mut sent_server_settings = false;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            while tokio::time::Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match tokio::time::timeout(remaining, socket.read(&mut chunk)).await {
                    Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                    Ok(Ok(n)) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if !sent_server_settings && buf.starts_with(HTTP2_CLIENT_PREFACE) {
                            // Server empty SETTINGS + SETTINGS ACK so client sends HEADERS.
                            let _ = socket
                                .write_all(&[
                                    0, 0, 0, 0x04, 0x00, 0, 0, 0, 0, // SETTINGS
                                    0, 0, 0, 0x04, 0x01, 0, 0, 0, 0, // SETTINGS ACK
                                ])
                                .await;
                            sent_server_settings = true;
                        }
                        if h2_buffer_has_settings_and_headers(&buf) || buf.len() >= 16_384 {
                            break;
                        }
                    }
                }
            }
            // Send minimal HTTP/2 200 OK HEADERS (stream 1, END_STREAM|END_HEADERS, :status 200 = 0x88)
            let _ = socket
                .write_all(&[0, 0, 1, 0x01, 0x05, 0, 0, 0, 1, 0x88])
                .await;
            let _ = socket.shutdown().await;
        }
        buf
    });

    let opts = HttpOptions {
        impersonate: Some(persona.impersonate_profile().to_owned()),
        protocol: Protocol::Http2,
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(5),
        connect_timeout: Duration::from_secs(3),
        read_timeout: Duration::from_secs(3),
        ..HttpOptions::default()
    };
    let client = HttpClient::new(opts).map_err(|e| {
        typed_error(
            e.kind.as_str(),
            &e.message,
            "Check persona.tls_profile matches a supported impersonate profile",
        )
    })?;
    let mut req = HttpRequest::get(format!("http://{addr}/observe-h2"));
    persona.apply_to_http_request(&mut req);
    let _ = client.request(req).await;

    let raw = server
        .await
        .map_err(|e| typed_error("transport", &e.to_string(), "H2 observer join failed"))?;
    parse_http2_client_frames(&raw).map_err(|e| {
        typed_error(
            "transport",
            &e.to_string(),
            "Local HTTP/2 observer failed to parse client frames",
        )
    })
}

fn h2_buffer_has_settings_and_headers(buf: &[u8]) -> bool {
    if !buf.starts_with(HTTP2_CLIENT_PREFACE) {
        return false;
    }
    let mut pos = HTTP2_CLIENT_PREFACE.len();
    let mut has_settings = false;
    let mut has_headers = false;
    while pos + 9 <= buf.len() {
        let len =
            ((buf[pos] as usize) << 16) | ((buf[pos + 1] as usize) << 8) | (buf[pos + 2] as usize);
        let ftype = buf[pos + 3];
        let flags = buf[pos + 4];
        pos += 9;
        if pos + len > buf.len() {
            return false;
        }
        if ftype == 0x04 && (flags & 0x01) == 0 {
            has_settings = true;
        } else if ftype == 0x01 {
            has_headers = true;
        }
        pos += len;
    }
    has_settings && has_headers
}
