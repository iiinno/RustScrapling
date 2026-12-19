//! Two-engine [`BrowserLadder`] fallback routing and protocol fallback notes.

use crate::content::content_defect;
use crate::types::{
    BrowserBackend, BrowserFuture, FetchError, FetchErrorKind, FetchResponse, FetchTier,
};
use crate::waf::{classify_waf, WafVendor};
use crate::{domain, is_challenge, visible_text_len, MIN_USEFUL_TEXT};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use url::Url;

/// Why a [`BrowserLadder`] left its first browser.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    /// The page was an interstitial, a 403/429 refusal, or a CAPTCHA.
    Blocked,
    /// The document rendered less than a usable article (JavaScript shell).
    ThinContent,
    /// The primary browser did not answer within its budget.
    Timeout,
    /// Any other browser or transport failure.
    Error,
    /// The primary browser could not be started at all.
    Unavailable,
}

impl FallbackReason {
    /// The word this reason carries in a `protocol` note.
    pub fn label(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::ThinContent => "thin_content",
            Self::Timeout => "timeout",
            Self::Error => "error",
            Self::Unavailable => "unavailable",
        }
    }
}

/// The engine switch a [`BrowserLadder`] recorded on a response.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct FallbackNote {
    /// Engine that produced the returned page.
    pub browser: String,
    pub reason: FallbackReason,
    /// Status the primary engine reported, when it produced a page at all.
    pub primary_status: Option<u16>,
}

/// Marker that separates the fallback note from the transport name in
/// [`FetchResponse::protocol`]. The response shape is shared with callers that
/// build it literally, so the note travels in the existing transport field
/// rather than a new member nobody can see.
pub const FALLBACK_PROTOCOL_KEY: &str = "fallback=";

/// Shown when a browser tier is asked for and no browser was found.
pub(crate) const NO_BROWSER_HINT: &str =
    "use `rscr auto <URL> --md` or `rscr get <URL> --md` for HTTP fetching without a browser, or run `rustscrapling install obscura` / pass --obscura-path, --chrome-path or --cdp-url";

impl FallbackNote {
    /// Read the note back out of a response's `protocol` value.
    pub fn from_protocol(protocol: &str) -> Option<Self> {
        let mut browser = None;
        let mut reason = None;
        let mut primary_status = None;
        for part in protocol.split("; ") {
            let Some((key, value)) = part.split_once('=') else {
                continue;
            };
            match key {
                "fallback" => browser = Some(value.to_owned()),
                "reason" => {
                    reason = Some(match value {
                        "blocked" => FallbackReason::Blocked,
                        "thin_content" => FallbackReason::ThinContent,
                        "timeout" => FallbackReason::Timeout,
                        "unavailable" => FallbackReason::Unavailable,
                        _ => FallbackReason::Error,
                    })
                }
                "status" => primary_status = value.parse::<u16>().ok(),
                _ => {}
            }
        }
        Some(Self {
            browser: browser?,
            reason: reason?,
            primary_status,
        })
    }

    /// Render this note into a `protocol` value, keeping the transport name in
    /// `base` (e.g. `CDP`) when there is one. Callers that own the browser
    /// themselves — the MCP executor — record a switch in the same field the
    /// CLI receipt prints.
    pub fn to_protocol(&self, base: Option<&str>) -> String {
        self.render(base)
    }

    fn render(&self, base: Option<&str>) -> String {
        use std::fmt::Write as _;
        let base_str = match base {
            Some(base) if !base.is_empty() => base,
            _ => "CDP",
        };
        let mut value = String::with_capacity(base_str.len() + self.browser.len() + 48);
        value.push_str(base_str);
        value.push_str("; fallback=");
        value.push_str(&self.browser);
        value.push_str("; reason=");
        value.push_str(self.reason.label());
        if let Some(status) = self.primary_status {
            let _ = write!(value, "; status={status}");
        }
        value
    }
}

/// The recorded engine switch of a response, when a ladder served it.
pub fn fallback_note(response: &FetchResponse) -> Option<FallbackNote> {
    let protocol = response.protocol.as_deref()?;
    FallbackNote::from_protocol(protocol)
}

/// Whether a captured page is worth a second engine, and why.
///
/// This is the rule [`BrowserLadder`] applies, exposed for callers that own the
/// browser session themselves (the MCP executor navigates one long-lived page
/// and cannot hand the ladder a [`BrowserBackend`]). Any recognized WAF
/// challenge/block escalates as [`FallbackReason::Blocked`] (D-041, D-061);
/// a bare 403 without WAF markers stays on the primary.
pub fn ladder_page_reason(status: u16, body: &[u8]) -> Option<FallbackReason> {
    classify_waf(status, &[], body)
        .filter(|vendor| vendor.browser_bypassable())
        .map(|_| FallbackReason::Blocked)
}

/// Whether a response is a Cloudflare challenge: the interstitial's own
/// markers, or Cloudflare's `cf-mitigated: challenge` header (D-041).
pub fn cloudflare_challenge(headers: &[(String, String)], body: &[u8]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("cf-mitigated") && value.trim().eq_ignore_ascii_case("challenge")
    }) || is_challenge(body)
}

/// Whether the second engine's page should replace the primary's: it is a
/// usable page, it got past a refusal the primary's page still shows, or it
/// carries more of the document than the primary's did. A cleared challenge
/// wins even when the page behind it is short: the interstitial often has
/// more text than that page, and keeping it returned the challenge's 403
/// (D-045).
pub fn ladder_page_improves(fallback: (u16, &[u8]), primary: (u16, &[u8])) -> bool {
    if post_render_failed(fallback.0, fallback.1) {
        return false;
    }
    let fallback_blocked = blocked_page(fallback.0, fallback.1);
    if !fallback_blocked
        && crate::escalate::visible_text_len_bounded(fallback.1, MIN_USEFUL_TEXT)
            .is_none_or(|visible| visible >= MIN_USEFUL_TEXT)
    {
        return true;
    }
    (blocked_page(primary.0, primary.1) && !fallback_blocked)
        || (post_render_failed(primary.0, primary.1)
            && (200..300).contains(&fallback.0)
            && !fallback_blocked)
        || visible_text_len(fallback.1).unwrap_or_default()
            > visible_text_len(primary.1).unwrap_or_default()
}

/// Two browsers in priority order, used as a single [`BrowserBackend`].
///
/// The primary is asked first. The secondary is the Chrome WAF engine (D-041,
/// D-061): it is asked once when the primary answers with a recognized WAF
/// challenge/block or cannot start, and its result is kept when it is at least
/// as usable. A host seen behind a WAF vendor is remembered, and its later
/// pages go to the secondary directly with that vendor's strategy. The switch
/// is recorded on the response `protocol` ([`FALLBACK_PROTOCOL_KEY`]) so a
/// caller can tell that the configured default browser did not produce the
/// page. When the secondary is absent from the deployment, nothing changes: the
/// primary's typed error is returned as it was.
pub struct BrowserLadder {
    primary: Arc<dyn BrowserBackend>,
    secondary: Arc<dyn BrowserBackend>,
    primary_name: String,
    secondary_name: String,
    /// The primary is a lightweight engine whose gaps (a thin render, a plain
    /// refusal, a failed or slow navigation) the secondary fills.
    light_primary: bool,
    /// Hosts whose pages go to the secondary directly.
    secondary_hosts: Remembered<SecondaryHost>,
    /// Thin pages the secondary read no better, with the defect the caller saw
    /// (`None` for a short page that is still usable).
    no_better_urls: Remembered<Option<FetchErrorKind>>,
}

/// Why a host is served by the secondary engine.
#[derive(Debug, Clone, Copy)]
struct SecondaryHost {
    reason: FallbackReason,
    /// The vendor whose challenge the host showed; `None` for a render gap.
    waf: Option<WafVendor>,
}

/// A bounded in-memory map whose entries expire.
struct Remembered<T>(std::sync::Mutex<HashMap<String, (T, Instant)>>);

impl<T: Copy> Remembered<T> {
    fn new() -> Self {
        Self(std::sync::Mutex::new(HashMap::new()))
    }

    fn insert(&self, key: String, value: T, ttl: Duration) {
        let now = Instant::now();
        let mut entries = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if entries.len() >= MAX_REMEMBERED && !entries.contains_key(&key) {
            entries.retain(|_, (_, expires)| *expires > now);
            if entries.len() >= MAX_REMEMBERED {
                if let Some(next) = entries
                    .iter()
                    .min_by_key(|(_, (_, expires))| *expires)
                    .map(|(key, _)| key.clone())
                {
                    entries.remove(&next);
                }
            }
        }
        entries.insert(key, (value, now + ttl));
    }

    fn get(&self, key: &str) -> Option<T> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .filter(|(_, expires)| *expires > Instant::now())
            .map(|(value, _)| *value)
    }
}

/// How long a host stays on the Chrome WAF engine after its last challenge.
const WAF_HOST_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a host skips a lightweight primary after a render gap. Shorter than
/// [`WAF_HOST_TTL`]: one slow answer must not cost the host a day of Chrome.
const GAP_HOST_TTL: Duration = Duration::from_secs(60 * 60);
/// How long a thin page is not asked of the secondary again after it read no
/// better there.
const NO_BETTER_URL_TTL: Duration = Duration::from_secs(15 * 60);
/// Bound on each memory; the entry closest to expiry is forgotten first.
const MAX_REMEMBERED: usize = 4096;

impl BrowserLadder {
    /// Wrap a primary and a fallback backend under the labels used in the note.
    pub fn with_fallback(
        primary: Arc<dyn BrowserBackend>,
        primary_name: &str,
        secondary: Arc<dyn BrowserBackend>,
        secondary_name: &str,
    ) -> Arc<Self> {
        Arc::new(Self::new(primary, primary_name, secondary, secondary_name))
    }

    /// [`Self::with_fallback`] for a lightweight primary that does not render
    /// every page (Lightpanda). The secondary is also asked when the primary's
    /// page is thin, refused, failed or late, and the primary gets at most half
    /// of the budget so the secondary still has time to answer.
    pub fn with_light_primary(
        primary: Arc<dyn BrowserBackend>,
        primary_name: &str,
        secondary: Arc<dyn BrowserBackend>,
        secondary_name: &str,
    ) -> Arc<Self> {
        Arc::new(Self {
            light_primary: true,
            ..Self::new(primary, primary_name, secondary, secondary_name)
        })
    }

    fn new(
        primary: Arc<dyn BrowserBackend>,
        primary_name: &str,
        secondary: Arc<dyn BrowserBackend>,
        secondary_name: &str,
    ) -> Self {
        Self {
            primary,
            secondary,
            primary_name: primary_name.to_owned(),
            secondary_name: secondary_name.to_owned(),
            light_primary: false,
            secondary_hosts: Remembered::new(),
            no_better_urls: Remembered::new(),
        }
    }

    fn remember(&self, url: &str, reason: FallbackReason, waf: Option<WafVendor>) {
        let Ok(host) = domain(url) else {
            return;
        };
        let ttl = if waf.is_some() {
            WAF_HOST_TTL
        } else {
            GAP_HOST_TTL
        };
        self.secondary_hosts
            .insert(host, SecondaryHost { reason, waf }, ttl);
    }

    fn known_host(&self, url: &str) -> Option<SecondaryHost> {
        self.secondary_hosts.get(&domain(url).ok()?)
    }

    /// Ask the secondary, with the vendor's strategy when there is one.
    async fn ask_secondary(
        &self,
        url: &str,
        headed: bool,
        waf: Option<WafVendor>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<FetchResponse, FetchError> {
        let remaining = deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
        match (remaining, waf) {
            (Some(timeout), Some(vendor)) => {
                self.secondary
                    .fetch_waf_with_timeout(url, headed, vendor, timeout)
                    .await
            }
            (Some(timeout), None) => {
                self.secondary
                    .fetch_with_timeout(url, headed, timeout)
                    .await
            }
            (None, Some(vendor)) => self.secondary.fetch_waf(url, headed, vendor).await,
            (None, None) => self.secondary.fetch(url, headed).await,
        }
    }

    /// Fetch on the secondary engine. If it cannot start, the primary still
    /// answers, so a deployment without Chrome keeps working as before.
    async fn fetch_on_secondary(
        &self,
        url: &str,
        headed: bool,
        reason: FallbackReason,
        waf: Option<WafVendor>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<FetchResponse, FetchError> {
        match self.ask_secondary(url, headed, waf, deadline).await {
            Err(mut secondary_err) if secondary_err.kind == FetchErrorKind::BrowserUnavailable => {
                let primary_res = match deadline {
                    Some(d) => {
                        let rem = d.saturating_duration_since(tokio::time::Instant::now());
                        self.primary.fetch_with_timeout(url, headed, rem).await
                    }
                    None => self.primary.fetch(url, headed).await,
                };
                match primary_res {
                    Ok(page) => Ok(page),
                    Err(primary_err) if headed => {
                        // Preserve the secondary (Chrome) startup failure when
                        // a headed fallback fails on a headless-only primary
                        // such as Obscura ("Obscura has no headed mode", #261).
                        secondary_err.message = format!(
                            "{} [{}: {}]",
                            secondary_err.message, self.primary_name, primary_err.message
                        );
                        Err(secondary_err)
                    }
                    Err(primary_err) => Err(primary_err),
                }
            }
            Ok(mut page) => {
                // The configured default browser did not produce this page.
                let note = self.switch_note(reason, None);
                page.protocol = Some(note.render(page.protocol.as_deref()));
                Ok(page)
            }
            Err(error) => Err(error),
        }
    }

    async fn fetch_ladder(
        &self,
        url: &str,
        headed: bool,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<FetchResponse, FetchError> {
        if let Some(host) = self.known_host(url) {
            return self
                .fetch_on_secondary(url, headed, host.reason, host.waf, deadline)
                .await;
        }
        let primary = match deadline {
            Some(d) => {
                let rem = d.saturating_duration_since(tokio::time::Instant::now());
                let budget = if self.light_primary { rem / 2 } else { rem };
                self.primary.fetch_with_timeout(url, headed, budget).await
            }
            None => self.primary.fetch(url, headed).await,
        };
        let (reason, detected_waf) = match &primary {
            Ok(response) => {
                let gap = || self.light_primary.then(|| render_gap(response)).flatten();
                match ladder_defect(response).or_else(|| gap().map(|reason| (reason, None))) {
                    Some(defect) => defect,
                    None => return primary,
                }
            }
            Err(error) => {
                let gap = || {
                    self.light_primary
                        .then(|| render_gap_error(error))
                        .flatten()
                };
                match ladder_error_reason(error).or_else(gap) {
                    Some(reason) => (reason, error.waf_vendor),
                    None => return primary,
                }
            }
        };
        if let Some(vendor) = detected_waf {
            if reason == FallbackReason::Blocked {
                self.remember(url, reason, Some(vendor));
            }
        }
        // The same thin answer as when the secondary read no better: asking it
        // again would only cost its time.
        let thin_page = match &primary {
            Ok(page)
                if self.light_primary
                    && reason == FallbackReason::ThinContent
                    && detected_waf.is_none() =>
            {
                page_key(url).map(|key| (key, defect_kind(page)))
            }
            _ => None,
        };
        if let Some((key, defect)) = &thin_page {
            if self.no_better_urls.get(key).as_ref() == Some(defect) {
                return primary;
            }
        }
        let primary_status = match &primary {
            Ok(response) => response.status.into(),
            Err(error) => error.status,
        };
        let secondary = self
            .ask_secondary(url, headed, detected_waf, deadline)
            .await;
        let improved = match (&primary, &secondary) {
            (Ok(primary), Ok(page)) => {
                ladder_page_improves((page.status, &page.body), (primary.status, &primary.body))
            }
            (_, secondary) => secondary.is_ok(),
        };
        // Only a page the secondary did render proves that the primary is the
        // one missing something; a page that is short everywhere proves nothing.
        if self.light_primary
            && improved
            && detected_waf.is_none()
            && reason != FallbackReason::Unavailable
            && matches!(&secondary, Ok(page) if render_gap(page).is_none()
                && (200..300).contains(&page.status))
        {
            self.remember(url, reason, None);
        }
        // Remember the page only when the primary alone gives the caller what
        // this fetch gives: its page is the one kept, or both pages fail the
        // content check the same way.
        if let (Some((key, defect)), Ok(page)) = (thin_page, &secondary) {
            if (200..300).contains(&page.status)
                && classify_waf(page.status, &page.headers, &page.body).is_none()
                && (!improved || (defect.is_some() && defect == defect_kind(page)))
            {
                self.no_better_urls.insert(key, defect, NO_BETTER_URL_TTL);
            }
        }
        let note = self.switch_note(reason, primary_status);
        match (primary, secondary) {
            // Both answered: keep the fallback when it is usable or simply
            // carries more of the document than the challenged page did.
            (Ok(primary), Ok(mut page)) => {
                if !improved {
                    return Ok(primary);
                }
                page.protocol = Some(note.render(page.protocol.as_deref()));
                Ok(page)
            }
            // The fallback failed: the primary's answer is still better
            // than an error, and it keeps its challenge status for callers.
            (Ok(primary), Err(_)) => Ok(primary),
            // Only the fallback answered: return its page, marked.
            (Err(_), Ok(mut page)) => {
                page.protocol = Some(note.render(page.protocol.as_deref()));
                Ok(page)
            }
            // Neither engine produced a page: report the fallback's typed
            // error, naming the primary failure so the log is not silent.
            (Err(primary_error), Err(mut error)) => {
                let described = self.describe_primary(reason);
                error.message = format!(
                    "{} [{}; primary: {}]",
                    error.message, described, primary_error.message
                );
                if error.status.is_none() {
                    error.status = primary_error.status;
                }
                if error.waf_vendor.is_none() {
                    error.waf_vendor = primary_error.waf_vendor;
                }
                Err(error)
            }
        }
    }

    fn switch_note(&self, reason: FallbackReason, status: Option<u16>) -> FallbackNote {
        FallbackNote {
            browser: self.secondary_name.clone(),
            reason,
            primary_status: status,
        }
    }

    fn describe_primary(&self, reason: FallbackReason) -> String {
        format!(
            "{} after {} {}",
            self.secondary_name,
            self.primary_name,
            reason.label()
        )
    }
}

impl BrowserBackend for BrowserLadder {
    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        self.fetch_waf(url, headed, WafVendor::Cloudflare)
    }

    fn fetch_cloudflare_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        timeout: Duration,
    ) -> BrowserFuture<'a> {
        self.fetch_waf_with_timeout(url, headed, WafVendor::Cloudflare, timeout)
    }

    fn fetch_waf<'a>(&'a self, url: &'a str, headed: bool, vendor: WafVendor) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.remember(url, FallbackReason::Blocked, Some(vendor));
            self.fetch_on_secondary(url, headed, FallbackReason::Blocked, Some(vendor), None)
                .await
        })
    }

    fn fetch_waf_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        vendor: WafVendor,
        timeout: Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.remember(url, FallbackReason::Blocked, Some(vendor));
            let deadline = tokio::time::Instant::now() + timeout;
            self.fetch_on_secondary(
                url,
                headed,
                FallbackReason::Blocked,
                Some(vendor),
                Some(deadline),
            )
            .await
        })
    }

    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move { self.fetch_ladder(url, headed, None).await })
    }

    fn fetch_with_timeout<'a>(
        &'a self,
        url: &'a str,
        headed: bool,
        timeout: Duration,
    ) -> BrowserFuture<'a> {
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + timeout;
            self.fetch_ladder(url, headed, Some(deadline)).await
        })
    }
}

/// Whether a 2xx browser page failed post-render validation (`Empty` or
/// `RenderFailed`, Issue #145).
fn post_render_failed(status: u16, body: &[u8]) -> bool {
    (200..300).contains(&status)
        && matches!(
            content_defect(status, &[], body, FetchTier::Browser, "").map(|e| e.kind),
            Some(FetchErrorKind::Empty | FetchErrorKind::RenderFailed)
        )
}

/// The defect that makes a primary browser result worth a second engine: any
/// recognized WAF vendor challenge/block eligible for Chrome escalation (D-041,
/// D-061), or a post-render validation failure (`Empty` / `RenderFailed`,
/// Issue #145).
fn ladder_defect(response: &FetchResponse) -> Option<(FallbackReason, Option<WafVendor>)> {
    if let Some(vendor) = classify_waf(response.status, &response.headers, &response.body)
        .filter(|vendor| vendor.browser_bypassable())
    {
        return Some((FallbackReason::Blocked, Some(vendor)));
    }
    if (200..300).contains(&response.status) {
        if let Some(defect) = content_defect(
            response.status,
            &response.headers,
            &response.body,
            response.tier,
            &response.final_url,
        ) {
            match defect.kind {
                FetchErrorKind::Empty => return Some((FallbackReason::ThinContent, None)),
                FetchErrorKind::RenderFailed => return Some((FallbackReason::Error, None)),
                _ => {}
            }
        }
    }
    None
}

/// A refusal: a 403/429 status, a challenge document, or a recognized WAF block.
pub(crate) fn blocked_page(status: u16, body: &[u8]) -> bool {
    status == 403 || status == 429 || classify_waf(status, &[], body).is_some()
}

/// A primary failure worth the second engine: an engine that cannot start, a
/// browser-bypassable WAF block (#149), or a post-render validation failure
/// (`Empty` / `RenderFailed`, Issue #145). A timeout, non-bypassable WAF block,
/// or generic navigation error stays the primary's answer (D-041, D-044).
fn ladder_error_reason(error: &FetchError) -> Option<FallbackReason> {
    match error.kind {
        FetchErrorKind::BrowserUnavailable => Some(FallbackReason::Unavailable),
        FetchErrorKind::Blocked if error.waf_vendor.is_some_and(WafVendor::browser_bypassable) => {
            Some(FallbackReason::Blocked)
        }
        FetchErrorKind::Empty => Some(FallbackReason::ThinContent),
        FetchErrorKind::RenderFailed => Some(FallbackReason::Error),
        _ => None,
    }
}

/// The page an address names: the URL without its fragment.
fn page_key(url: &str) -> Option<String> {
    let mut url = Url::parse(url).ok()?;
    url.set_fragment(None);
    Some(url.into())
}

/// The kind of failure the content check gives this page.
fn defect_kind(page: &FetchResponse) -> Option<FetchErrorKind> {
    content_defect(
        page.status,
        &page.headers,
        &page.body,
        page.tier,
        &page.final_url,
    )
    .map(|error| error.kind)
}

/// What a lightweight primary left out of a page that [`ladder_defect`] accepts:
/// a plain refusal (its agent or TLS was turned away) or a scripted page that
/// reads less than a usable article.
fn render_gap(response: &FetchResponse) -> Option<FallbackReason> {
    if blocked_page(response.status, &response.body) {
        return Some(FallbackReason::Blocked);
    }
    let thin = (200..300).contains(&response.status)
        && crate::escalate::thinner_than_rendered(&response.body, None);
    thin.then_some(FallbackReason::ThinContent)
}

/// A lightweight primary's failure that another engine may not share. A policy
/// refusal (`InvalidRequest`) and a WAF no browser passes stay final.
fn render_gap_error(error: &FetchError) -> Option<FallbackReason> {
    match error.kind {
        FetchErrorKind::InvalidRequest => None,
        FetchErrorKind::Blocked if error.waf_vendor.is_some() => None,
        FetchErrorKind::Blocked => Some(FallbackReason::Blocked),
        FetchErrorKind::Timeout => Some(FallbackReason::Timeout),
        _ => Some(FallbackReason::Error),
    }
}
