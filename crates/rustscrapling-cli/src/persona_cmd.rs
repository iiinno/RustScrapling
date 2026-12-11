//! `rscr persona` — inspect built-in personas and run cross-layer consistency self-checks (#310).

use clap::{Args, Subcommand};
use rustscrapling_fetch::{Persona, PersonaAuditReport};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest, Protocol};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

#[derive(Args)]
pub struct PersonaArgs {
    #[command(subcommand)]
    pub action: PersonaAction,
}

#[derive(Subcommand)]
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
        /// Exit non-zero if any error-level contradiction is detected.
        #[arg(long)]
        strict: bool,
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
            strict,
        } => run_check(
            &name,
            impersonate.as_deref(),
            timezone.as_deref(),
            locale.as_deref(),
            accept_language.as_deref(),
            observe,
            strict,
        ),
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

fn run_check(
    name: &str,
    impersonate: Option<&str>,
    timezone: Option<&str>,
    locale: Option<&str>,
    accept_language: Option<&str>,
    observe: bool,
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

    let ok = definition_audit.ok && observed_audit.as_ref().is_none_or(|a| a.ok);
    let consistent =
        definition_audit.consistent && observed_audit.as_ref().is_none_or(|a| a.consistent);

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
    println!("{report}");

    if strict && !ok {
        return Err(typed_error(
            "persona_inconsistent",
            &format!(
                "persona '{}' failed strict consistency check ({} error(s))",
                persona.id, definition_audit.error_count
            ),
            "Fix the reported cross-layer contradictions or select a consistent preset",
        ));
    }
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
