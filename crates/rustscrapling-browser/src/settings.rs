//! Per-page browser settings matching upstream `StealthySession` options:
//! locale, timezone, user agent, cookies, extra headers, blocked domains and
//! disabled resource types. Everything goes through CDP domain commands; no
//! script is injected into the page's main world.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use serde_json::{json, Value};

use crate::{BrowserError, BrowserPage};

/// Upstream `StealthySessionMixin.__validate__` builds every stealth context
/// with `screen` and `viewport` fixed at 1920x1080. The launch window asks for
/// the same size, so `window.outerWidth`/`outerHeight` start out agreeing with
/// `screen` instead of contradicting it.
pub const UPSTREAM_VIEWPORT: (u32, u32) = (1920, 1080);

/// Upstream `DEFAULT_ARGS` + `STEALTH_ARGS` (scrapling/engines/constants.py at the
/// pinned commit), used for every browser RustScrapling launches itself. All
/// launches use a fresh throwaway profile, so `--password-store=basic` never
/// weakens a persistent user profile. The one deliberate omission is
/// `--run-all-compositor-stages-before-draw`; D-020 records why it wedges
/// `Page.captureScreenshot` on Chrome 155/156.
pub const UPSTREAM_LAUNCH_ARGS: &[&str] = &[
    "--no-pings",
    "--no-first-run",
    "--disable-infobars",
    "--disable-breakpad",
    "--no-service-autorun",
    "--homepage=about:blank",
    "--password-store=basic",
    "--disable-hang-monitor",
    "--no-default-browser-check",
    "--disable-session-crashed-bubble",
    "--disable-search-engine-choice-screen",
    "--test-type",
    "--mute-audio",
    "--disable-sync",
    "--hide-scrollbars",
    "--disable-logging",
    "--start-maximized",
    "--enable-async-dns",
    "--use-mock-keychain",
    "--do-not-de-elevate",
    "--disable-translate",
    "--disable-voice-input",
    "--window-position=0,0",
    "--disable-wake-on-wifi",
    "--ignore-gpu-blocklist",
    "--enable-tcp-fast-open",
    "--enable-web-bluetooth",
    "--disable-cloud-import",
    "--disable-print-preview",
    "--disable-dev-shm-usage",
    "--metrics-recording-only",
    "--disable-crash-reporter",
    "--disable-partial-raster",
    "--disable-gesture-typing",
    "--disable-checker-imaging",
    "--disable-prompt-on-repost",
    "--force-color-profile=srgb",
    "--font-render-hinting=none",
    "--aggressive-cache-discard",
    "--disable-cookie-encryption",
    "--disable-domain-reliability",
    "--disable-threaded-animation",
    "--disable-threaded-scrolling",
    "--enable-simple-cache-backend",
    "--disable-background-networking",
    "--enable-surface-synchronization",
    "--disable-image-animation-resync",
    "--disable-renderer-backgrounding",
    "--disable-ipc-flooding-protection",
    "--prerender-from-omnibox=disabled",
    "--safebrowsing-disable-auto-update",
    "--disable-offer-upload-credit-cards",
    "--disable-background-timer-throttling",
    "--disable-new-content-rendering-timeout",
    // `--run-all-compositor-stages-before-draw` is deliberately not passed:
    // it makes the compositor defer drawing until every pipeline stage is
    // ready, and on a loaded CI host a stage can stay incomplete forever, so
    // no frame is ever presented. `Page.captureScreenshot` then waits for a
    // presented surface and never returns (D-020).
    "--disable-client-side-phishing-detection",
    "--disable-backgrounding-occluded-windows",
    "--disable-layer-tree-host-memory-pressure",
    "--autoplay-policy=user-gesture-required",
    "--disable-offer-store-unmasked-wallet-cards",
    "--disable-blink-features=AutomationControlled",
    "--disable-component-extensions-with-background-pages",
    "--enable-features=NetworkService,NetworkServiceInProcess,TrustTokens,TrustTokensAlwaysAllowIssuance",
    "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
    "--disable-features=AudioServiceOutOfProcess,TranslateUI,BlinkGenPropertyTrees",
];

/// Playwright `chromiumSwitches()` (patchright-core 1.64, the driver used by
/// the pinned upstream): upstream's browser process gets these *before*
/// Scrapling's own arguments. `--no-sandbox` (Playwright's default unless
/// `chromiumSandbox`) is deliberately not copied; see DECISIONS D-011.
pub const PLAYWRIGHT_SWITCHES: &[&str] = &[
    "--disable-field-trial-config",
    "--disable-background-networking",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-breakpad",
    "--no-default-browser-check",
    "--disable-dev-shm-usage",
    "--disable-edgeupdater",
    "--disable-features=AvoidUnnecessaryBeforeUnloadCheckSync,DestroyProfileOnBrowserClose,DialMediaRouteProvider,GlobalMediaControls,HttpsUpgrades,LensOverlay,PaintHolding,ThirdPartyStoragePartitioning,BlockOriginHeaderModificationOnRedirect,AvoidCorsURLLoaderRestartOnRedirect,Translate,AutoDeElevate,OptimizationHints,NetworkTimeServiceQuerying,AimEnabled,msForceBrowserSignIn,msEdgeUpdateLaunchServicesPreferredVersion",
    "--enable-features=CDPScreenshotNewSurface",
    "--disable-hang-monitor",
    "--disable-prompt-on-repost",
    "--disable-renderer-backgrounding",
    "--disable-updater-scheduler",
    "--force-color-profile=srgb",
    "--no-first-run",
    "--password-store=basic",
    "--use-mock-keychain",
    "--no-service-autorun",
    "--export-tagged-pdf",
    "--disable-search-engine-choice-screen",
    "--edge-skip-compat-layer-relaunch",
    "--disable-infobars",
    "--disable-sync",
    "--disable-blink-features=AutomationControlled",
];

/// Extra switches Playwright adds for headless launches.
pub const PLAYWRIGHT_HEADLESS_SWITCHES: &[&str] = &[
    "--hide-scrollbars",
    "--mute-audio",
    "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
];

/// Upstream `dns_over_https`: the Chromium launch flag that sends every DNS
/// query through Cloudflare's DoH endpoint instead of the local resolver, so a
/// proxied session does not leak lookups (`_base.py`: `--dns-over-https-templates=`).
pub const DNS_OVER_HTTPS_FLAG: &str =
    "--dns-over-https-templates=https://cloudflare-dns.com/dns-query";

/// The argument list upstream's browser process receives: Playwright
/// switches, headless extras, then Scrapling's `DEFAULT_ARGS` +
/// `STEALTH_ARGS`. Feature lists are merged by [`merge_feature_switches`]
/// when the browser is launched.
pub fn upstream_launch_args(headless: bool) -> Vec<String> {
    let mut args: Vec<String> = PLAYWRIGHT_SWITCHES
        .iter()
        .map(|a| (*a).to_owned())
        .collect();
    if headless {
        args.extend(PLAYWRIGHT_HEADLESS_SWITCHES.iter().map(|a| (*a).to_owned()));
    }
    args.extend(UPSTREAM_LAUNCH_ARGS.iter().map(|a| (*a).to_owned()));
    args
}

pub(crate) fn is_plain_password_store_flag(arg: &str) -> bool {
    arg.strip_prefix("--password-store=")
        .is_some_and(|val| val.trim().eq_ignore_ascii_case("basic"))
}

pub(crate) fn is_throwaway_keychain_flag(arg: &str) -> bool {
    matches!(arg, "--use-mock-keychain" | "--disable-cookie-encryption")
}

/// Chromium launch switches for a persistent authenticated profile
/// (Issue #122 §3.1, D-063).
///
/// Strips `--password-store=*`, `--use-mock-keychain`, and
/// `--disable-cookie-encryption` from [`upstream_launch_args`] so persistent
/// auth cookies stay encrypted with the OS keyring (matching non-CDP
/// `auth login`). `--password-store=basic` is **only** emitted when
/// `allow_plain_store` is explicitly `true`.
pub fn auth_chrome_launch_args(
    password_store: Option<&str>,
    allow_plain_store: bool,
) -> Vec<String> {
    let mut args: Vec<String> = upstream_launch_args(true)
        .into_iter()
        .filter(|arg| !arg.starts_with("--password-store=") && !is_throwaway_keychain_flag(arg))
        .collect();

    let requested = password_store
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    match requested.as_deref() {
        Some("basic") => {
            if allow_plain_store {
                args.push("--password-store=basic".to_owned());
            }
        }
        Some(store) => {
            args.push(format!("--password-store={store}"));
        }
        None if allow_plain_store => {
            args.push("--password-store=basic".to_owned());
        }
        None => {}
    }

    args
}

/// Chrome keeps only the last `--enable-features`/`--disable-features`
/// switch, so repeated lists (Playwright's and Scrapling's) are merged into
/// one switch each, preserving first-seen order and dropping duplicates.
/// Exact duplicate plain switches are dropped as well.
pub fn merge_feature_switches(args: &[String]) -> Vec<String> {
    const MERGED: [&str; 3] = [
        "--enable-features=",
        "--disable-features=",
        "--disable-blink-features=",
    ];
    let mut lists: [Vec<&str>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut slots: [Option<usize>; 3] = [None; 3];
    let mut seen_plain: Vec<&str> = Vec::with_capacity(args.len());
    enum Entry<'a> {
        Plain(&'a str),
        Merged(usize),
    }
    let mut entries: Vec<Entry<'_>> = Vec::with_capacity(args.len());

    for arg in args {
        let s = arg.as_str();
        let merged_idx = if s.starts_with(MERGED[0]) {
            Some(0)
        } else if s.starts_with(MERGED[1]) {
            Some(1)
        } else if s.starts_with(MERGED[2]) {
            Some(2)
        } else {
            None
        };
        if let Some(index) = merged_idx {
            let list = &mut lists[index];
            for feature in s[MERGED[index].len()..].split(',') {
                let feature = feature.trim();
                if !feature.is_empty() && !list.contains(&feature) {
                    list.push(feature);
                }
            }
            if slots[index].is_none() {
                slots[index] = Some(entries.len());
                entries.push(Entry::Merged(index));
            }
        } else if !seen_plain.contains(&s) {
            seen_plain.push(s);
            entries.push(Entry::Plain(s));
        }
    }

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            Entry::Plain(s) => out.push(s.to_owned()),
            Entry::Merged(index) => {
                let list = &lists[index];
                if list.is_empty() {
                    continue;
                }
                let prefix = MERGED[index];
                let total_len = prefix.len()
                    + list.iter().map(|f| f.len()).sum::<usize>()
                    + list.len().saturating_sub(1);
                let mut combined = String::with_capacity(total_len);
                combined.push_str(prefix);
                for (i, feature) in list.iter().enumerate() {
                    if i > 0 {
                        combined.push(',');
                    }
                    combined.push_str(feature);
                }
                out.push(combined);
            }
        }
    }
    out
}

/// Upstream `disable_resources` types (font, image, media, beacon, object,
/// imageset, texttrack, websocket, csp_report, stylesheet) as CDP
/// `Network.ResourceType` names.
pub const DISABLED_RESOURCE_TYPES: [&str; 8] = [
    "Font",
    "Image",
    "Media",
    "Ping",
    "TextTrack",
    "WebSocket",
    "CSPViolationReport",
    "Stylesheet",
];

/// WAF challenge and bot-defense hostnames that MUST NEVER be blocked by
/// [`SmartResourceFilter`], even when aggressive resource or tracker blocking
/// is enabled.
pub const WAF_ALLOWLIST_HOSTS: &[&str] = &[
    "challenges.cloudflare.com",
    "geo.captcha-delivery.com",
    "datadome.co",
    "arkoselabs.com",
    "px-cdn.net",
    "perimeterx.net",
    "hcaptcha.com",
    "recaptcha.net",
    "awswaf.com",
    "token.awswaf.com",
    "imperva.com",
    "incapsula.com",
];

/// Host + path-prefix WAF challenge rules (`(host, path_prefix)`).
pub const WAF_ALLOWLIST_HOST_PATHS: &[(&str, &str)] = &[
    ("cloudflare.com", "/cdn-cgi/"),
    ("gstatic.com", "/recaptcha"),
];

/// First-party path prefixes served directly by WAF reverse proxies on any
/// protected origin (for example, Cloudflare's `/cdn-cgi/challenge-platform/`).
pub const WAF_ALLOWLIST_PATH_PREFIXES: &[&str] = &["/cdn-cgi/challenge-platform", "/cdn-cgi/bm/"];

/// Heavy third-party analytics, ad, and telemetry hosts blocked when
/// [`SmartResourceFilter::block_trackers`] is enabled so pages reach
/// `networkAlmostIdle` / `networkIdle` faster and use less bandwidth and RAM.
pub const TRACKER_BLOCKLIST_HOSTS: &[&str] = &[
    "doubleclick.net",
    "googlesyndication.com",
    "google-analytics.com",
    "googletagmanager.com",
    "hotjar.com",
    "clarity.ms",
    "ads-twitter.com",
    "googleadservices.com",
    "adservice.google.com",
    "scorecardresearch.com",
    "quantserve.com",
    "segment.io",
    "mixpanel.com",
    "fullstory.com",
    "nr-data.net",
    "amplitude.com",
];

/// Host + path-prefix tracker rules (`(host, path_prefix)`).
pub const TRACKER_BLOCKLIST_HOST_PATHS: &[(&str, &str)] = &[("facebook.net", "/tr")];

/// WAF-safe resource and tracker filter evaluated on paused CDP requests.
///
/// Requests to known WAF challenge and bot-defense endpoints
/// ([`WAF_ALLOWLIST_HOSTS`], [`WAF_ALLOWLIST_HOST_PATHS`],
/// [`WAF_ALLOWLIST_PATH_PREFIXES`]) are always allowed even when resource or
/// tracker blocking is active, so blocking images/fonts/media/trackers never
/// breaks WAF solving.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SmartResourceFilter {
    /// Block non-essential resource types ([`DISABLED_RESOURCE_TYPES`]) except
    /// on WAF challenge endpoints.
    pub disable_resources: bool,
    /// Block known heavy third-party analytics/ad/tracker endpoints
    /// ([`TRACKER_BLOCKLIST_HOSTS`] / [`TRACKER_BLOCKLIST_HOST_PATHS`]) except
    /// on WAF challenge endpoints.
    pub block_trackers: bool,
}

impl SmartResourceFilter {
    /// Everything allowed (default; preserves upstream parity).
    pub const fn disabled() -> Self {
        Self {
            disable_resources: false,
            block_trackers: false,
        }
    }

    /// Fast-fetch preset: blocks both heavy static resource types and known
    /// analytics/ad/tracker hosts while keeping all WAF challenge endpoints
    /// allowed.
    pub const fn fast_fetch() -> Self {
        Self {
            disable_resources: true,
            block_trackers: true,
        }
    }

    /// Blocks only known third-party analytics/ad/tracker hosts while keeping
    /// page styling, images, and WAF challenge endpoints intact.
    pub const fn trackers_only() -> Self {
        Self {
            disable_resources: false,
            block_trackers: true,
        }
    }

    /// Returns `true` if any blocking rule is enabled.
    pub const fn is_active(&self) -> bool {
        self.disable_resources || self.block_trackers
    }

    /// Zero-allocation decision for a paused CDP request.
    pub fn should_block(&self, url: &str, resource_type: Option<&str>) -> bool {
        if !self.is_active() {
            return false;
        }
        let type_blocked = self.disable_resources
            && resource_type.is_some_and(|kind| DISABLED_RESOURCE_TYPES.contains(&kind));
        let Some((host, path)) = split_url_host_path(url) else {
            return type_blocked;
        };
        if !type_blocked && !(self.block_trackers && is_tracker_host_path(host, path)) {
            return false;
        }
        !is_waf_challenge_host_path(host, path)
    }
}

/// Extract `(host, path)` from an absolute URL (`scheme://[user@]host[:port]/path?...`)
/// without allocating. Returns `None` for non-hierarchical URLs (`data:`, `about:`).
fn split_url_host_path(url: &str) -> Option<(&str, &str)> {
    let scheme_end = url.find("://")?;
    let rest = &url[scheme_end + 3..];
    let auth_end = rest
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let after_auth = &rest[auth_end..];
    let path_end = after_auth
        .as_bytes()
        .iter()
        .position(|&b| matches!(b, b'?' | b'#'))
        .unwrap_or(after_auth.len());
    let path = &after_auth[..path_end];

    let host_port = match authority.rfind('@') {
        Some(at) => &authority[at + 1..],
        None => authority,
    };
    let host = if host_port.starts_with('[') {
        match host_port.find(']') {
            Some(end) => &host_port[..=end],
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
        return None;
    }
    Some((host, path))
}

/// Zero-allocation case-insensitive ASCII host suffix match (`host == domain`
/// or `host` is a subdomain `*.{domain}`).
pub fn host_matches_domain(host: &str, domain: &str) -> bool {
    if host.len() < domain.len() {
        return false;
    }
    let offset = host.len() - domain.len();
    if !host.is_char_boundary(offset) {
        return false;
    }
    if !host[offset..].eq_ignore_ascii_case(domain) {
        return false;
    }
    offset == 0 || host.as_bytes()[offset - 1] == b'.'
}

fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    if !crate::network::starts_with_ascii_ignore_case(path, prefix) {
        return false;
    }
    if prefix.ends_with('/') || path.len() == prefix.len() {
        return true;
    }
    path.as_bytes()[prefix.len()] == b'/'
}

static WAF_ALLOWLIST_HOST_SET: OnceLock<HashSet<&'static str>> = OnceLock::new();
static TRACKER_BLOCKLIST_HOST_SET: OnceLock<HashSet<&'static str>> = OnceLock::new();

#[inline]
fn is_waf_challenge_host_path(host: &str, path: &str) -> bool {
    let set = WAF_ALLOWLIST_HOST_SET.get_or_init(|| WAF_ALLOWLIST_HOSTS.iter().copied().collect());
    if crate::net_guard::host_matches_normalized_suffixes(host, false, |suffix| {
        set.contains(suffix)
    }) {
        return true;
    }
    if WAF_ALLOWLIST_HOST_PATHS.iter().any(|(domain, prefix)| {
        host_matches_domain(host, domain) && path_matches_prefix(path, prefix)
    }) {
        return true;
    }
    WAF_ALLOWLIST_PATH_PREFIXES
        .iter()
        .any(|prefix| path_matches_prefix(path, prefix))
}

#[inline]
fn is_tracker_host_path(host: &str, path: &str) -> bool {
    let set = TRACKER_BLOCKLIST_HOST_SET
        .get_or_init(|| TRACKER_BLOCKLIST_HOSTS.iter().copied().collect());
    if crate::net_guard::host_matches_normalized_suffixes(host, false, |suffix| {
        set.contains(suffix)
    }) {
        return true;
    }
    TRACKER_BLOCKLIST_HOST_PATHS.iter().any(|(domain, prefix)| {
        host_matches_domain(host, domain) && path_matches_prefix(path, prefix)
    })
}

/// Returns `true` when `url` belongs to a known WAF challenge or bot-defense
/// endpoint that must stay allowed during resource/tracker filtering.
pub fn is_waf_challenge_url(url: &str) -> bool {
    let Some((host, path)) = split_url_host_path(url) else {
        return false;
    };
    is_waf_challenge_host_path(host, path)
}

/// Returns `true` when `url` targets a known heavy third-party analytics, ad,
/// or tracker endpoint.
pub fn is_tracker_url(url: &str) -> bool {
    let Some((host, path)) = split_url_host_path(url) else {
        return false;
    };
    is_tracker_host_path(host, path)
}

/// A browser identity whose parts really co-occur in the wild. The table is
/// fixed rather than assembled from random pieces: a user agent that disagrees
/// with `Sec-CH-UA`, the accept language or the timezone is itself a signal.
///
/// `sec_chua` is empty for engines that do not send Client Hints (Firefox,
/// Safari); `impersonate` names the matching `rustscrapling-http` profile so
/// the HTTP and browser tiers present the same identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fingerprint {
    pub user_agent: &'static str,
    pub sec_chua: &'static str,
    pub sec_chua_mobile: &'static str,
    pub sec_chua_platform: &'static str,
    pub accept_language: &'static str,
    pub locale: &'static str,
    pub timezone_id: &'static str,
    pub impersonate: &'static str,
}

pub const FINGERPRINTS: &[Fingerprint] = &[
    Fingerprint {
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
        sec_chua: "\"Google Chrome\";v=\"149\", \"Chromium\";v=\"149\", \"Not_A Brand\";v=\"24\"",
        sec_chua_mobile: "?0",
        sec_chua_platform: "\"Windows\"",
        accept_language: "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7",
        locale: "ja-JP",
        timezone_id: "Asia/Tokyo",
        impersonate: "chrome149",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
        sec_chua: "\"Google Chrome\";v=\"149\", \"Chromium\";v=\"149\", \"Not_A Brand\";v=\"24\"",
        sec_chua_mobile: "?0",
        sec_chua_platform: "\"Windows\"",
        accept_language: "en-US,en;q=0.9",
        locale: "en-US",
        timezone_id: "America/New_York",
        impersonate: "chrome149",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
        sec_chua: "\"Google Chrome\";v=\"149\", \"Chromium\";v=\"149\", \"Not_A Brand\";v=\"24\"",
        sec_chua_mobile: "?0",
        sec_chua_platform: "\"macOS\"",
        accept_language: "en-GB,en;q=0.9",
        locale: "en-GB",
        timezone_id: "Europe/London",
        impersonate: "chrome149",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
        sec_chua: "\"Google Chrome\";v=\"149\", \"Chromium\";v=\"149\", \"Not_A Brand\";v=\"24\"",
        sec_chua_mobile: "?0",
        sec_chua_platform: "\"macOS\"",
        accept_language: "ja-JP,ja;q=0.9",
        locale: "ja-JP",
        timezone_id: "Asia/Tokyo",
        impersonate: "chrome149",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
        sec_chua: "\"Google Chrome\";v=\"149\", \"Chromium\";v=\"149\", \"Not_A Brand\";v=\"24\"",
        sec_chua_mobile: "?0",
        sec_chua_platform: "\"Linux\"",
        accept_language: "en-US,en;q=0.9",
        locale: "en-US",
        timezone_id: "Etc/UTC",
        impersonate: "chrome149",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:151.0) Gecko/20100101 Firefox/151.0",
        sec_chua: "",
        sec_chua_mobile: "",
        sec_chua_platform: "",
        accept_language: "ja-JP,ja;q=0.8,en-US;q=0.5,en;q=0.3",
        locale: "ja-JP",
        timezone_id: "Asia/Tokyo",
        impersonate: "firefox151",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:151.0) Gecko/20100101 Firefox/151.0",
        sec_chua: "",
        sec_chua_mobile: "",
        sec_chua_platform: "",
        accept_language: "en-US,en;q=0.5",
        locale: "en-US",
        timezone_id: "America/Chicago",
        impersonate: "firefox151",
    },
    Fingerprint {
        user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
        sec_chua: "",
        sec_chua_mobile: "",
        sec_chua_platform: "",
        accept_language: "en-US,en;q=0.9",
        locale: "en-US",
        timezone_id: "America/Los_Angeles",
        impersonate: "safari26",
    },
];

/// Deterministic selection: the same seed always yields the same identity, so a
/// retry presents the same browser instead of flipping fingerprints mid-session.
pub fn fingerprint_for(seed: u64) -> &'static Fingerprint {
    &FINGERPRINTS[(seed % FINGERPRINTS.len() as u64) as usize]
}

impl Fingerprint {
    /// The HTTP headers this identity must send, so the request tier and the
    /// browser tier never disagree. Empty Client Hints are omitted, matching
    /// engines that do not send them.
    pub fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("user-agent".to_owned(), self.user_agent.to_owned()),
            (
                "accept-language".to_owned(),
                self.accept_language.to_owned(),
            ),
        ];
        for (name, value) in [
            ("sec-ch-ua", self.sec_chua),
            ("sec-ch-ua-mobile", self.sec_chua_mobile),
            ("sec-ch-ua-platform", self.sec_chua_platform),
        ] {
            if !value.is_empty() {
                headers.push((name.to_owned(), value.to_owned()));
            }
        }
        headers
    }

    /// The page settings that make the browser agree with this identity.
    pub fn page_settings(&self) -> PageSettings {
        PageSettings {
            locale: Some(self.locale.to_owned()),
            timezone_id: Some(self.timezone_id.to_owned()),
            user_agent: Some(self.user_agent.to_owned()),
            ..PageSettings::default()
        }
    }

    /// The User-Agent Client Hints this identity advertises, or `None` for the
    /// engines that send none (Firefox, Safari).
    fn client_hints(&self) -> Option<ClientHints> {
        if self.sec_chua.is_empty() {
            return None;
        }
        Some(ClientHints {
            brands: parse_brands(self.sec_chua)?,
            // The header value is the identity's own spelling of the platform,
            // so the metadata repeats it verbatim; the version can only come
            // from the User-Agent's platform token.
            platform: self.sec_chua_platform.trim_matches('"'),
            platform_version: platform_hints(self.user_agent)?.1,
            architecture: architecture(self.user_agent),
            bitness: "64",
            mobile: self.sec_chua_mobile == "?1",
        })
    }
}

/// One `Emulation.UserAgentMetadata.brands` entry.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Brand {
    name: String,
    version: String,
}

/// The Client Hints one Chromium identity advertises. Derived from the fixed
/// table, so the `Sec-CH-UA*` headers, `navigator.userAgentData` and the
/// User-Agent are the same identity instead of three separate claims.
#[derive(Clone, Debug, Eq, PartialEq)]
struct ClientHints {
    /// `brands`, in the order `Sec-CH-UA` sends them.
    brands: Vec<Brand>,
    platform: &'static str,
    platform_version: String,
    architecture: &'static str,
    bitness: &'static str,
    mobile: bool,
}

/// Chrome rotates its GREASE brand name and version with the Chrome major, so a
/// User-Agent the table does not list (a caller's own `user_agent`, or the
/// `Browser.getVersion` string of a headless launch) has no authoritative
/// value. The table's own pair is reused, so one build never advertises two
/// different GREASE brands.
const GREASE_BRAND: (&str, &str) = ("Not_A Brand", "24");

/// Chrome reports the Linux kernel release as `platformVersion`, and a
/// User-Agent carries no kernel version; one mainstream release stands in for
/// it. Windows and macOS need no such value: their tokens are in the
/// User-Agent itself.
const LINUX_PLATFORM_VERSION: &str = "6.6.0";

impl ClientHints {
    /// `Emulation.setUserAgentOverride`'s `userAgentMetadata`. Exactly the
    /// fields the pinned Chrome protocol revision accepts: `fullVersionList`
    /// took the place of the removed `fullVersion`, and every Chromium in this
    /// table is a desktop build.
    fn metadata(&self) -> Value {
        let brand = |entry: &Brand| json!({ "brand": entry.name.as_str(), "version": entry.version.as_str() });
        let full_brand = |entry: &Brand| {
            json!({
                "brand": entry.name.as_str(),
                "version": format!("{}.0.0.0", entry.version),
            })
        };
        json!({
            "brands": self.brands.iter().map(brand).collect::<Vec<Value>>(),
            "fullVersionList": self.brands.iter().map(full_brand).collect::<Vec<Value>>(),
            "platform": self.platform,
            "platformVersion": self.platform_version.as_str(),
            "architecture": self.architecture,
            "bitness": self.bitness,
            "model": "",
            "mobile": self.mobile,
            "wow64": false,
            "formFactors": ["Desktop"],
        })
    }

    /// `metadata` minus `brands` and `fullVersionList`, which Chrome then
    /// fills from the launched build itself.
    fn metadata_without_brands(&self) -> Value {
        json!({
            "platform": self.platform,
            "platformVersion": self.platform_version.as_str(),
            "architecture": self.architecture,
            "bitness": self.bitness,
            "model": "",
            "mobile": self.mobile,
            "wow64": false,
            "formFactors": ["Desktop"],
        })
    }
}

/// Attach to every child target as it starts, paused until it is resumed, on
/// the same flat connection.
fn auto_attach() -> Value {
    json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true})
}

/// Read a `Sec-CH-UA` header value back into its brands, keeping the header's
/// own order (`"Google Chrome";v="149", "Chromium";v="149", "Not_A Brand";v="24"`).
/// The table's Client Hints are the authoritative spelling, so the metadata
/// repeats them instead of inventing brands from the User-Agent.
fn parse_brands(header: &str) -> Option<Vec<Brand>> {
    fn unquote(text: &str) -> Option<String> {
        text.trim()
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'))
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    }
    let mut brands = Vec::new();
    for brand in header.split(',') {
        let (name, version) = brand.trim().split_once(";v=")?;
        brands.push(Brand {
            name: unquote(name)?,
            version: unquote(version)?,
        });
    }
    (!brands.is_empty()).then_some(brands)
}

/// The `platform` a User-Agent names, with the `platformVersion` Chrome reports
/// for it. Every table row's `Sec-CH-UA-Platform` has to agree with this name;
/// the version comes from the User-Agent's own token where there is one.
fn platform_hints_cow(user_agent: &str) -> Option<(&'static str, std::borrow::Cow<'static, str>)> {
    use std::borrow::Cow;
    if let Some(rest) = user_agent.split("Windows NT ").nth(1) {
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'.')
            .count();
        let token = &rest[..len];
        let major = token.split('.').next().unwrap_or_default();
        if major.is_empty() {
            return None;
        }
        // `Windows NT 10.0` is Windows 10/11, which Chrome reports as `10.0.0`.
        let version = if major == "10" {
            Cow::Borrowed("10.0.0")
        } else {
            Cow::Owned(format!("{major}.0.0"))
        };
        return Some(("Windows", version));
    }
    if let Some(rest) = user_agent.split("Mac OS X ").nth(1) {
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'_')
            .count();
        let token = &rest[..len];
        if token.is_empty() {
            return None;
        }
        // The token is frozen at `10_15_7` for macOS 11 and later; Chrome
        // reports the dotted form, which is what the token can prove.
        let version = if token == "10_15_7" {
            Cow::Borrowed("10.15.7")
        } else {
            Cow::Owned(token.replace('_', "."))
        };
        return Some(("macOS", version));
    }
    user_agent
        .contains("Linux")
        .then_some(("Linux", Cow::Borrowed(LINUX_PLATFORM_VERSION)))
}

fn platform_hints(user_agent: &str) -> Option<(&'static str, String)> {
    platform_hints_cow(user_agent).map(|(plat, ver)| (plat, ver.into_owned()))
}

/// Chrome's `architecture`: every identity here is an x86-64 desktop, which the
/// User-Agent's own tokens confirm.
/// Derive `navigator.platform` from the User-Agent string so
/// `Emulation.setUserAgentOverride` aligns `navigator.platform` with both
/// `navigator.userAgent` and `navigator.userAgentData.platform` (preventing
/// Linux-host headless sessions spoofing Windows/macOS from leaking `Linux x86_64`).
fn navigator_platform(user_agent: &str) -> Option<&'static str> {
    if user_agent.contains("Windows") {
        Some("Win32")
    } else if user_agent.contains("Macintosh") || user_agent.contains("Mac OS X") {
        Some("MacIntel")
    } else if user_agent.contains("Linux") {
        if user_agent.contains("aarch64") || user_agent.contains("ARM") {
            Some("Linux aarch64")
        } else {
            Some("Linux x86_64")
        }
    } else {
        None
    }
}

fn architecture(user_agent: &str) -> &'static str {
    if user_agent.contains("aarch64") || user_agent.contains("ARM") {
        "arm"
    } else {
        "x86"
    }
}

/// Client Hints for a Chromium User-Agent the table does not list: a caller's
/// own `user_agent`, or the Chrome that was launched. Only the User-Agent is
/// evidence here, so the brands carry its `Chrome/{major}` token and the
/// table's GREASE brand; a non-Chromium User-Agent (the table's Firefox and
/// Safari rows included) has no Client Hints at all.
#[cfg(test)]
fn client_hints_for(user_agent: &str) -> Option<ClientHints> {
    if let Some(entry) = FINGERPRINTS
        .iter()
        .find(|entry| entry.user_agent == user_agent)
    {
        return entry.client_hints();
    }
    let major: String = user_agent
        .split("Chrome/")
        .nth(1)?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if major.is_empty() {
        return None;
    }
    let (platform, platform_version) = platform_hints(user_agent)?;
    Some(ClientHints {
        brands: vec![
            Brand {
                name: "Google Chrome".to_owned(),
                version: major.clone(),
            },
            Brand {
                name: "Chromium".to_owned(),
                version: major,
            },
            Brand {
                name: GREASE_BRAND.0.to_owned(),
                version: GREASE_BRAND.1.to_owned(),
            },
        ],
        platform,
        platform_version,
        architecture: architecture(user_agent),
        bitness: "64",
        mobile: false,
    })
}

/// Session-level settings applied once to a fresh page.
#[derive(Clone, Debug, Default)]
pub struct PageSettings {
    pub locale: Option<String>,
    pub timezone_id: Option<String>,
    /// Explicit HTTP `Accept-Language` value passed to
    /// `Emulation.setUserAgentOverride` (`acceptLanguage`), aligning the
    /// request header with `navigator.language` and `navigator.languages`.
    /// When `None`, falls back to `locale`.
    pub accept_language: Option<String>,
    /// Explicit User-Agent; otherwise headless Chrome's UA has its
    /// `HeadlessChrome` token replaced, as upstream never exposes it.
    pub user_agent: Option<String>,
    pub headless: bool,
    /// Playwright-style cookie objects (`name`, `value`, `url` or
    /// `domain`/`path`, `expires`, `httpOnly`, `secure`, `sameSite`).
    pub cookies: Vec<Value>,
    /// Viewport and screen size (upstream uses 1920x1080).
    pub viewport: Option<(u32, u32)>,
    /// Optional WAF-safe resource & tracker filter applied when the page is
    /// configured. Defaults to disabled to preserve existing behavior and
    /// upstream parity.
    pub resource_filter: SmartResourceFilter,
}

/// Zero-leak main-world stealth hardening script registered via
/// `Page.addScriptToEvaluateOnNewDocument` (zero `Runtime.enable`, zero
/// synthetic globals or symbols leaked onto `window` / `navigator` /
/// `Function.prototype`).
///
/// Hardens:
/// - `Function.prototype.toString` via a non-constructor `Proxy` + closure-private
///   `WeakMap` so patched native getters/methods report `[native code]`.
/// - Prototype-clean `navigator.webdriver` (never an own property on `navigator`).
/// - `Permissions.prototype.query` consistency for `notifications`.
/// - `window.chrome` (`app`, `runtime`, `csi`, `loadTimes`) shape.
/// - `WebGLRenderingContext` / `WebGL2RenderingContext` software-renderer
///   (`SwiftShader` / `llvmpipe`) masking aligned with `navigator.platform`.
pub(crate) const ZERO_LEAK_STEALTH_SCRIPT: &str = r#"(() => {
  'use strict';
  const g = globalThis;
  const FnProto = g.Function && g.Function.prototype;
  if (!FnProto || typeof FnProto.toString !== 'function') return;

  const nativeToString = FnProto.toString;
  const maskedFns = new WeakMap();
  const maskAsNative = (fn, name) => {
    if (typeof fn !== 'function') return fn;
    try {
      Object.defineProperty(fn, 'name', { value: name, configurable: true });
    } catch (_) {}
    maskedFns.set(fn, `function ${name}() { [native code] }`);
    return fn;
  };

  const toStringProxy = new Proxy(nativeToString, {
    apply(target, thisArg, argList) {
      if (maskedFns.has(thisArg)) return maskedFns.get(thisArg);
      return Reflect.apply(target, thisArg, argList);
    },
  });
  maskedFns.set(toStringProxy, 'function toString() { [native code] }');
  try {
    Object.defineProperty(FnProto, 'toString', {
      value: toStringProxy,
      writable: true,
      enumerable: false,
      configurable: true,
    });
  } catch (_) {}

  const nav = g.navigator;
  if (nav) {
    const navProto = Object.getPrototypeOf(nav);
    if (Object.prototype.hasOwnProperty.call(nav, 'webdriver')) {
      try { delete nav.webdriver; } catch (_) {}
    }
    if (nav.webdriver === true && navProto) {
      const webdriverGetter = maskAsNative(function webdriver() { return false; }, 'get webdriver');
      try {
        Object.defineProperty(navProto, 'webdriver', {
          get: webdriverGetter,
          set: undefined,
          enumerable: true,
          configurable: true,
        });
      } catch (_) {}
    }
  }

  const PermProto = g.Permissions && g.Permissions.prototype;
  if (PermProto && typeof PermProto.query === 'function') {
    const origQuery = PermProto.query;
    const queryProxy = new Proxy(origQuery, {
      apply(target, thisArg, argList) {
        const desc = argList && argList[0];
        const res = Reflect.apply(target, thisArg, argList);
        if (desc && desc.name === 'notifications' && res && typeof res.then === 'function') {
          return res.then((status) => {
            const notifPerm = g.Notification ? g.Notification.permission : 'default';
            if (status && status.state === 'denied' && notifPerm === 'default') {
              return Object.create(Object.getPrototypeOf(status) || Object.prototype, {
                state: { value: 'prompt', enumerable: true, configurable: true },
                name: { value: 'notifications', enumerable: true, configurable: true },
                onchange: { value: null, writable: true, enumerable: true, configurable: true },
              });
            }
            return status;
          });
        }
        return res;
      },
    });
    maskedFns.set(queryProxy, 'function query() { [native code] }');
    try {
      Object.defineProperty(PermProto, 'query', {
        value: queryProxy,
        writable: true,
        enumerable: true,
        configurable: true,
      });
    } catch (_) {}
  }

  if (!g.chrome || typeof g.chrome !== 'object') {
    try {
      Object.defineProperty(g, 'chrome', {
        value: {},
        writable: true,
        enumerable: true,
        configurable: true,
      });
    } catch (_) {}
  }
  const chromeObj = g.chrome;
  if (chromeObj && typeof chromeObj === 'object') {
    if (!chromeObj.app) {
      chromeObj.app = {
        isInstalled: false,
        InstallState: { DISABLED: 'disabled', INSTALLED: 'installed', NOT_INSTALLED: 'not_installed' },
        RunningState: { CANNOT_RUN: 'cannot_run', READY_TO_RUN: 'ready_to_run', RUNNING: 'running' },
        getDetails: maskAsNative(function getDetails() { return null; }, 'getDetails'),
        getIsInstalled: maskAsNative(function getIsInstalled() { return false; }, 'getIsInstalled'),
        runningState: maskAsNative(function runningState() { return 'cannot_run'; }, 'runningState'),
      };
    }
    if (!chromeObj.runtime) {
      chromeObj.runtime = {
        OnInstalledReason: {
          CHROME_UPDATE: 'chrome_update',
          INSTALL: 'install',
          SHARED_MODULE_UPDATE: 'shared_module_update',
          UPDATE: 'update',
        },
        OnRestartRequiredReason: {
          APP_UPDATE: 'app_update',
          OS_UPDATE: 'os_update',
          PERIODIC: 'periodic',
        },
        PlatformArch: {
          ARM: 'arm', ARM64: 'arm64', MIPS: 'mips', MIPS64: 'mips64', X86_32: 'x86-32', X86_64: 'x86-64',
        },
        PlatformNaclArch: {
          ARM: 'arm', MIPS: 'mips', MIPS64: 'mips64', X86_32: 'x86-32', X86_64: 'x86-64',
        },
        PlatformOs: {
          ANDROID: 'android', CROS: 'cros', FUCHSIA: 'fuchsia', LINUX: 'linux', MAC: 'mac', OPENBSD: 'openbsd', WIN: 'win',
        },
        RequestUpdateCheckStatus: {
          NO_UPDATE: 'no_update', THROTTLED: 'throttled', UPDATE_AVAILABLE: 'update_available',
        },
        id: undefined,
        connect: maskAsNative(function connect() {
          throw new TypeError('Error in invocation of runtime.connect(optional string extensionId, optional object connectInfo): chrome.runtime.connect() called from a webpage must specify an Extension ID (string) for its first argument.');
        }, 'connect'),
        sendMessage: maskAsNative(function sendMessage() {
          throw new TypeError('Error in invocation of runtime.sendMessage(optional string extensionId, any message, optional object options, optional function callback): chrome.runtime.sendMessage() called from a webpage must specify an Extension ID (string) for its first argument.');
        }, 'sendMessage'),
      };
    }
    const perf = g.performance;
    const originMs = perf && typeof perf.timeOrigin === 'number' ? perf.timeOrigin : Date.now();
    const nowMs = () => (perf && typeof perf.now === 'function' ? perf.now() : 0);
    if (typeof chromeObj.csi !== 'function') {
      chromeObj.csi = maskAsNative(function csi() {
        const elapsed = nowMs();
        return {
          onloadT: Math.round(originMs + elapsed),
          pageT: Number(elapsed.toFixed(3)),
          startE: Math.round(originMs),
          tran: 15,
        };
      }, 'csi');
    }
    if (typeof chromeObj.loadTimes !== 'function') {
      chromeObj.loadTimes = maskAsNative(function loadTimes() {
        const baseSec = originMs / 1000;
        const elapsedSec = nowMs() / 1000;
        return {
          commitLoadTime: baseSec + elapsedSec * 0.4,
          connectionInfo: 'h2',
          finishDocumentLoadTime: baseSec + elapsedSec * 0.8,
          finishLoadTime: baseSec + elapsedSec,
          firstPaintAfterLoadTime: 0,
          firstPaintTime: baseSec + elapsedSec * 0.5,
          navigationType: 'Other',
          npnNegotiatedProtocol: 'h2',
          requestTime: baseSec,
          startLoadTime: baseSec,
          wasAlternateProtocolAvailable: false,
          wasFetchedViaSpdy: true,
          wasNpnNegotiated: true,
        };
      }, 'loadTimes');
    }
  }

  const platformStr = String((nav && nav.platform) || '');
  const webglProfile = platformStr.includes('Mac')
    ? { vendor: 'Google Inc. (Apple)', renderer: 'ANGLE (Apple, ANGLE Metal Renderer: Apple M1, Unspecified Version)' }
    : platformStr.includes('Linux')
      ? { vendor: 'Google Inc. (Intel)', renderer: 'ANGLE (Intel, Mesa Intel(R) UHD Graphics 630 (CFL GT2), OpenGL 4.6)' }
      : { vendor: 'Google Inc. (Intel)', renderer: 'ANGLE (Intel, Intel(R) UHD Graphics 630 (0x00003E9B) Direct3D11 vs_5_0 ps_5_0, D3D11)' };

  for (const ctorName of ['WebGLRenderingContext', 'WebGL2RenderingContext']) {
    const proto = g[ctorName] && g[ctorName].prototype;
    if (!proto || typeof proto.getParameter !== 'function') continue;
    const origGetParam = proto.getParameter;
    const paramProxy = new Proxy(origGetParam, {
      apply(target, thisArg, argList) {
        const val = Reflect.apply(target, thisArg, argList);
        const param = argList && argList[0];
        if (param === 0x9245 && typeof val === 'string' && /Google|SwiftShader|Mesa\/X\.org|llvmpipe/i.test(val)) {
          return webglProfile.vendor;
        }
        if (param === 0x9246 && typeof val === 'string' && /SwiftShader|llvmpipe|Subzero/i.test(val)) {
          return webglProfile.renderer;
        }
        return val;
      },
    });
    maskedFns.set(paramProxy, 'function getParameter() { [native code] }');
    try {
      Object.defineProperty(proto, 'getParameter', {
        value: paramProxy,
        writable: true,
        enumerable: true,
        configurable: true,
      });
    } catch (_) {}
  }
})();"#;

impl PageSettings {
    /// Returns the zero-leak stealth hardening JavaScript source suitable for
    /// `Page.addScriptToEvaluateOnNewDocument` (zero `Runtime.enable`).
    pub const fn zero_leak_stealth_script() -> &'static str {
        ZERO_LEAK_STEALTH_SCRIPT
    }

    /// Returns the zero-leak stealth hardening script wrapped as an
    /// [`crate::InitScript`].
    pub fn zero_leak_init_script() -> crate::InitScript {
        crate::InitScript::from_source(ZERO_LEAK_STEALTH_SCRIPT)
    }
}

/// Derive the ordered `navigator.languages` list that Chromium constructs from
/// an `Emulation.setUserAgentOverride` `acceptLanguage` string (stripping
/// `;q=...` quality parameters and deduplicating).
pub fn navigator_languages_for_accept_language(accept_language: &str) -> Vec<String> {
    let mut out = Vec::new();
    for item in accept_language.split(',') {
        let tag = item.split(';').next().unwrap_or("").trim();
        if !tag.is_empty() && tag != "*" && !out.iter().any(|existing| existing == tag) {
            out.push(tag.to_owned());
        }
    }
    out
}

struct CachedFingerprintMeta {
    user_agent: &'static str,
    platform: Option<&'static str>,
    metadata_full: Option<Value>,
    metadata_without_brands: Option<Value>,
}

fn cached_fingerprint_meta() -> &'static [CachedFingerprintMeta] {
    static CACHE: std::sync::OnceLock<Vec<CachedFingerprintMeta>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        FINGERPRINTS
            .iter()
            .map(|entry| {
                let hints = entry.client_hints();
                CachedFingerprintMeta {
                    user_agent: entry.user_agent,
                    platform: navigator_platform(entry.user_agent),
                    metadata_full: hints.as_ref().map(ClientHints::metadata),
                    metadata_without_brands: hints
                        .as_ref()
                        .map(ClientHints::metadata_without_brands),
                }
            })
            .collect()
    })
}

fn build_unlisted_ua_metadata(user_agent: &str, own_metadata: bool) -> Option<Value> {
    let rest = user_agent.split("Chrome/").nth(1)?;
    let major_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if major_len == 0 {
        return None;
    }
    let major = &rest[..major_len];
    let (platform, platform_version) = platform_hints_cow(user_agent)?;
    let arch = architecture(user_agent);
    if own_metadata {
        let mut map = serde_json::Map::with_capacity(8);
        map.insert("platform".into(), Value::String(platform.into()));
        map.insert(
            "platformVersion".into(),
            Value::String(platform_version.into_owned()),
        );
        map.insert("architecture".into(), Value::String(arch.into()));
        map.insert("bitness".into(), Value::String("64".into()));
        map.insert("model".into(), Value::String(String::new()));
        map.insert("mobile".into(), Value::Bool(false));
        map.insert("wow64".into(), Value::Bool(false));
        map.insert(
            "formFactors".into(),
            Value::Array(vec![Value::String("Desktop".into())]),
        );
        return Some(Value::Object(map));
    }
    let full_major = format!("{major}.0.0.0");
    let full_grease = format!("{}.0.0.0", GREASE_BRAND.1);
    let make_brand = |name: &str, ver: &str| {
        let mut b = serde_json::Map::with_capacity(2);
        b.insert("brand".into(), Value::String(name.into()));
        b.insert("version".into(), Value::String(ver.into()));
        Value::Object(b)
    };
    let mut map = serde_json::Map::with_capacity(10);
    map.insert(
        "brands".into(),
        Value::Array(vec![
            make_brand("Google Chrome", major),
            make_brand("Chromium", major),
            make_brand(GREASE_BRAND.0, GREASE_BRAND.1),
        ]),
    );
    map.insert(
        "fullVersionList".into(),
        Value::Array(vec![
            make_brand("Google Chrome", &full_major),
            make_brand("Chromium", &full_major),
            make_brand(GREASE_BRAND.0, &full_grease),
        ]),
    );
    map.insert("platform".into(), Value::String(platform.into()));
    map.insert(
        "platformVersion".into(),
        Value::String(platform_version.into_owned()),
    );
    map.insert("architecture".into(), Value::String(arch.into()));
    map.insert("bitness".into(), Value::String("64".into()));
    map.insert("model".into(), Value::String(String::new()));
    map.insert("mobile".into(), Value::Bool(false));
    map.insert("wow64".into(), Value::Bool(false));
    map.insert(
        "formFactors".into(),
        Value::Array(vec![Value::String("Desktop".into())]),
    );
    Some(Value::Object(map))
}

pub(crate) fn build_ua_override_params(
    agent: &str,
    effective_accept_language: Option<&str>,
    own_metadata: bool,
) -> Value {
    let mut params = serde_json::Map::with_capacity(4);
    params.insert("userAgent".into(), Value::String(agent.to_owned()));
    if let Some(accept_language) = effective_accept_language {
        params.insert(
            "acceptLanguage".into(),
            Value::String(accept_language.to_owned()),
        );
    }
    if let Some(cached) = cached_fingerprint_meta()
        .iter()
        .find(|entry| entry.user_agent == agent)
    {
        if let Some(platform) = cached.platform {
            params.insert("platform".into(), Value::String(platform.into()));
        }
        let metadata = if own_metadata {
            cached.metadata_without_brands.as_ref()
        } else {
            cached.metadata_full.as_ref()
        };
        if let Some(metadata) = metadata {
            params.insert("userAgentMetadata".into(), metadata.clone());
        }
        return Value::Object(params);
    }
    if let Some(platform) = navigator_platform(agent) {
        params.insert("platform".into(), Value::String(platform.into()));
    }
    // An override without metadata empties `navigator.userAgentData`
    // entirely, which is itself a mismatch signal (D-0xx). Playwright
    // sends the metadata for the same reason (crPage
    // `_updateUserAgent`). A caller's own agent takes the table's
    // brands; the launched build's own agent keeps its own.
    if let Some(metadata) = build_unlisted_ua_metadata(agent, own_metadata) {
        params.insert("userAgentMetadata".into(), metadata);
    }
    Value::Object(params)
}

impl BrowserPage {
    /// Register the zero-leak stealth hardening script on this page via
    /// `Page.addScriptToEvaluateOnNewDocument` (zero `Runtime.enable`).
    /// Returns the CDP script identifier when returned by the browser.
    pub async fn install_zero_leak_stealth(&self) -> Result<String, BrowserError> {
        let reply = self
            .raw(
                crate::INIT_SCRIPT_CDP_METHOD,
                json!({ "source": ZERO_LEAK_STEALTH_SCRIPT }),
            )
            .await?;
        Ok(reply
            .get("identifier")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    /// Install zero-leak stealth hardening and apply session [`PageSettings`]
    /// without ever enabling the `Runtime` domain.
    pub async fn apply_settings_with_stealth(
        &self,
        settings: &PageSettings,
    ) -> Result<(), BrowserError> {
        let _ = self.install_zero_leak_stealth().await?;
        self.apply_settings(settings).await
    }

    /// Apply locale/timezone/user-agent emulation and initial cookies.
    pub async fn apply_settings(&self, settings: &PageSettings) -> Result<(), BrowserError> {
        let caps = self.capabilities();
        if let Some((width, height)) = settings.viewport {
            // The window resize goes first: Playwright does the same, because
            // `window.outerWidth`/`outerHeight` report the window, not the
            // emulated viewport, and the override must survive the resize.
            if caps.supports_window_bounds {
                self.align_window_with_screen(width, height).await;
            }
            self.raw(
                "Emulation.setDeviceMetricsOverride",
                json!({"width": width, "height": height, "deviceScaleFactor": 1,
                    "mobile": false, "screenWidth": width, "screenHeight": height}),
            )
            .await?;
        }
        if let Some(timezone) = &settings.timezone_id {
            self.raw(
                "Emulation.setTimezoneOverride",
                json!({ "timezoneId": timezone }),
            )
            .await
            .map_err(|error| {
                BrowserError::InvalidArgument(format!("Invalid timezone ID '{timezone}': {error}"))
            })?;
            if caps.requires_timezone_verification {
                self.verify_timezone(timezone).await?;
            }
        }
        if let Some(locale) = &settings.locale {
            self.raw("Emulation.setLocaleOverride", json!({ "locale": locale }))
                .await
                .map_err(|error| {
                    BrowserError::InvalidArgument(format!("Invalid locale '{locale}': {error}"))
                })?;
        }
        // A headless launch only renames `HeadlessChrome/` in its own
        // User-Agent. Its brands stay the launched build's own: metadata
        // without `brands` lets Chrome fill in its real brand list, GREASE
        // pair and full version, as Playwright's `calculateUserAgentMetadata`
        // does. A table identity here names a brand and GREASE pair this
        // binary does not ship, and Cloudflare's managed challenge rejects
        // that mismatch (D-040).
        let own_metadata = settings.user_agent.is_none() && settings.headless;
        let user_agent = match &settings.user_agent {
            Some(agent) => Some(agent.clone()),
            None if settings.headless => {
                let version = self
                    .connection
                    .send("Browser.getVersion", json!({}), None)
                    .await?;
                version
                    .get("userAgent")
                    .and_then(Value::as_str)
                    .map(|agent| agent.replace("HeadlessChrome/", "Chrome/"))
            }
            None => None,
        };
        let effective_accept_language = settings
            .accept_language
            .as_deref()
            .or(settings.locale.as_deref());
        if user_agent.is_some() || effective_accept_language.is_some() {
            let agent = match user_agent {
                Some(agent) => agent,
                None => self
                    .connection
                    .send("Browser.getVersion", json!({}), None)
                    .await?
                    .get("userAgent")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            };
            let params = build_ua_override_params(&agent, effective_accept_language, own_metadata);
            self.raw("Emulation.setUserAgentOverride", params.clone())
                .await?;
            self.monitor.lock().applied_user_agent = Some(agent);
            if caps.supports_child_frame_auto_attach {
                self.override_child_frames(params).await;
            }
        }
        if !settings.cookies.is_empty() {
            self.set_cookies(&settings.cookies).await?;
        }
        if settings.resource_filter.is_active() {
            self.set_resource_filter(settings.resource_filter).await?;
        }
        Ok(())
    }

    /// Give every out-of-process iframe of this page the override the page
    /// itself got. `Emulation.setUserAgentOverride` reaches only the session
    /// it is sent on, and Cloudflare's Turnstile widget is such an iframe: it
    /// kept the `HeadlessChrome/` agent, and the managed challenge rejected
    /// every press while the page and its widget disagreed (D-040).
    /// Playwright does the same through auto-attach (crPage `_updateUserAgent`
    /// runs for every frame session).
    ///
    /// Each child target is paused until it has the override, then resumed;
    /// targets that are not frames (workers) are resumed unchanged. A browser
    /// without auto-attach (Obscura) leaves the page as it was.
    async fn override_child_frames(&self, params: Value) {
        let mut events = self.connection.subscribe();
        let connection = self.connection.clone();
        let page_session = self.session_id.clone();
        let task = tokio::spawn(async move {
            let mut frames = std::collections::HashSet::from([page_session]);
            loop {
                let event = match events.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let parent = event.session_id.as_deref().unwrap_or_default();
                match event.method.as_str() {
                    "Target.attachedToTarget" if frames.contains(parent) => {
                        let Some(child) = event.params["sessionId"].as_str() else {
                            continue;
                        };
                        let child = child.to_owned();
                        let is_iframe = event.params["targetInfo"]["type"] == "iframe";
                        if is_iframe {
                            frames.insert(child.clone());
                        }
                        let connection = connection.clone();
                        let params = params.clone();
                        // Resume each child concurrently so a burst of third-party
                        // ad iframes does not serialize behind the first target.
                        tokio::spawn(async move {
                            if is_iframe {
                                let ua = connection.send(
                                    "Emulation.setUserAgentOverride",
                                    params,
                                    Some(&child),
                                );
                                let attach = connection.send(
                                    "Target.setAutoAttach",
                                    auto_attach(),
                                    Some(&child),
                                );
                                let _ = tokio::join!(ua, attach);
                            }
                            let _ = connection
                                .send("Runtime.runIfWaitingForDebugger", json!({}), Some(&child))
                                .await;
                        });
                    }
                    "Target.detachedFromTarget" if frames.contains(parent) => {
                        if let Some(child) = event.params["sessionId"].as_str() {
                            frames.remove(child);
                        }
                    }
                    _ => {}
                }
            }
        });
        let guard = crate::actions::MonitorGuard(task.abort_handle());
        if self
            .raw("Target.setAutoAttach", auto_attach())
            .await
            .is_ok()
        {
            *self
                .child_overrides
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(guard);
        }
    }

    /// Ask the browser window to become `width`x`height`, so
    /// `window.outerWidth`/`outerHeight` report the emulated `screen` instead of
    /// whatever the launch asked for. Playwright reads
    /// `Browser.getWindowForTarget` and calls `Browser.setWindowBounds` for the
    /// same reason (crPage `_updateViewport`), and it tolerates a page with no
    /// window in the same way.
    ///
    /// A CDP server that has no browser window (Obscura, the old headless
    /// shell) answers these commands with an error, and the viewport override
    /// still applies. Nothing is claimed here that a test does not check: the
    /// real-Chrome E2E reads `outerWidth`/`outerHeight` back, so a browser that
    /// silently keeps the old window size fails there, not silently here.
    async fn align_window_with_screen(&self, width: u32, height: u32) {
        let Ok(window) = self.raw("Browser.getWindowForTarget", json!({})).await else {
            return;
        };
        let Some(window_id) = window.get("windowId").and_then(Value::as_i64) else {
            return;
        };
        // A maximised, minimised or full-screen window refuses a size; Chrome
        // needs the normal state first (Playwright does the same).
        let state = window
            .pointer("/bounds/windowState")
            .and_then(Value::as_str)
            .unwrap_or("normal");
        if state != "normal" {
            let normal = json!({"windowId": window_id, "bounds": {"windowState": "normal"}});
            if self.raw("Browser.setWindowBounds", normal).await.is_err() {
                return;
            }
        }
        let sized = json!({"windowId": window_id, "bounds": {"width": width, "height": height}});
        let _ = self.raw("Browser.setWindowBounds", sized).await;
    }

    /// The timezone the page's own JavaScript engine reports. `Runtime.evaluate`
    /// works with `Runtime.enable` still off, so the stealth path keeps its
    /// promise not to turn Runtime on here. `None` means the browser has no JS
    /// realm yet (Obscura only creates one on navigation) or returned nothing.
    async fn resolved_timezone(&self) -> Result<Option<String>, BrowserError> {
        let value = self
            .raw(
                "Runtime.evaluate",
                json!({
                    "expression": "Intl.DateTimeFormat().resolvedOptions().timeZone",
                    "returnByValue": true,
                    "awaitPromise": false
                }),
            )
            .await?;
        if let Some(details) = value.get("exceptionDetails") {
            return Err(BrowserError::Protocol(details.to_string()));
        }
        Ok(value
            .pointer("/result/value")
            .and_then(Value::as_str)
            .filter(|zone| !zone.is_empty())
            .map(str::to_owned))
    }

    /// Obscura v0.2.7 accepts `Emulation.setTimezoneOverride` and does nothing
    /// (`obscura-cdp`'s `emulation` domain falls through to `Ok({})`). Never
    /// report success for an override the page does not observe: read the value
    /// back and, when the names differ, prove the browser honours overrides at
    /// all before treating the difference as an alias (Chrome reports `UTC` for
    /// `Etc/UTC`).
    async fn verify_timezone(&self, requested: &str) -> Result<(), BrowserError> {
        let actual = self.resolved_timezone().await?;
        if actual
            .as_deref()
            .is_some_and(|zone| timezone_names_agree(requested, zone))
        {
            return Ok(());
        }
        let reported = actual.clone().unwrap_or_else(|| "<unavailable>".into());
        // The requested name was canonicalised (or ignored). A probe zone that
        // matches neither name separates "alias" from "no emulation".
        let probe = ["Pacific/Kiritimati", "America/Adak", "Asia/Kathmandu"]
            .into_iter()
            .find(|probe| {
                !timezone_names_agree(probe, requested)
                    && !actual
                        .as_deref()
                        .is_some_and(|zone| timezone_names_agree(probe, zone))
            })
            .expect("three unrelated probe zones leave one free");
        let set = |zone: &str| {
            self.raw(
                "Emulation.setTimezoneOverride",
                json!({ "timezoneId": zone }),
            )
        };
        set(probe).await.map_err(|error| {
            BrowserError::InvalidArgument(format!("Invalid timezone ID '{requested}': {error}"))
        })?;
        let probed = self.resolved_timezone().await?;
        let honoured = probed
            .as_deref()
            .is_some_and(|zone| timezone_names_agree(probe, zone));
        // Do not leave the probe zone behind on a browser that accepts it.
        set(requested).await.map_err(|error| {
            BrowserError::InvalidArgument(format!("Invalid timezone ID '{requested}': {error}"))
        })?;
        if honoured {
            return Ok(());
        }
        Err(BrowserError::Protocol(format!(
            "Emulation.setTimezoneOverride was accepted but not honoured: requested '{requested}', the page reports '{reported}'. Obscura v0.2.7 accepts the command and ignores it, so timezone_id cannot be applied"
        )))
    }

    /// Add cookies given as Playwright cookie dictionaries.
    pub async fn set_cookies(&self, cookies: &[Value]) -> Result<(), BrowserError> {
        let mut converted = Vec::with_capacity(cookies.len());
        for cookie in cookies {
            let object = cookie
                .as_object()
                .ok_or_else(|| BrowserError::InvalidArgument("cookies must be objects".into()))?;
            let text = |key: &str| object.get(key).and_then(Value::as_str);
            let (Some(name), Some(value)) = (text("name"), text("value")) else {
                return Err(BrowserError::InvalidArgument(
                    "Cookie should have a name and a value".into(),
                ));
            };
            if text("url").is_none() && text("domain").is_none() {
                return Err(BrowserError::InvalidArgument(
                    "Cookie should have a url or a domain/path pair".into(),
                ));
            }
            let mut entry = json!({ "name": name, "value": value });
            for key in ["url", "domain", "path"] {
                if let Some(value) = text(key) {
                    entry[key] = value.into();
                }
            }
            if let Some(expires) = object.get("expires").and_then(Value::as_f64) {
                if expires >= 0.0 {
                    entry["expires"] = json!(expires);
                }
            }
            for (from, to) in [("httpOnly", "httpOnly"), ("secure", "secure")] {
                if let Some(flag) = object.get(from).and_then(Value::as_bool) {
                    entry[to] = flag.into();
                }
            }
            if let Some(same_site) = text("sameSite") {
                if !matches!(same_site, "Strict" | "Lax" | "None") {
                    return Err(BrowserError::InvalidArgument(format!(
                        "Invalid sameSite '{same_site}'"
                    )));
                }
                entry["sameSite"] = same_site.into();
            }
            if let Some(key) = text("partitionKey") {
                entry["partitionKey"] = json!({"topLevelSite": key, "hasCrossSiteAncestor": false});
            }
            converted.push(entry);
        }
        self.raw("Network.setCookies", json!({ "cookies": converted }))
            .await?;
        Ok(())
    }

    /// Replace the extra request headers sent by this page (empty clears).
    pub async fn set_extra_headers(
        &self,
        headers: &BTreeMap<String, String>,
    ) -> Result<(), BrowserError> {
        for (name, value) in headers {
            if name.is_empty()
                || name.bytes().any(|b| b <= b' ' || b == b':' || b >= 0x7f)
                || value.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0'))
            {
                return Err(BrowserError::InvalidArgument(format!(
                    "invalid extra header '{name}'"
                )));
            }
        }
        self.raw("Network.enable", json!({})).await?;
        self.raw("Network.setExtraHTTPHeaders", json!({ "headers": headers }))
            .await?;
        Ok(())
    }

    /// Block requests to these domains and their subdomains (and nothing
    /// else); an empty list removes the block.
    pub async fn set_blocked_domains(&self, domains: &[String]) -> Result<(), BrowserError> {
        let mut patterns = Vec::with_capacity(domains.len() * 4);
        for domain in domains {
            let domain = domain.trim().trim_start_matches('.').to_ascii_lowercase();
            if domain.is_empty()
                || !domain
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
            {
                return Err(BrowserError::InvalidArgument(format!(
                    "invalid blocked domain '{domain}'"
                )));
            }
            patterns.push(format!("*://{domain}/*"));
            patterns.push(format!("*://{domain}:*/*"));
            patterns.push(format!("*://*.{domain}/*"));
            patterns.push(format!("*://*.{domain}:*/*"));
        }
        self.raw("Network.enable", json!({})).await?;
        self.raw("Network.setBlockedURLs", json!({ "urls": patterns }))
            .await?;
        Ok(())
    }

    /// Fail requests of the given CDP resource types (upstream
    /// `disable_resources`) through `Fetch` interception of only those
    /// types; `false` stops intercepting. WAF challenge domains are always
    /// exempt so solver widgets never break.
    pub async fn set_resources_disabled(&self, disabled: bool) -> Result<(), BrowserError> {
        // Pause every request and decide by its resource type in the page
        // monitor; type-specific Fetch filters differ between versions. The
        // same `Fetch.enable` carries the proxy auth hook, and a second
        // `Fetch.enable` would replace both its patterns and that flag, so
        // every user of the domain goes through one sync (D-035).
        self.monitor.lock().resource_filter.disable_resources = disabled;
        self.sync_fetch_interception().await
    }

    /// Enable or disable blocking of known third-party analytics/ad/tracker
    /// endpoints while keeping WAF challenge endpoints exempt.
    pub async fn set_block_trackers(&self, enabled: bool) -> Result<(), BrowserError> {
        self.monitor.lock().resource_filter.block_trackers = enabled;
        self.sync_fetch_interception().await
    }

    /// Replace the page's [`SmartResourceFilter`] and synchronize CDP `Fetch`
    /// interception.
    pub async fn set_resource_filter(
        &self,
        filter: SmartResourceFilter,
    ) -> Result<(), BrowserError> {
        self.monitor.lock().resource_filter = filter;
        self.sync_fetch_interception().await
    }

    /// Current [`SmartResourceFilter`] active on this page.
    pub fn resource_filter(&self) -> SmartResourceFilter {
        self.monitor.lock().resource_filter
    }
}

/// Chrome/ICU canonicalises some IANA names (`Etc/UTC` → `UTC`), so exact
/// string equality would reject a working override. The comparison stays
/// case-insensitive because CDP timezone IDs are IANA names.
fn timezone_names_agree(left: &str, right: &str) -> bool {
    const UTC: [&str; 8] = [
        "utc",
        "etc/utc",
        "gmt",
        "etc/gmt",
        "etc/universal",
        "universal",
        "zulu",
        "etc/zulu",
    ];
    let (left, right) = (left.trim(), right.trim());
    if left.eq_ignore_ascii_case(right) {
        return true;
    }
    let is_utc = |name: &str| UTC.iter().any(|alias| name.eq_ignore_ascii_case(alias));
    is_utc(left) && is_utc(right)
}

/// The probe/restore commands need no extra helper; this module only compares
/// timezone names.
#[cfg(test)]
mod timezone_override_tests {
    use super::timezone_names_agree;

    /// Chrome/ICU canonicalises `Etc/UTC` to `UTC`; the read-back check must
    /// not mistake that for an ignored override.
    #[test]
    fn timezone_names_compare_canonically() {
        assert!(timezone_names_agree("Asia/Tokyo", "asia/tokyo"));
        assert!(timezone_names_agree(" Etc/UTC ", "UTC"));
        assert!(timezone_names_agree("GMT", "Etc/UTC"));
        assert!(timezone_names_agree("America/New_York", "America/New_York"));
        assert!(!timezone_names_agree("Asia/Tokyo", "UTC"));
        assert!(!timezone_names_agree("America/New_York", "America/Chicago"));
        assert!(!timezone_names_agree("Etc/UTC", "Etc/GMT+5"));
    }
}

#[cfg(test)]
mod smart_resource_filter_tests {
    use super::*;

    #[test]
    fn waf_challenge_domains_are_never_blocked_even_under_fast_fetch() {
        let aggressive = SmartResourceFilter::fast_fetch();
        let waf_urls = [
            "https://challenges.cloudflare.com/turnstile/v0/api.js",
            "https://CHALLENGES.CLOUDFLARE.COM/cdn-cgi/challenge-platform/h/b/orchestrate.js",
            "https://cloudflare.com/cdn-cgi/l/chk_jschl",
            "https://www.cloudflare.com/cdn-cgi/challenge-platform/scripts/jsd/main.js",
            "https://example.com/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1",
            "https://geo.captcha-delivery.com/captcha/?initialCid=abc",
            "https://js.datadome.co/tags.js",
            "https://client-api.arkoselabs.com/fc/gc/",
            "https://client.px-cdn.net/PX12345/main.min.js",
            "https://collector.perimeterx.net/api/v2/collector",
            "https://js.hcaptcha.com/1/api.js",
            "https://www.recaptcha.net/recaptcha/api.js",
            "https://www.gstatic.com/recaptcha/releases/v1/recaptcha__en.js",
            "https://abc.awswaf.com/challenge.js",
            "https://abc.token.awswaf.com/token",
            "https://cdn.imperva.com/waf/check.png",
            "https://cdn.incapsula.com/reese84/font.woff2",
        ];

        for url in waf_urls {
            assert!(
                is_waf_challenge_url(url),
                "expected WAF allowlist match for {url}"
            );
            for resource_type in DISABLED_RESOURCE_TYPES {
                assert!(
                    !aggressive.should_block(url, Some(resource_type)),
                    "WAF URL {url} ({resource_type}) must NEVER be blocked"
                );
            }
            assert!(
                !aggressive.should_block(url, Some("Script")),
                "WAF script {url} must NEVER be blocked"
            );
        }
    }

    #[test]
    fn trackers_and_disabled_resources_are_blocked_when_enabled() {
        let tracker_urls = [
            "https://ad.doubleclick.net/ddm/activity/src=1",
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            "https://www.google-analytics.com/g/collect?v=2",
            "https://www.googletagmanager.com/gtm.js?id=GTM-1234",
            "https://www.facebook.net/tr?id=12345&ev=PageView",
            "https://FACEBOOK.NET/tr/pixel",
            "https://static.hotjar.com/c/hotjar-123.js",
            "https://www.clarity.ms/tag/abc",
            "https://static.ads-twitter.com/uwt.js",
        ];

        let default_filter = SmartResourceFilter::default();
        let trackers_only = SmartResourceFilter::trackers_only();
        let fast_fetch = SmartResourceFilter::fast_fetch();

        for url in tracker_urls {
            assert!(is_tracker_url(url), "expected tracker match for {url}");
            assert!(!default_filter.should_block(url, Some("Script")));
            assert!(trackers_only.should_block(url, Some("Script")));
            assert!(fast_fetch.should_block(url, Some("Script")));
        }

        // Media / images / fonts blocked when disable_resources is on, allowed when only trackers_only.
        let hero_img = "https://cdn.example.com/assets/hero.webp";
        let font_url = "https://cdn.example.com/fonts/inter.woff2";
        let app_script = "https://cdn.example.com/app.js";
        assert!(!trackers_only.should_block(hero_img, Some("Image")));
        assert!(fast_fetch.should_block(hero_img, Some("Image")));
        assert!(fast_fetch.should_block(font_url, Some("Font")));
        assert!(!fast_fetch.should_block(app_script, Some("Script")));
        assert!(!fast_fetch.should_block("https://example.com/", Some("Document")));
    }

    #[test]
    fn host_and_path_matching_avoid_partial_label_false_positives() {
        assert!(host_matches_domain("datadome.co", "datadome.co"));
        assert!(host_matches_domain("js.DataDome.CO", "datadome.co"));
        assert!(host_matches_domain("a.b.datadome.co", "datadome.co"));
        assert!(!host_matches_domain("evil-datadome.co", "datadome.co"));
        assert!(!host_matches_domain("notdatadome.co", "datadome.co"));
        assert!(!host_matches_domain("co", "datadome.co"));

        // Path boundary checks: `/translate` must not match `/tr`.
        assert!(!is_tracker_url("https://facebook.net/translate"));
        assert!(is_tracker_url("https://facebook.net/tr?id=1"));
        assert!(!is_waf_challenge_url(
            "https://www.gstatic.com/images/logo.png"
        ));
        assert!(is_waf_challenge_url(
            "https://www.gstatic.com/recaptcha/api.js"
        ));
        assert!(!is_waf_challenge_url("data:image/png;base64,AAAA"));
    }
}

#[cfg(test)]
mod launch_arg_tests {
    use super::*;

    #[test]
    fn feature_lists_are_merged_into_one_switch_each() {
        let args = upstream_launch_args(true);
        let merged = merge_feature_switches(&args);
        let disable: Vec<&String> = merged
            .iter()
            .filter(|a| a.starts_with("--disable-features="))
            .collect();
        assert_eq!(disable.len(), 1);
        for feature in [
            "PaintHolding",
            "Translate",
            "AudioServiceOutOfProcess",
            "TranslateUI",
        ] {
            assert!(
                disable[0].split(['=', ',']).any(|f| f == feature),
                "{feature} missing: {}",
                disable[0]
            );
        }
        let enable: Vec<&String> = merged
            .iter()
            .filter(|a| a.starts_with("--enable-features="))
            .collect();
        assert_eq!(enable.len(), 1);
        assert!(
            enable[0].contains("CDPScreenshotNewSurface") && enable[0].contains("NetworkService,")
        );
        assert_eq!(
            merged
                .iter()
                .filter(|a| a.as_str() == "--disable-blink-features=AutomationControlled")
                .count(),
            1
        );
        assert_eq!(
            merged
                .iter()
                .filter(|a| a.as_str() == "--no-first-run")
                .count(),
            1
        );
        assert!(!merged.iter().any(|a| a == "--no-sandbox"));
        assert!(!upstream_launch_args(false).contains(&"--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4".to_owned())
            || UPSTREAM_LAUNCH_ARGS.iter().any(|a| a.starts_with("--blink-settings=")));
    }

    /// Upstream adds the DoH template only when `dns_over_https` is on
    /// (`_base.py`), and the value is Cloudflare's resolver, verbatim.
    #[test]
    fn the_dns_over_https_flag_is_the_upstream_template() {
        assert_eq!(
            DNS_OVER_HTTPS_FLAG,
            "--dns-over-https-templates=https://cloudflare-dns.com/dns-query"
        );
        assert!(!upstream_launch_args(true).contains(&DNS_OVER_HTTPS_FLAG.to_owned()));
    }
}

#[cfg(test)]
mod fingerprint_tests {
    use super::{fingerprint_for, FINGERPRINTS};

    /// Region each locale may legitimately claim, so a user agent is never
    /// paired with a timezone no real user in that locale would have.
    fn allowed_regions(locale: &str) -> &'static [&'static str] {
        match locale {
            "ja-JP" => &["Asia/"],
            "en-GB" => &["Europe/"],
            "en-US" => &["America/", "Etc/UTC"],
            other => panic!("locale {other} has no region rule"),
        }
    }

    #[test]
    fn client_hints_only_appear_for_engines_that_send_them() {
        for entry in FINGERPRINTS {
            let chromium = entry.user_agent.contains("Chrome/");
            assert_eq!(
                !entry.sec_chua.is_empty(),
                chromium,
                "{} carries the wrong Client Hints",
                entry.user_agent
            );
            if chromium {
                let major = entry
                    .user_agent
                    .split("Chrome/")
                    .nth(1)
                    .and_then(|rest| rest.split('.').next())
                    .expect("a Chrome user agent has a version");
                assert!(
                    entry.sec_chua.contains(&format!("v=\"{major}\"")),
                    "Sec-CH-UA disagrees with the user agent version: {}",
                    entry.sec_chua
                );
            }
        }
    }

    #[test]
    fn accept_language_agrees_with_the_locale() {
        for entry in FINGERPRINTS {
            let primary = entry
                .accept_language
                .split(',')
                .next()
                .expect("an accept language has one entry");
            assert_eq!(
                primary, entry.locale,
                "accept language {primary} does not start with locale {}",
                entry.locale
            );
        }
    }

    #[test]
    fn the_timezone_matches_the_locale_region() {
        for entry in FINGERPRINTS {
            assert!(
                allowed_regions(entry.locale)
                    .iter()
                    .any(|prefix| entry.timezone_id.starts_with(prefix)),
                "{} is not a plausible timezone for {}",
                entry.timezone_id,
                entry.locale
            );
        }
    }

    #[test]
    fn page_settings_repeat_the_same_identity() {
        for entry in FINGERPRINTS {
            let settings = entry.page_settings();
            assert_eq!(settings.user_agent.as_deref(), Some(entry.user_agent));
            assert_eq!(settings.locale.as_deref(), Some(entry.locale));
            assert_eq!(settings.timezone_id.as_deref(), Some(entry.timezone_id));
        }
    }

    #[test]
    fn headers_omit_empty_client_hints() {
        let chromium = FINGERPRINTS[0].headers();
        assert!(chromium.iter().any(|(name, _)| name == "sec-ch-ua"));
        let firefox = FINGERPRINTS
            .iter()
            .find(|entry| entry.impersonate == "firefox151")
            .expect("a firefox identity");
        assert!(!firefox
            .headers()
            .iter()
            .any(|(name, _)| name.starts_with("sec-ch-ua")));
    }

    #[test]
    fn selection_is_deterministic_and_wraps() {
        assert_eq!(fingerprint_for(7), fingerprint_for(7));
        assert_eq!(fingerprint_for(0), &FINGERPRINTS[0]);
        assert_eq!(
            fingerprint_for(FINGERPRINTS.len() as u64),
            &FINGERPRINTS[0],
            "the index wraps instead of running past the table"
        );
        let last = fingerprint_for(FINGERPRINTS.len() as u64 - 1);
        assert_eq!(last, &FINGERPRINTS[FINGERPRINTS.len() - 1]);
    }
}

/// The Client Hints the page sees are built from the same table row as the
/// headers the HTTP tier sends, so the two can never drift apart.
#[cfg(test)]
mod client_hints_tests {
    use super::*;

    /// Rebuild a `Sec-CH-UA` header value from brands, the way Chrome writes it.
    fn header(brands: &[Brand]) -> String {
        brands
            .iter()
            .map(|brand| format!("\"{}\";v=\"{}\"", brand.name, brand.version))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn chromium_rows() -> impl Iterator<Item = &'static Fingerprint> {
        FINGERPRINTS
            .iter()
            .filter(|entry| !entry.sec_chua.is_empty())
    }

    /// The metadata brands are the `Sec-CH-UA` header, and the metadata
    /// platform is the `Sec-CH-UA-Platform` value: one identity, three places.
    #[test]
    fn chromium_rows_advertise_their_own_client_hints() {
        assert!(chromium_rows().count() > 0, "the table has no Chromium row");
        for entry in chromium_rows() {
            let hints = entry
                .client_hints()
                .unwrap_or_else(|| panic!("{} has no client hints", entry.user_agent));
            assert_eq!(
                header(&hints.brands),
                entry.sec_chua,
                "{}",
                entry.user_agent
            );
            assert_eq!(
                format!("\"{}\"", hints.platform),
                entry.sec_chua_platform,
                "{}",
                entry.user_agent
            );
            assert_eq!(hints.mobile, entry.sec_chua_mobile == "?1");
            assert_eq!(hints.architecture, "x86");
            assert_eq!(hints.bitness, "64");
        }
    }

    /// A User-Agent whose platform and version disagree with the metadata is the
    /// mismatch this whole path exists to remove.
    #[test]
    fn the_metadata_platform_agrees_with_the_user_agent() {
        for entry in chromium_rows() {
            let hints = entry.client_hints().expect("client hints");
            let (platform, version) = platform_hints(entry.user_agent).expect("a desktop platform");
            assert_eq!(hints.platform, platform, "{}", entry.user_agent);
            assert_eq!(hints.platform_version, version, "{}", entry.user_agent);
            assert!(!hints.platform_version.is_empty());
        }
        // The pinned table only carries Windows, macOS and Linux desktops; each
        // platform's version is fixed, so a table edit cannot silently change it.
        let windows = FINGERPRINTS[0].client_hints().expect("windows");
        assert_eq!(windows.platform_version, "10.0.0");
        let macos = FINGERPRINTS[2].client_hints().expect("macos");
        assert_eq!(
            (macos.platform, macos.platform_version.as_str()),
            ("macOS", "10.15.7")
        );
        let linux = FINGERPRINTS[4].client_hints().expect("linux");
        assert_eq!(
            (linux.platform, linux.platform_version.as_str()),
            ("Linux", "6.6.0")
        );
    }

    /// The brand versions are the User-Agent's own Chrome major, in both the
    /// major-only list and the full version list, so `Sec-CH-UA` cannot claim a
    /// different Chrome than the User-Agent does.
    #[test]
    fn the_metadata_brands_agree_with_the_user_agent_version() {
        for entry in chromium_rows() {
            let hints = entry.client_hints().expect("client hints");
            let major = entry
                .user_agent
                .split("Chrome/")
                .nth(1)
                .and_then(|rest| rest.split('.').next())
                .expect("a Chrome user agent has a version");
            for brand in &hints.brands {
                if brand.name.contains("Chromium") || brand.name == "Google Chrome" {
                    assert_eq!(brand.version, major, "{}", entry.user_agent);
                }
            }
            let metadata = hints.metadata();
            let full: Vec<String> = metadata["fullVersionList"]
                .as_array()
                .expect("fullVersionList")
                .iter()
                .map(|brand| {
                    format!(
                        "{}/{}",
                        brand["brand"].as_str().unwrap(),
                        brand["version"].as_str().unwrap()
                    )
                })
                .collect();
            assert_eq!(
                full,
                vec![
                    format!("Google Chrome/{major}.0.0.0"),
                    format!("Chromium/{major}.0.0.0"),
                    format!("{}/{}.0.0.0", GREASE_BRAND.0, GREASE_BRAND.1),
                ],
                "{}",
                entry.user_agent
            );
        }
    }

    /// The pinned Chrome protocol revision has no `fullVersion` field, and an
    /// unknown field is a CDP error rather than a silently ignored one.
    #[test]
    fn the_metadata_is_the_payload_the_protocol_expects() {
        let hints = FINGERPRINTS[0].client_hints().expect("client hints");
        let metadata = hints.metadata();
        let object = metadata.as_object().expect("an object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "architecture",
                "bitness",
                "brands",
                "formFactors",
                "fullVersionList",
                "mobile",
                "model",
                "platform",
                "platformVersion",
                "wow64",
            ],
            "{metadata}"
        );
        assert_eq!(metadata["platform"], "Windows");
        assert_eq!(metadata["platformVersion"], "10.0.0");
        assert_eq!(metadata["architecture"], "x86");
        assert_eq!(metadata["bitness"], "64");
        assert_eq!(metadata["model"], "");
        assert_eq!(metadata["mobile"], false);
        assert_eq!(metadata["wow64"], false);
        assert_eq!(metadata["formFactors"], json!(["Desktop"]));
    }

    /// Firefox and Safari send no Client Hints; advertising Chrome's would be
    /// the contradiction the table exists to avoid.
    #[test]
    fn engines_without_client_hints_get_none() {
        let mut seen = 0;
        for entry in FINGERPRINTS
            .iter()
            .filter(|entry| entry.sec_chua.is_empty())
        {
            seen += 1;
            assert_eq!(entry.client_hints(), None, "{}", entry.user_agent);
            assert_eq!(client_hints_for(entry.user_agent), None);
        }
        assert!(seen > 0, "the table has no non-Chromium row");
        assert_eq!(client_hints_for("curl/8.7.1"), None);
        assert_eq!(
            client_hints_for("Mozilla/5.0 (X11; Linux x86_64) HeadlessChrome-ish"),
            None,
            "a User-Agent without a Chrome/{{major}} token has no brands to advertise"
        );
    }

    /// The product path overrides the launched Chrome's User-Agent without
    /// naming a table row (`user_agent: None`), so the hints have to follow that
    /// string: the same Chrome major, and the platform it really is.
    #[test]
    fn an_unlisted_chrome_user_agent_derives_its_own_hints() {
        let linux = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) \
                     Chrome/156.0.0.0 Safari/537.36";
        let hints = client_hints_for(linux).expect("a Chromium user agent");
        assert_eq!(hints.platform, "Linux");
        assert_eq!(hints.platform_version, "6.6.0");
        assert_eq!(
            header(&hints.brands),
            format!(
                "\"Google Chrome\";v=\"156\", \"Chromium\";v=\"156\", \"{}\";v=\"{}\"",
                GREASE_BRAND.0, GREASE_BRAND.1
            )
        );
        assert_eq!(
            hints.metadata()["fullVersionList"][0]["version"],
            "156.0.0.0"
        );

        let windows = client_hints_for(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
             Chrome/149.0.0.0 Safari/537.36",
        )
        .expect("a Chromium user agent");
        assert_eq!(
            (windows.platform, windows.platform_version.as_str()),
            ("Windows", "10.0.0")
        );

        let macos = client_hints_for(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like \
             Gecko) Chrome/149.0.0.0 Safari/537.36",
        )
        .expect("a Chromium user agent");
        assert_eq!(
            (macos.platform, macos.platform_version.as_str()),
            ("macOS", "10.15.7")
        );
    }

    /// A User-Agent that names no platform the table supports has no knowable
    /// Client Hints; inventing a platform would be the mismatch itself.
    #[test]
    fn an_unknown_platform_has_no_hints() {
        assert_eq!(
            client_hints_for("Mozilla/5.0 (PlayStation; 5.00) Chrome/120.0.0.0 Safari/537.36"),
            None
        );
    }

    /// Upstream's stealth context fixes `screen` and `viewport` at 1920x1080,
    /// which is the size the launch window asks for.
    #[test]
    fn the_upstream_viewport_is_the_launch_window_size() {
        assert_eq!(UPSTREAM_VIEWPORT, (1920, 1080));
    }
}
