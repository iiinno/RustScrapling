//! Adapter to the shared acquisition policy; enabled after HTTP integration.
use crate::{DaemonError, FetchBackend, FetchFuture, FetchRequest, FetchResult, FetchTier};
use rustscrapling_fetch::{FetchErrorKind, FetchTier as PolicyTier, Fetcher};
use rustscrapling_http::HttpRequest;

pub struct FetcherBackend(pub Fetcher);

impl FetchBackend for FetcherBackend {
    fn fetch<'a>(&'a self, request: FetchRequest) -> FetchFuture<'a> {
        Box::pin(async move {
            let mut http = HttpRequest::new(request.method, request.url);
            http.headers = request.headers;
            http.body = request.body;
            let policy_tier = match request.tier {
                FetchTier::Auto => PolicyTier::Auto,
                FetchTier::Http => PolicyTier::Http,
                FetchTier::Browser => PolicyTier::Browser,
                FetchTier::Headed => PolicyTier::Headed,
            };
            let response = if request.learned_route {
                self.0
                    .fetch_from_hedged(http, policy_tier, request.hedge_browser)
                    .await
            } else {
                self.0.fetch(http, policy_tier).await
            }
            .map_err(|e| {
                if request.hedge_browser && !e.attempts.is_empty() {
                    let trace = e
                        .attempts
                        .iter()
                        .map(|a| format!("{}:{}:{}ms", a.tier, a.kind, a.ms))
                        .collect::<Vec<_>>()
                        .join(",");
                    eprintln!(
                        "daemon hedge failure: kind={} attempts=[{trace}]",
                        e.kind.as_str()
                    );
                }
                DaemonError {
                kind: e.kind.as_str().into(),
                status: e.status,
                // Never relay backend/URL/proxy diagnostic text over IPC:
                // it may contain userinfo or proxy credentials.
                message: "acquisition backend request failed".into(),
                hint: match e.kind {
                    FetchErrorKind::Timeout => "Increase timeout or retry later".into(),
                    FetchErrorKind::Tls => "Check CA trust".into(),
                    FetchErrorKind::TlsHandshake
                    | FetchErrorKind::ConnectionRefused
                    | FetchErrorKind::ConnectionReset
                    | FetchErrorKind::UnexpectedEof => e.hint,
                    FetchErrorKind::Dns => "Check DNS and hostname".into(),
                    FetchErrorKind::Blocked => "Respect source access restrictions".into(),
                    FetchErrorKind::RateLimited => {
                        "Wait for Retry-After or lower request rate".into()
                    }
                    FetchErrorKind::BrowserUnavailable => "Configure a compatible browser".into(),
                    FetchErrorKind::BrowserSandboxUnavailable => {
                        "Run as a non-root user with user namespaces enabled, or opt in with --chrome-no-sandbox or RUSTSCRAPLING_CHROME_NO_SANDBOX=1".into()
                    }
                    FetchErrorKind::Empty
                    | FetchErrorKind::NeedsRendering
                    | FetchErrorKind::ThinContent => {
                        "Use a browser tier or inspect the source content".into()
                    }
                    FetchErrorKind::RenderFailed => {
                        "Retry with another browser engine or inspect page JS errors".into()
                    }
                    FetchErrorKind::DecodeFailed => "Inspect the declared charset".into(),
                    FetchErrorKind::PdfEncrypted => "Provide an unencrypted PDF".into(),
                    FetchErrorKind::PdfImageOnly => "Run OCR on the image-only PDF".into(),
                    FetchErrorKind::UnsupportedContent => {
                        "Inspect the response content type and payload".into()
                    }
                    FetchErrorKind::Proxy => "Check proxy configuration".into(),
                    FetchErrorKind::Plugin => {
                        "Check the configured LimitBreak plugin or hook".into()
                    }
                    FetchErrorKind::AuthRequired => {
                        "Re-authenticate with `rustscrapling auth login` or `rustscrapling auth add <domain>`".into()
                    }
                    FetchErrorKind::AuthConsentRequired => {
                        "Complete provider consent interactively or specify --account <email>".into()
                    }
                    FetchErrorKind::AuthScope => {
                        "Grant the target domain explicitly with `rustscrapling auth add <domain>` (GET/HEAD only)".into()
                    }
                    FetchErrorKind::AuthBusy => {
                        "Close the other process using this auth profile and retry".into()
                    }
                    FetchErrorKind::AuthStore => {
                        "Check auth profile permissions (0700), grants.json (0600), and OS keyring".into()
                    }
                    _ => "Inspect request parameters and retry".into(),
                },
            }})
            ?;
            let tier = match response.tier {
                PolicyTier::Auto => FetchTier::Auto,
                PolicyTier::Http => FetchTier::Http,
                PolicyTier::Browser => FetchTier::Browser,
                PolicyTier::Headed => FetchTier::Headed,
            };
            let actions = response
                .actions
                .into_iter()
                .map(|a| crate::protocol::PerformedAction {
                    kind: match a.kind {
                        rustscrapling_fetch::PerformedActionKind::Consent => "consent".into(),
                        rustscrapling_fetch::PerformedActionKind::Expand => "expand".into(),
                        rustscrapling_fetch::PerformedActionKind::Scroll => "scroll".into(),
                    },
                    target: a.target,
                })
                .collect();
            let auth = response.auth.map(|a| crate::protocol::AuthMetadata {
                session: a.session,
                domain: a.domain,
                cookies_sent: a.cookies_sent,
                refreshed: a.refreshed,
            });
            Ok(FetchResult {
                status: response.status,
                final_url: response.final_url,
                headers: response.headers,
                body: response.body,
                tier,
                protocol: response.protocol,
                actions,
                auth,
            })
        })
    }
}
