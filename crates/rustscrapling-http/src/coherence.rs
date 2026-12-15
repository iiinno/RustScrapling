//! HTTP header & TLS fingerprint coherence validation (#393) and
//! browser-to-HTTP session cookie handoff (L4-04).
//!
//! Verifies that outgoing or observed HTTP headers are mutually consistent
//! across `User-Agent`, `Sec-CH-UA`, `Sec-CH-UA-Platform`, `Sec-CH-UA-Mobile`,
//! `Accept-Language`, and the active `wreq` TLS/HTTP2 impersonation profile so
//! transport profiles and persona/locale overrides never drift into
//! contradictory combinations.
//!
//! Also provides [`CoherentFingerprintProfile`] and [`SessionHandoffJar`] so
//! browser-earned cookies (e.g. after clearing a WAF/Cloudflare challenge on
//! page 1) can be replayed directly on the fast `wreq` HTTP tier for pages
//! 2..N of the same origin with an identical TLS+header fingerprint and
//! strict RFC 6265 `Secure`/`HttpOnly`/`Path`/domain-suffix/TTL enforcement.

use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs::OpenOptions;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use url::Url;
use wreq::header::{HeaderMap, HeaderName, HeaderValue};
use wreq::IntoEmulation;
use wreq_util::Emulation;

use crate::{ErrorKind, HttpError, HttpRequest};

/// Schema version for persisted [`SessionHandoffJar`] files (L6-03).
pub const SESSION_HANDOFF_JAR_SCHEMA_VERSION: u32 = 1;

/// Maximum persisted [`SessionHandoffJar`] file size accepted on load (16 MiB).
const MAX_PERSISTED_JAR_BYTES: u64 = 16 * 1024 * 1024;

/// Exact Chrome document navigation header order.
///
/// Optional contextual headers (`referer`, `priority`, `cookie`) follow in
/// [`crate::canonical_header_order`].
pub const CHROME_NAVIGATION_HEADER_ORDER: [&str; 12] = [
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
    "accept-encoding",
    "accept-language",
];

/// Canonical Chrome document navigation `Accept` header value.
pub const CHROME_NAVIGATION_ACCEPT: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7";
/// Canonical Chrome / Firefox `Accept-Encoding` header value.
pub const CHROME_ACCEPT_ENCODING: &str = "gzip, deflate, br, zstd";
const FIREFOX_NAVIGATION_ACCEPT: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const SAFARI_NAVIGATION_ACCEPT: &str =
    "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
const SAFARI_ACCEPT_ENCODING: &str = "gzip, deflate, br";

/// Single header coherence contradiction detected by [`validate_header_coherence`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeaderCoherenceIssue {
    pub code: String,
    pub message: String,
}

/// Structured coherence verdict for a set of HTTP request headers.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeaderCoherenceReport {
    pub ok: bool,
    pub issues: Vec<HeaderCoherenceIssue>,
}

impl HeaderCoherenceReport {
    pub fn has_issue(&self, code: &str) -> bool {
        self.issues.iter().any(|issue| issue.code == code)
    }
}

/// Zero-allocation error code returned by fast pre-flight coherence checks
/// ([`check_header_coherence_zero_alloc`] and
/// [`CoherentFingerprintProfile::check_headers_zero_alloc`]).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoherenceMismatch {
    SecChUaOnNonChromium,
    SecChUaVersionMismatch,
    SecChUaEdgeVersionMismatch,
    SecChUaPlatformMismatch,
    SecChUaMobileUaMismatch,
    SecChUaMobileViewportMismatch,
    SecChUaMobileInvalid,
    UaMobileViewportMismatch,
    AcceptLanguageMissing,
    AcceptLanguageLocaleMismatch,
    AcceptLanguageRegionMismatch,
    TlsFamilyMismatch,
    TlsVersionMismatch,
    TlsPlatformMismatch,
}

impl CoherenceMismatch {
    /// Canonical machine-readable issue code matching [`HeaderCoherenceIssue::code`].
    pub const fn code(self) -> &'static str {
        match self {
            Self::SecChUaOnNonChromium => "sec_ch_ua_on_non_chromium",
            Self::SecChUaVersionMismatch => "sec_ch_ua_version_mismatch",
            Self::SecChUaEdgeVersionMismatch => "sec_ch_ua_edge_version_mismatch",
            Self::SecChUaPlatformMismatch => "sec_ch_ua_platform_mismatch",
            Self::SecChUaMobileUaMismatch => "sec_ch_ua_mobile_ua_mismatch",
            Self::SecChUaMobileViewportMismatch => "sec_ch_ua_mobile_viewport_mismatch",
            Self::SecChUaMobileInvalid => "sec_ch_ua_mobile_invalid",
            Self::UaMobileViewportMismatch => "ua_mobile_viewport_mismatch",
            Self::AcceptLanguageMissing => "accept_language_missing",
            Self::AcceptLanguageLocaleMismatch => "accept_language_locale_mismatch",
            Self::AcceptLanguageRegionMismatch => "accept_language_region_mismatch",
            Self::TlsFamilyMismatch => "tls_family_mismatch",
            Self::TlsVersionMismatch => "tls_version_mismatch",
            Self::TlsPlatformMismatch => "tls_platform_mismatch",
        }
    }
}

impl fmt::Display for CoherenceMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for CoherenceMismatch {}

/// Canonical browser family associated with a TLS/HTTP2 impersonation profile.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserFamily {
    Chrome,
    Edge,
    Opera,
    Firefox,
    Safari,
    Other,
}

impl BrowserFamily {
    /// Infer browser family from a normalized `wreq` impersonation profile key.
    pub fn from_profile_key(key: &str) -> Self {
        let lower = key.trim();
        if starts_with_ignore_ascii_case(lower, "chrome") {
            Self::Chrome
        } else if starts_with_ignore_ascii_case(lower, "edge") {
            Self::Edge
        } else if starts_with_ignore_ascii_case(lower, "opera") {
            Self::Opera
        } else if starts_with_ignore_ascii_case(lower, "firefox") {
            Self::Firefox
        } else if starts_with_ignore_ascii_case(lower, "safari") {
            Self::Safari
        } else {
            Self::Other
        }
    }

    /// Infer browser family from a `User-Agent` header value (zero-alloc).
    pub fn from_user_agent(ua: &str) -> Option<Self> {
        if ua.contains("Edg/") || ua.contains("EdgA/") || ua.contains("EdgiOS/") {
            Some(Self::Edge)
        } else if ua.contains("OPR/") || ua.contains("Opera/") {
            Some(Self::Opera)
        } else if ua.contains("Chrome/") || ua.contains("Chromium/") || ua.contains("CriOS/") {
            Some(Self::Chrome)
        } else if ua.contains("Firefox/") || ua.contains("FxiOS/") {
            Some(Self::Firefox)
        } else if ua.contains("Safari/") && ua.contains("Version/") {
            Some(Self::Safari)
        } else {
            None
        }
    }

    /// Whether this browser family is Chromium-based and emits `Sec-CH-UA*` Client Hints.
    pub const fn is_chromium(self) -> bool {
        matches!(self, Self::Chrome | Self::Edge | Self::Opera)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Edge => "edge",
            Self::Opera => "opera",
            Self::Firefox => "firefox",
            Self::Safari => "safari",
            Self::Other => "other",
        }
    }
}

/// Platform and device metadata derived from a coherent TLS + HTTP fingerprint profile.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlatformMetadata {
    /// Canonical `Sec-CH-UA-Platform` OS name (`"Windows"`, `"macOS"`, `"Linux"`, `"Android"`, `"iOS"`).
    pub platform: String,
    /// CPU architecture hint (`"x86"` or `"arm"`).
    pub architecture: String,
    /// Pointer width hint (`"64"`).
    pub bitness: String,
    /// Whether the profile represents a mobile viewport/device class.
    pub mobile: bool,
    /// Primary BCP 47 locale tag derived from `Accept-Language` (e.g. `"en-US"`, `"ja-JP"`).
    pub locale: String,
}

/// Unified TLS ↔ Chrome/Browser fingerprint profile.
///
/// Deterministically binds a `wreq` HTTP/2+TLS impersonation profile key (e.g.
/// `"chrome149"`, `"edge148"`, `"firefox151"`, `"safari26"`) to its matching
/// `User-Agent`, `Sec-CH-UA*` Client Hints, `Accept-Language`, and
/// [`PlatformMetadata`] so HTTP requests and browser sessions never drift.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct CoherentFingerprintProfile {
    /// Canonical normalized `wreq` impersonation profile key (e.g. `"chrome149"`).
    pub impersonate_profile: String,
    /// Browser family corresponding to the TLS/HTTP2 profile.
    pub family: BrowserFamily,
    /// Major browser version extracted from the profile / `User-Agent` (e.g. `Some(149)`).
    pub major_version: Option<u32>,
    /// Coherent `User-Agent` header value.
    pub user_agent: String,
    /// Coherent `Sec-CH-UA` header value (`None` for Firefox/Safari).
    pub sec_ch_ua: Option<String>,
    /// Coherent `Sec-CH-UA-Platform` header value (e.g. `"\"macOS\""`; `None` for Firefox/Safari).
    pub sec_ch_ua_platform: Option<String>,
    /// Coherent `Sec-CH-UA-Mobile` header value (`"?0"` or `"?1"`; `None` for Firefox/Safari).
    pub sec_ch_ua_mobile: Option<String>,
    /// Coherent `Accept-Language` header value (e.g. `"en-US,en;q=0.9"`).
    pub accept_language: String,
    /// Derived platform & device metadata.
    pub platform: PlatformMetadata,
}

fn profile_cache() -> &'static RwLock<HashMap<String, Arc<CoherentFingerprintProfile>>> {
    static CACHE: OnceLock<RwLock<HashMap<String, Arc<CoherentFingerprintProfile>>>> =
        OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

impl CoherentFingerprintProfile {
    /// Deterministically derive a coherent fingerprint profile from a `wreq`
    /// impersonation profile name (e.g. `"chrome"`, `"chrome_149"`, `"edge"`,
    /// `"firefox"`, `"safari"`).
    pub fn from_impersonate(profile: &str) -> Result<Self, HttpError> {
        Self::from_impersonate_arc(profile).map(|arc| (*arc).clone())
    }

    /// Cached `Arc`-backed variant of [`Self::from_impersonate`] that avoids
    /// cloning the profile's header `String`s on hot lookup paths.
    pub fn from_impersonate_arc(profile: &str) -> Result<Arc<Self>, HttpError> {
        let (canonical_key, wreq_profile) = crate::resolve_impersonate_profile_ref(profile)?;

        if let Ok(guard) = profile_cache().read() {
            if let Some(cached) = guard.get(canonical_key.as_ref()) {
                return Ok(Arc::clone(cached));
            }
        }

        let emu = Emulation::builder()
            .profile(wreq_profile)
            .headers(true)
            .build()
            .into_emulation();

        let header_str = |name: &str| -> Option<String> {
            emu.headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };

        let family = BrowserFamily::from_profile_key(canonical_key.as_ref());
        let raw_ua = header_str("user-agent").unwrap_or_else(|| {
            synthesize_fallback_ua(family, extract_trailing_version(canonical_key.as_ref()))
        });

        let major_version = extract_ua_major_for_family(&raw_ua, family)
            .or_else(|| extract_trailing_version(canonical_key.as_ref()));

        let accept_language =
            header_str("accept-language").unwrap_or_else(|| "en-US,en;q=0.9".to_owned());

        let (sec_ch_ua, sec_ch_ua_platform, sec_ch_ua_mobile) = if family.is_chromium() {
            let platform_name = header_str("sec-ch-ua-platform")
                .map(|p| unquote_sf_string(&p).to_owned())
                .or_else(|| infer_ua_platform(&raw_ua).map(str::to_owned))
                .unwrap_or_else(|| "macOS".to_owned());
            let mobile_flag = header_str("sec-ch-ua-mobile")
                .and_then(|m| parse_sf_bool(&m))
                .unwrap_or_else(|| infer_ua_mobile(&raw_ua));

            let ch_ua = header_str("sec-ch-ua").unwrap_or_else(|| {
                let maj = major_version.unwrap_or(149);
                synthesize_sec_ch_ua(family, maj)
            });
            let ch_platform = format!("\"{platform_name}\"");
            let ch_mobile = if mobile_flag { "?1" } else { "?0" }.to_owned();
            (Some(ch_ua), Some(ch_platform), Some(ch_mobile))
        } else {
            (None, None, None)
        };

        let platform_name = sec_ch_ua_platform
            .as_deref()
            .map(unquote_sf_string)
            .or_else(|| infer_ua_platform(&raw_ua))
            .unwrap_or("macOS")
            .to_owned();
        let mobile = sec_ch_ua_mobile
            .as_deref()
            .and_then(parse_sf_bool)
            .unwrap_or_else(|| infer_ua_mobile(&raw_ua));
        let architecture = infer_architecture(&raw_ua, &platform_name).to_owned();
        let locale = primary_locale_from_accept_language(&accept_language)
            .unwrap_or("en-US")
            .to_owned();

        let key_owned = canonical_key.into_owned();
        let derived = Arc::new(Self {
            impersonate_profile: key_owned.clone(),
            family,
            major_version,
            user_agent: raw_ua,
            sec_ch_ua,
            sec_ch_ua_platform,
            sec_ch_ua_mobile,
            accept_language,
            platform: PlatformMetadata {
                platform: platform_name,
                architecture,
                bitness: "64".to_owned(),
                mobile,
                locale,
            },
        });

        if let Ok(mut guard) = profile_cache().write() {
            guard.insert(key_owned, Arc::clone(&derived));
        }

        Ok(derived)
    }

    /// Return the default coherent Chrome profile (`"chrome"` / `chrome149`).
    pub fn chrome_default() -> Self {
        Self::from_impersonate("chrome").expect("built-in chrome profile must resolve")
    }

    /// Return a copy of this profile with `Accept-Language` and `platform.locale`
    /// updated coherently for the given BCP 47 locale (e.g. `"ja-JP"`, `"en-GB"`).
    pub fn with_locale(mut self, locale: &str) -> Self {
        let trimmed = locale.trim();
        if trimmed.is_empty() {
            return self;
        }
        self.platform.locale = trimmed.to_owned();
        self.accept_language = format_accept_language_for_locale(trimmed);
        self
    }

    /// Return a copy of this profile with an explicit `Accept-Language` header,
    /// keeping `platform.locale` synchronized to its primary language tag.
    pub fn with_accept_language(mut self, accept_language: impl Into<String>) -> Self {
        let value = accept_language.into();
        if let Some(primary) = primary_locale_from_accept_language(&value) {
            self.platform.locale = primary.to_owned();
        }
        self.accept_language = value;
        self
    }

    /// Return a copy of this profile adjusted to the requested OS platform
    /// (`"Windows"`, `"macOS"`, `"Linux"`, `"Android"`, `"iOS"`) and `mobile`
    /// class while keeping `User-Agent`, `Sec-CH-UA-Platform`, and
    /// `Sec-CH-UA-Mobile` mutually coherent.
    pub fn with_platform(mut self, platform: &str, mobile: bool) -> Self {
        let canonical_platform = canonicalize_platform_name(platform);
        self.platform.platform = canonical_platform.to_owned();
        self.platform.mobile = mobile;
        self.platform.architecture = if matches!(canonical_platform, "Android" | "iOS") {
            "arm"
        } else {
            "x86"
        }
        .to_owned();
        self.platform.bitness = "64".to_owned();

        if self.family.is_chromium() {
            self.sec_ch_ua_platform = Some(format!("\"{canonical_platform}\""));
            self.sec_ch_ua_mobile = Some(if mobile { "?1" } else { "?0" }.to_owned());
        } else {
            self.sec_ch_ua = None;
            self.sec_ch_ua_platform = None;
            self.sec_ch_ua_mobile = None;
        }

        self.user_agent = rewrite_ua_for_platform(
            &self.user_agent,
            self.family,
            self.major_version,
            canonical_platform,
            mobile,
        );
        self
    }

    /// Zero-allocation iterator over this profile's coherent identity headers
    /// in canonical browser wire order.
    #[inline]
    pub fn for_each_identity_header<'a, F>(&'a self, mut emit: F)
    where
        F: FnMut(&'static str, &'a str),
    {
        if self.family.is_chromium() {
            if let Some(ref ch_ua) = self.sec_ch_ua {
                emit("sec-ch-ua", ch_ua.as_str());
            }
            if let Some(ref ch_mobile) = self.sec_ch_ua_mobile {
                emit("sec-ch-ua-mobile", ch_mobile.as_str());
            }
            if let Some(ref ch_platform) = self.sec_ch_ua_platform {
                emit("sec-ch-ua-platform", ch_platform.as_str());
            }
        }
        emit("user-agent", self.user_agent.as_str());
        emit("accept-language", self.accept_language.as_str());
    }

    /// Zero-allocation fast path emitting full document navigation headers in
    /// exact canonical browser order without duplicates.
    ///
    /// For Chromium families (Chrome, Edge, Opera), emits the exact 12-header
    /// [`CHROME_NAVIGATION_HEADER_ORDER`]: `sec-ch-ua`, `sec-ch-ua-mobile`,
    /// `sec-ch-ua-platform`, `upgrade-insecure-requests`, `user-agent`,
    /// `accept`, `sec-fetch-site`, `sec-fetch-mode`, `sec-fetch-user`,
    /// `sec-fetch-dest`, `accept-encoding`, `accept-language`.
    /// For Firefox and Safari, emits their native navigation order with zero
    /// `sec-ch-ua*` client-hint leakage.
    #[inline]
    pub fn apply_navigation_headers<'a, F>(&'a self, mut emit: F)
    where
        F: FnMut(&'static str, &'a str),
    {
        match self.family {
            BrowserFamily::Firefox => {
                emit("user-agent", self.user_agent.as_str());
                emit("accept", FIREFOX_NAVIGATION_ACCEPT);
                emit("accept-language", self.accept_language.as_str());
                emit("accept-encoding", CHROME_ACCEPT_ENCODING);
                emit("upgrade-insecure-requests", "1");
                emit("sec-fetch-dest", "document");
                emit("sec-fetch-mode", "navigate");
                emit("sec-fetch-site", "none");
                emit("sec-fetch-user", "?1");
            }
            BrowserFamily::Safari => {
                emit("sec-fetch-dest", "document");
                emit("user-agent", self.user_agent.as_str());
                emit("accept", SAFARI_NAVIGATION_ACCEPT);
                emit("sec-fetch-site", "none");
                emit("sec-fetch-mode", "navigate");
                emit("accept-language", self.accept_language.as_str());
                emit("accept-encoding", SAFARI_ACCEPT_ENCODING);
            }
            BrowserFamily::Chrome
            | BrowserFamily::Edge
            | BrowserFamily::Opera
            | BrowserFamily::Other => {
                if let Some(ref ch_ua) = self.sec_ch_ua {
                    emit("sec-ch-ua", ch_ua.as_str());
                }
                if let Some(ref ch_mobile) = self.sec_ch_ua_mobile {
                    emit("sec-ch-ua-mobile", ch_mobile.as_str());
                }
                if let Some(ref ch_platform) = self.sec_ch_ua_platform {
                    emit("sec-ch-ua-platform", ch_platform.as_str());
                }
                emit("upgrade-insecure-requests", "1");
                emit("user-agent", self.user_agent.as_str());
                emit("accept", CHROME_NAVIGATION_ACCEPT);
                emit("sec-fetch-site", "none");
                emit("sec-fetch-mode", "navigate");
                emit("sec-fetch-user", "?1");
                emit("sec-fetch-dest", "document");
                emit("accept-encoding", CHROME_ACCEPT_ENCODING);
                emit("accept-language", self.accept_language.as_str());
            }
        }
    }

    /// Apply canonical browser navigation headers into a [`HeaderMap`] without
    /// duplicating existing caller headers (e.g. an explicit `Accept` override)
    /// and stripping `sec-ch-ua*` headers for non-Chromium families.
    pub fn apply_navigation_headers_to_map(&self, headers: &mut HeaderMap) {
        if !self.family.is_chromium() {
            headers.remove(HeaderName::from_static("sec-ch-ua"));
            headers.remove(HeaderName::from_static("sec-ch-ua-mobile"));
            headers.remove(HeaderName::from_static("sec-ch-ua-platform"));
        }
        self.apply_navigation_headers(|name, value| {
            let header_name = HeaderName::from_static(name);
            if !headers.contains_key(&header_name) {
                if let Ok(header_val) = HeaderValue::from_str(value) {
                    headers.insert(header_name, header_val);
                }
            }
        });
    }

    /// Apply canonical browser navigation headers to an [`HttpRequest`],
    /// removing case-insensitive duplicates of identity headers, preserving
    /// explicit caller `Accept` overrides, and stripping `sec-ch-ua*` for
    /// non-Chromium families.
    pub fn apply_navigation_headers_to_request(&self, request: &mut HttpRequest) {
        self.apply_to_headers(&mut request.headers);
        let mut has_accept = false;
        let mut has_accept_encoding = false;
        let mut has_upgrade = false;
        let mut has_fetch_site = false;
        let mut has_fetch_mode = false;
        let mut has_fetch_user = false;
        let mut has_fetch_dest = false;
        for key in request.headers.keys() {
            if key.eq_ignore_ascii_case("accept") {
                has_accept = true;
            } else if key.eq_ignore_ascii_case("accept-encoding") {
                has_accept_encoding = true;
            } else if key.eq_ignore_ascii_case("upgrade-insecure-requests") {
                has_upgrade = true;
            } else if key.eq_ignore_ascii_case("sec-fetch-site") {
                has_fetch_site = true;
            } else if key.eq_ignore_ascii_case("sec-fetch-mode") {
                has_fetch_mode = true;
            } else if key.eq_ignore_ascii_case("sec-fetch-user") {
                has_fetch_user = true;
            } else if key.eq_ignore_ascii_case("sec-fetch-dest") {
                has_fetch_dest = true;
            }
        }
        self.apply_navigation_headers(|name, value| {
            let should_insert = match name {
                "accept" => !has_accept,
                "accept-encoding" => !has_accept_encoding,
                "upgrade-insecure-requests" => !has_upgrade,
                "sec-fetch-site" => !has_fetch_site,
                "sec-fetch-mode" => !has_fetch_mode,
                "sec-fetch-user" => !has_fetch_user,
                "sec-fetch-dest" => !has_fetch_dest,
                _ => false, // Identity headers already applied above.
            };
            if should_insert {
                request.headers.insert(name.to_owned(), value.to_owned());
            }
        });
    }

    /// Return a zero-String-allocation view of this profile's coherent headers
    /// in canonical browser wire order.
    pub fn to_header_pairs(&self) -> Vec<(&'static str, &str)> {
        let mut pairs = Vec::with_capacity(5);
        if let Some(ref ch_ua) = self.sec_ch_ua {
            pairs.push(("Sec-CH-UA", ch_ua.as_str()));
        }
        if let Some(ref ch_mobile) = self.sec_ch_ua_mobile {
            pairs.push(("Sec-CH-UA-Mobile", ch_mobile.as_str()));
        }
        if let Some(ref ch_platform) = self.sec_ch_ua_platform {
            pairs.push(("Sec-CH-UA-Platform", ch_platform.as_str()));
        }
        pairs.push(("User-Agent", self.user_agent.as_str()));
        pairs.push(("Accept-Language", self.accept_language.as_str()));
        pairs
    }

    /// Apply this profile's coherent headers to a mutable header map, removing
    /// any case-insensitive duplicates and stripping `Sec-CH-UA*` headers for
    /// non-Chromium families.
    pub fn apply_to_headers(&self, headers: &mut BTreeMap<String, String>) {
        if !headers.is_empty() {
            headers.retain(|k, _| {
                !k.eq_ignore_ascii_case("user-agent")
                    && !k.eq_ignore_ascii_case("sec-ch-ua")
                    && !k.eq_ignore_ascii_case("sec-ch-ua-platform")
                    && !k.eq_ignore_ascii_case("sec-ch-ua-mobile")
                    && !k.eq_ignore_ascii_case("accept-language")
            });
        }
        if let Some(ref ch_ua) = self.sec_ch_ua {
            headers.insert("Sec-CH-UA".to_owned(), ch_ua.clone());
        }
        if let Some(ref ch_mobile) = self.sec_ch_ua_mobile {
            headers.insert("Sec-CH-UA-Mobile".to_owned(), ch_mobile.clone());
        }
        if let Some(ref ch_platform) = self.sec_ch_ua_platform {
            headers.insert("Sec-CH-UA-Platform".to_owned(), ch_platform.clone());
        }
        headers.insert("User-Agent".to_owned(), self.user_agent.clone());
        headers.insert("Accept-Language".to_owned(), self.accept_language.clone());
    }

    /// Apply this profile's coherent headers to an [`HttpRequest`].
    pub fn apply_to_request(&self, request: &mut HttpRequest) {
        self.apply_to_headers(&mut request.headers);
    }

    /// Zero-allocation pre-flight coherence check verifying that outgoing
    /// headers match both each other and this TLS impersonation profile
    /// (family, major version, platform, mobile class, and locale).
    pub fn check_headers_zero_alloc<'a, I>(&self, headers: I) -> Result<(), CoherenceMismatch>
    where
        I: IntoIterator<Item = (&'a str, &'a str)>,
    {
        let mut ua: Option<&str> = None;
        let mut sec_ch_ua: Option<&str> = None;
        let mut sec_ch_ua_platform: Option<&str> = None;
        let mut sec_ch_ua_mobile: Option<&str> = None;
        let mut accept_language: Option<&str> = None;

        for (k, v) in headers {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                continue;
            }
            match k.len() {
                9 if sec_ch_ua.is_none() && k.eq_ignore_ascii_case("sec-ch-ua") => {
                    sec_ch_ua = Some(trimmed);
                }
                10 if ua.is_none() && k.eq_ignore_ascii_case("user-agent") => {
                    ua = Some(trimmed);
                }
                15 if accept_language.is_none() && k.eq_ignore_ascii_case("accept-language") => {
                    accept_language = Some(trimmed);
                }
                16 if sec_ch_ua_mobile.is_none() && k.eq_ignore_ascii_case("sec-ch-ua-mobile") => {
                    sec_ch_ua_mobile = Some(trimmed);
                }
                18 if sec_ch_ua_platform.is_none()
                    && k.eq_ignore_ascii_case("sec-ch-ua-platform") =>
                {
                    sec_ch_ua_platform = Some(trimmed);
                }
                _ => {}
            }
        }

        // 1. Non-Chromium client-hint leak check.
        if !self.family.is_chromium()
            && (sec_ch_ua.is_some() || sec_ch_ua_platform.is_some() || sec_ch_ua_mobile.is_some())
        {
            return Err(CoherenceMismatch::SecChUaOnNonChromium);
        }

        // Fast path: when all present identity headers match this profile's own
        // strings verbatim, skip redundant UA/Sec-CH-UA/locale parsing completely.
        let ua_exact = ua.is_some_and(|v| v == self.user_agent);
        let ch_ua_exact = match (sec_ch_ua, self.sec_ch_ua.as_deref()) {
            (Some(v), Some(p)) => v == p,
            (None, _) => true,
            _ => false,
        };
        let ch_plat_exact = match (sec_ch_ua_platform, self.sec_ch_ua_platform.as_deref()) {
            (Some(v), Some(p)) => v == p,
            (None, _) => true,
            _ => false,
        };
        let ch_mob_exact = match (sec_ch_ua_mobile, self.sec_ch_ua_mobile.as_deref()) {
            (Some(v), Some(p)) => v == p,
            (None, _) => true,
            _ => false,
        };
        let lang_exact = accept_language.is_none_or(|v| v == self.accept_language);
        if ua_exact && ch_ua_exact && ch_plat_exact && ch_mob_exact && lang_exact {
            return Ok(());
        }

        // 2. Single-pass UA family / major / platform / mobile checks against TLS profile.
        let mut ua_platform_cached: Option<Option<&'static str>> = None;
        if let Some(ua_val) = ua {
            if !ua_exact {
                if let Some(ua_family) = BrowserFamily::from_user_agent(ua_val) {
                    if self.family != BrowserFamily::Other && ua_family != self.family {
                        return Err(CoherenceMismatch::TlsFamilyMismatch);
                    }
                }
                if let Some(expected_major) = self.major_version {
                    if let Some(ua_major) = extract_ua_major_for_family(ua_val, self.family) {
                        if ua_major != expected_major {
                            return Err(CoherenceMismatch::TlsVersionMismatch);
                        }
                    }
                }
                let ua_plat = infer_ua_platform(ua_val);
                ua_platform_cached = Some(ua_plat);
                if let Some(ua_platform) = ua_plat {
                    if !ua_platform.eq_ignore_ascii_case(&self.platform.platform) {
                        return Err(CoherenceMismatch::TlsPlatformMismatch);
                    }
                }
            }
        }

        // 3. TLS major version vs Sec-CH-UA brands (even when UA is omitted).
        if !ch_ua_exact {
            if let (Some(ch_ua), Some(expected_major)) = (sec_ch_ua, self.major_version) {
                if self.family.is_chromium() {
                    let mut matched = false;
                    let mut mismatched = false;
                    for_each_sec_ch_ua_brand(ch_ua, |brand, ver| {
                        let is_primary = match self.family {
                            BrowserFamily::Edge => brand.eq_ignore_ascii_case("Microsoft Edge"),
                            BrowserFamily::Opera => brand.eq_ignore_ascii_case("Opera"),
                            _ => {
                                brand.eq_ignore_ascii_case("Chromium")
                                    || brand.eq_ignore_ascii_case("Google Chrome")
                            }
                        };
                        if is_primary {
                            if parse_u32_ascii(major_part(ver)) == Some(expected_major) {
                                matched = true;
                            } else {
                                mismatched = true;
                            }
                        }
                    });
                    if mismatched || !matched {
                        return Err(CoherenceMismatch::TlsVersionMismatch);
                    }
                }
            }
        }

        if !ch_plat_exact {
            if let Some(ch_platform) = sec_ch_ua_platform {
                if !unquote_sf_string(ch_platform).eq_ignore_ascii_case(&self.platform.platform) {
                    return Err(CoherenceMismatch::TlsPlatformMismatch);
                }
            }
        }

        // 4. Full mutual header coherence check (zero-alloc).
        let _ = ua_platform_cached;
        check_extracted_headers_zero_alloc(
            ua,
            sec_ch_ua,
            sec_ch_ua_platform,
            sec_ch_ua_mobile,
            accept_language,
            if accept_language.is_some() {
                Some(self.platform.locale.as_str())
            } else {
                None
            },
            Some(self.platform.mobile),
        )
    }

    /// Zero-allocation pre-flight coherence check on an [`HttpRequest`].
    pub fn check_request_zero_alloc(&self, request: &HttpRequest) -> Result<(), CoherenceMismatch> {
        self.check_headers_zero_alloc(
            request
                .headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str())),
        )
    }

    /// Full structured coherence report validating an [`HttpRequest`] against
    /// both mutual header rules and this TLS profile.
    pub fn validate_request(&self, request: &HttpRequest) -> HeaderCoherenceReport {
        let has_accept_lang = request
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("accept-language"));
        let mut report = validate_request_coherence(
            request,
            has_accept_lang.then_some(self.platform.locale.as_str()),
            Some(self.platform.mobile),
        );
        if let Err(mismatch) = self.check_request_zero_alloc(request) {
            let code = mismatch.code();
            if !report.has_issue(code) {
                report.issues.push(HeaderCoherenceIssue {
                    code: code.to_owned(),
                    message: format!(
                        "request headers contradict bound TLS profile '{}' ({code})",
                        self.impersonate_profile
                    ),
                });
                report.ok = false;
            }
        }
        report
    }
}

/// Browser-earned cookie stored in [`SessionHandoffJar`] for replay on the fast
/// `wreq` HTTP tier.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandoffCookie {
    pub name: String,
    pub value: String,
    /// Normalized lowercase domain without leading dot (e.g. `"example.com"`).
    pub domain: String,
    /// True when the cookie applies to subdomains (`Domain=.example.com`),
    /// false for host-only cookies.
    pub include_subdomains: bool,
    /// Cookie path prefix (default `"/"`).
    pub path: String,
    /// Only transmit over `https://`.
    pub secure: bool,
    /// Tracked for browser/JS fidelity; still transmitted in HTTP `Cookie:` headers.
    pub http_only: bool,
    /// Optional expiry as Unix epoch seconds (`None` = session cookie, bounded by origin TTL).
    pub expires_unix_secs: Option<u64>,
}

impl HandoffCookie {
    /// Construct a host-only session cookie for `domain` with `path = "/"`.
    pub fn new(
        name: impl Into<String>,
        value: impl Into<String>,
        domain: impl Into<String>,
    ) -> Self {
        let raw_domain = domain.into();
        let trimmed = raw_domain.trim();
        let has_leading_dot = trimmed.starts_with('.');
        let normalized = normalize_cookie_domain(trimmed);
        Self {
            name: name.into(),
            value: value.into(),
            domain: normalized,
            include_subdomains: has_leading_dot,
            path: "/".to_owned(),
            secure: false,
            http_only: false,
            expires_unix_secs: None,
        }
    }

    pub fn with_subdomains(mut self, include_subdomains: bool) -> Self {
        self.include_subdomains = include_subdomains;
        self
    }

    pub fn with_path(mut self, path: impl Into<String>) -> Self {
        let raw = path.into();
        self.path = if raw.starts_with('/') {
            raw
        } else {
            "/".to_owned()
        };
        self
    }

    pub fn with_secure(mut self, secure: bool) -> Self {
        self.secure = secure;
        self
    }

    pub fn with_http_only(mut self, http_only: bool) -> Self {
        self.http_only = http_only;
        self
    }

    pub fn with_expires_unix_secs(mut self, expires_unix_secs: u64) -> Self {
        self.expires_unix_secs = Some(expires_unix_secs);
        self
    }

    pub fn with_max_age(mut self, max_age: Duration) -> Self {
        let now = current_unix_secs();
        self.expires_unix_secs = Some(now.saturating_add(max_age.as_secs()));
        self
    }

    /// Parse an HTTP `Set-Cookie` header value scoped to `request_url`.
    pub fn parse_set_cookie(header: &str, request_url: &Url) -> Option<Self> {
        Self::parse_set_cookie_at(header, request_url, current_unix_secs())
    }

    /// Parse an HTTP `Set-Cookie` header value using an explicit `now_unix_secs` clock.
    pub fn parse_set_cookie_at(
        header: &str,
        request_url: &Url,
        now_unix_secs: u64,
    ) -> Option<Self> {
        let mut parts = header.split(';');
        let pair = parts.next()?.trim();
        let (name_raw, value_raw) = pair.split_once('=')?;
        let name = name_raw.trim();
        if name.is_empty() {
            return None;
        }
        let value = value_raw.trim();
        let req_host = normalize_cookie_domain(request_url.host_str()?);
        if req_host.is_empty() {
            return None;
        }

        let mut domain = req_host.clone();
        let mut include_subdomains = false;
        let mut path = default_cookie_path(request_url.path()).to_owned();
        let mut secure = false;
        let mut http_only = false;
        let mut expires_unix_secs = None;
        let mut has_max_age = false;

        for attr in parts {
            let trimmed = attr.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("secure") {
                secure = true;
            } else if trimmed.eq_ignore_ascii_case("httponly") {
                http_only = true;
            } else if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim();
                let val = v.trim();
                if key.eq_ignore_ascii_case("domain") {
                    let dom = normalize_cookie_domain(val);
                    if !dom.is_empty() && host_matches_domain_suffix(&req_host, &dom) {
                        domain = dom;
                        include_subdomains = true;
                    }
                } else if key.eq_ignore_ascii_case("path") {
                    if val.starts_with('/') {
                        path = val.to_owned();
                    }
                } else if key.eq_ignore_ascii_case("max-age") {
                    if let Ok(secs) = val.parse::<i64>() {
                        has_max_age = true;
                        expires_unix_secs = Some(if secs <= 0 {
                            0
                        } else {
                            now_unix_secs.saturating_add(secs as u64)
                        });
                    }
                } else if key.eq_ignore_ascii_case("expires") && !has_max_age {
                    if let Some(ts) = parse_http_date_unix_secs(val) {
                        expires_unix_secs = Some(ts);
                    }
                }
            }
        }

        Some(Self {
            name: name.to_owned(),
            value: value.to_owned(),
            domain,
            include_subdomains,
            path,
            secure,
            http_only,
            expires_unix_secs,
        })
    }

    /// Whether this cookie has expired as of `now_unix_secs`.
    #[inline]
    pub fn is_expired(&self, now_unix_secs: u64) -> bool {
        self.expires_unix_secs
            .is_some_and(|exp| now_unix_secs >= exp)
    }

    /// Zero-allocation RFC 6265 match check against a request's scheme, host,
    /// path, and current Unix timestamp.
    #[inline]
    pub fn matches_request(
        &self,
        https: bool,
        host: &str,
        req_path: &str,
        now_unix_secs: u64,
    ) -> bool {
        if self.is_expired(now_unix_secs) {
            return false;
        }
        if self.secure && !https {
            return false;
        }
        let domain_ok = if self.include_subdomains {
            host_matches_domain_suffix(host, &self.domain)
        } else {
            host.eq_ignore_ascii_case(&self.domain)
        };
        if !domain_ok {
            return false;
        }
        path_matches_cookie_path(req_path, &self.path)
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct OriginKey {
    https: bool,
    host: String,
    port: u16,
}

trait OriginLookup {
    fn key_parts(&self) -> (bool, &str, u16);
}

impl OriginLookup for OriginKey {
    #[inline]
    fn key_parts(&self) -> (bool, &str, u16) {
        (self.https, self.host.as_str(), self.port)
    }
}

struct OriginKeyRef<'a> {
    https: bool,
    host: &'a str,
    port: u16,
}

impl OriginLookup for OriginKeyRef<'_> {
    #[inline]
    fn key_parts(&self) -> (bool, &str, u16) {
        (self.https, self.host, self.port)
    }
}

impl PartialEq for dyn OriginLookup + '_ {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        let (a_https, a_host, a_port) = self.key_parts();
        let (b_https, b_host, b_port) = other.key_parts();
        a_https == b_https && a_port == b_port && a_host.eq_ignore_ascii_case(b_host)
    }
}

impl Eq for dyn OriginLookup + '_ {}

impl Hash for dyn OriginLookup + '_ {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (https, host, port) = self.key_parts();
        https.hash(state);
        port.hash(state);
        if host.bytes().all(|b| !b.is_ascii_uppercase()) {
            state.write(host.as_bytes());
        } else {
            for b in host.bytes() {
                state.write_u8(b.to_ascii_lowercase());
            }
        }
        state.write_u8(0xff);
    }
}

impl Hash for OriginKey {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        (self as &dyn OriginLookup).hash(state);
    }
}

impl<'a> Borrow<dyn OriginLookup + 'a> for OriginKey {
    #[inline]
    fn borrow(&self) -> &(dyn OriginLookup + 'a) {
        self
    }
}

struct OriginEntry {
    profile: CoherentFingerprintProfile,
    /// Cookies pre-sorted by descending `path.len()` (RFC 6265 §5.4).
    cookies: Vec<HandoffCookie>,
    stored_at: Instant,
    ttl: Duration,
    seq: u64,
    /// True when every cookie in `cookies` has `cookie.domain == key.host`,
    /// allowing exact-origin lookups to skip per-cookie domain checks.
    all_cookies_match_key_host: bool,
}

impl OriginEntry {
    #[inline]
    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.stored_at) >= self.ttl
    }

    #[inline]
    fn remaining_ttl(&self, now: Instant) -> Duration {
        self.ttl
            .saturating_sub(now.saturating_duration_since(self.stored_at))
    }

    #[inline]
    fn has_subdomain_cookies(&self) -> bool {
        self.cookies.iter().any(|c| c.include_subdomains)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedOriginEntry {
    https: bool,
    host: String,
    port: u16,
    profile: CoherentFingerprintProfile,
    cookies: Vec<HandoffCookie>,
    expires_at_unix_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedSessionHandoffJar {
    schema_version: u32,
    max_origins: usize,
    max_cookies_per_origin: usize,
    default_ttl_secs: u64,
    origins: Vec<PersistedOriginEntry>,
}

struct JarInner {
    origins: HashMap<OriginKey, OriginEntry>,
    max_origins: usize,
    max_cookies_per_origin: usize,
    default_ttl: Duration,
    next_seq: u64,
    /// Bit `k` (`1 <= k < 32`) is set iff at least one entry in `origins` whose
    /// host has `k` dots contains an `include_subdomains` cookie. Enables an
    /// O(1) skip of ancestor-domain HashMap probes on the hot lookup path.
    subdomain_dot_mask: u32,
}

#[inline]
fn count_dots(host: &str) -> usize {
    host.bytes().filter(|&b| b == b'.').count()
}

#[inline]
fn host_dot_bit(host: &str) -> u32 {
    let dots = count_dots(host);
    if (1..32).contains(&dots) {
        1u32 << dots
    } else {
        0
    }
}

fn recompute_subdomain_dot_mask(origins: &HashMap<OriginKey, OriginEntry>) -> u32 {
    let mut mask = 0u32;
    for (key, entry) in origins {
        if entry.has_subdomain_cookies() {
            mask |= host_dot_bit(&key.host);
        }
    }
    mask
}

/// Lightweight, bounded, zero-allocation-lookup session jar binding
/// browser-earned cookies and a [`CoherentFingerprintProfile`] per origin.
///
/// Once Native Chrome clears a WAF/Cloudflare gate on page 1, storing its
/// cookies and profile here allows pages 2..N on the same origin to replay
/// directly on the fast `wreq` HTTP tier with identical fingerprint + cookies.
#[derive(Clone)]
pub struct SessionHandoffJar {
    inner: Arc<RwLock<JarInner>>,
}

impl Default for SessionHandoffJar {
    fn default() -> Self {
        Self::new(256, 64, Duration::from_secs(1800))
    }
}

impl fmt::Debug for SessionHandoffJar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.len();
        f.debug_struct("SessionHandoffJar")
            .field("active_entries", &count)
            .finish()
    }
}

impl SessionHandoffJar {
    /// Create a bounded `SessionHandoffJar`.
    pub fn new(max_origins: usize, max_cookies_per_origin: usize, default_ttl: Duration) -> Self {
        Self {
            inner: Arc::new(RwLock::new(JarInner {
                origins: HashMap::new(),
                max_origins: max_origins.max(1),
                max_cookies_per_origin: max_cookies_per_origin.max(1),
                default_ttl,
                next_seq: 0,
                subdomain_dot_mask: 0,
            })),
        }
    }

    /// Store (or refresh) a browser-earned session for `origin_url`.
    pub fn store_session(
        &self,
        origin_url: &str,
        profile: CoherentFingerprintProfile,
        cookies: Vec<HandoffCookie>,
        ttl: Option<Duration>,
    ) -> Result<(), HttpError> {
        self.store_session_at(origin_url, profile, cookies, ttl, Instant::now())
    }

    /// Store (or refresh) a browser-earned session using an explicit `Instant` clock.
    pub fn store_session_at(
        &self,
        origin_url: &str,
        profile: CoherentFingerprintProfile,
        cookies: Vec<HandoffCookie>,
        ttl: Option<Duration>,
        now: Instant,
    ) -> Result<(), HttpError> {
        let parsed = Url::parse(origin_url)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid handoff origin URL"))?;
        let key = origin_key_from_url(&parsed)?;

        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let effective_ttl = ttl.unwrap_or(inner.default_ttl);
        let max_cookies = inner.max_cookies_per_origin;

        // Partition & deduplicate cookies:
        // - Host-scoped cookies (and cookies whose domain equals `key.host`) stay
        //   under `key`.
        // - Subdomain-wide cookies whose domain is a parent of `key.host` (e.g.
        //   `Domain=.shop.test` earned on `www.shop.test`) are stored under the
        //   parent `OriginKey` so sibling subdomains (`api.shop.test`) find them
        //   via zero-alloc ancestor lookup without duplicating them on `www.shop.test`.
        let mut exact_cookies: Vec<HandoffCookie> =
            Vec::with_capacity(cookies.len().min(max_cookies));
        let mut parent_buckets: BTreeMap<String, Vec<HandoffCookie>> = BTreeMap::new();

        for mut cookie in cookies {
            cookie.domain = normalize_cookie_domain(&cookie.domain);
            if cookie.domain.is_empty() {
                cookie.domain = key.host.clone();
            }
            if !host_matches_domain_suffix(&key.host, &cookie.domain) {
                continue;
            }
            if !cookie.path.starts_with('/') {
                cookie.path = "/".to_owned();
            }
            if cookie.include_subdomains
                && !cookie.domain.eq_ignore_ascii_case(&key.host)
                && cookie.domain.contains('.')
            {
                let bucket = parent_buckets.entry(cookie.domain.clone()).or_default();
                upsert_bounded_cookie(bucket, cookie, max_cookies);
            } else {
                upsert_bounded_cookie(&mut exact_cookies, cookie, max_cookies);
            }
        }

        // Pre-sort longest-path-first (RFC 6265 §5.4) so single-origin lookups
        // format directly into `out` without per-request sorting.
        exact_cookies.sort_by_key(|a| std::cmp::Reverse(a.path.len()));

        // Insert exact origin entry.
        insert_origin_entry(
            &mut inner,
            key.clone(),
            profile.clone(),
            exact_cookies,
            now,
            effective_ttl,
        );

        // Merge parent-domain subdomain cookies under their ancestor OriginKey.
        for (parent_host, mut parent_cookies) in parent_buckets {
            let parent_key = OriginKey {
                https: key.https,
                host: parent_host,
                port: key.port,
            };
            if let Some(existing) = inner.origins.get_mut(&parent_key) {
                if existing.is_expired(now) {
                    existing.cookies.clear();
                }
                existing.profile = profile.clone();
                existing.stored_at = now;
                existing.ttl = effective_ttl;
                for c in parent_cookies {
                    upsert_bounded_cookie(&mut existing.cookies, c, max_cookies);
                }
                existing
                    .cookies
                    .sort_by_key(|a| std::cmp::Reverse(a.path.len()));
                existing.all_cookies_match_key_host = existing
                    .cookies
                    .iter()
                    .all(|c| c.domain.eq_ignore_ascii_case(&parent_key.host));
                if existing.has_subdomain_cookies() {
                    inner.subdomain_dot_mask |= host_dot_bit(&parent_key.host);
                }
            } else {
                parent_cookies.sort_by_key(|a| std::cmp::Reverse(a.path.len()));
                insert_origin_entry(
                    &mut inner,
                    parent_key,
                    profile.clone(),
                    parent_cookies,
                    now,
                    effective_ttl,
                );
            }
        }
        Ok(())
    }

    /// Ingest browser-earned cookies (e.g. exported from Native Chrome / CDP
    /// after clearing a WAF challenge) for `origin_url` into this handoff jar
    /// for seamless replay on the fast `wreq` HTTP tier.
    ///
    /// Defaults `profile` to [`CoherentFingerprintProfile::chrome_default`]
    /// when `None`, filters out empty names, already-expired cookies, and
    /// cross-domain cookies that do not match `origin_url`, and returns the
    /// number of accepted cookies stored.
    pub fn ingest_browser_cookies<I>(
        &self,
        origin_url: &str,
        profile: Option<CoherentFingerprintProfile>,
        cookies: I,
        ttl: Option<Duration>,
    ) -> Result<usize, HttpError>
    where
        I: IntoIterator<Item = HandoffCookie>,
    {
        self.ingest_browser_cookies_at(
            origin_url,
            profile,
            cookies,
            ttl,
            Instant::now(),
            current_unix_secs(),
        )
    }

    /// Deterministic-clock version of [`Self::ingest_browser_cookies`].
    pub fn ingest_browser_cookies_at<I>(
        &self,
        origin_url: &str,
        profile: Option<CoherentFingerprintProfile>,
        cookies: I,
        ttl: Option<Duration>,
        now: Instant,
        now_unix_secs: u64,
    ) -> Result<usize, HttpError>
    where
        I: IntoIterator<Item = HandoffCookie>,
    {
        let parsed = Url::parse(origin_url)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid handoff origin URL"))?;
        let key = origin_key_from_url(&parsed)?;

        let iter = cookies.into_iter();
        let (lower, _) = iter.size_hint();
        let mut accepted = Vec::with_capacity(lower);
        for mut cookie in iter {
            let name_trimmed = cookie.name.trim();
            if name_trimmed.is_empty() || cookie.is_expired(now_unix_secs) {
                continue;
            }
            if name_trimmed.len() != cookie.name.len() {
                cookie.name = name_trimmed.to_owned();
            }
            let raw_dom = cookie.domain.trim();
            if raw_dom.starts_with('.') {
                cookie.include_subdomains = true;
            }
            let norm_dom = normalize_cookie_domain(raw_dom);
            cookie.domain = if norm_dom.is_empty() {
                key.host.clone()
            } else {
                norm_dom
            };
            if !host_matches_domain_suffix(&key.host, &cookie.domain) {
                continue;
            }
            if !cookie.path.starts_with('/') {
                cookie.path = "/".to_owned();
            }
            accepted.push(cookie);
        }

        let count = accepted.len();
        let resolved_profile = profile.unwrap_or_else(CoherentFingerprintProfile::chrome_default);
        self.store_session_at(origin_url, resolved_profile, accepted, ttl, now)?;
        Ok(count)
    }

    /// Parse `Set-Cookie` headers from a response for `origin_url` and store
    /// them alongside `profile`. Returns the number of parsed cookies stored.
    pub fn store_from_response(
        &self,
        origin_url: &str,
        profile: CoherentFingerprintProfile,
        response_headers: &[(String, String)],
        ttl: Option<Duration>,
    ) -> Result<usize, HttpError> {
        let parsed = Url::parse(origin_url)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid handoff origin URL"))?;
        let now_unix = current_unix_secs();
        let cookies: Vec<HandoffCookie> = response_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .filter_map(|(_, v)| HandoffCookie::parse_set_cookie_at(v, &parsed, now_unix))
            .collect();
        let count = cookies.len();
        self.store_session(origin_url, profile, cookies, ttl)?;
        Ok(count)
    }

    /// Zero-allocation check for whether an active (non-expired) handoff
    /// session exists for `url` (exact origin or matching parent domain with
    /// subdomain cookies).
    pub fn has_active_session(&self, url: &Url) -> bool {
        self.has_active_session_at(url, Instant::now())
    }

    /// Deterministic-clock version of [`Self::has_active_session`] (zero-alloc).
    pub fn has_active_session_at(&self, url: &Url, now: Instant) -> bool {
        let Some((https, host, port)) = origin_parts_from_url(url) else {
            return false;
        };
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        lookup_entry_zero_alloc(&inner, https, host, port, now).is_some()
    }

    /// Zero-allocation read-lock inspection of the active session matching `url`.
    pub fn with_handoff<R>(
        &self,
        url: &Url,
        now: Instant,
        f: impl FnOnce(&CoherentFingerprintProfile, &[HandoffCookie]) -> R,
    ) -> Option<R> {
        let (https, host, port) = origin_parts_from_url(url)?;
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = lookup_entry_zero_alloc(&inner, https, host, port, now)?;
        Some(f(&entry.profile, &entry.cookies))
    }

    /// Clone the active [`CoherentFingerprintProfile`] bound to `url`, if any.
    pub fn lookup_profile(&self, url: &Url) -> Option<CoherentFingerprintProfile> {
        self.with_handoff(url, Instant::now(), |profile, _| profile.clone())
    }

    /// Format all matching, non-expired cookies for `url` into `out` as an
    /// RFC 6265 `Cookie` header value (`name=value; name2=value2`), returning
    /// the number of cookies written.
    ///
    /// **Zero heap allocations** when `out` already has sufficient capacity
    /// and at most 64 cookies match.
    pub fn format_cookie_header_into(
        &self,
        url: &Url,
        now: Instant,
        now_unix_secs: u64,
        out: &mut String,
    ) -> usize {
        out.clear();
        let Some((https, host, port)) = origin_parts_from_url(url) else {
            return 0;
        };
        let req_path = url.path();
        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        format_cookie_header_inner(&inner, https, host, port, req_path, now, now_unix_secs, out)
    }

    /// Format matching cookies for `url` into a newly allocated `String`, or
    /// `None` if no active cookies match.
    pub fn format_cookie_header(&self, url: &Url) -> Option<String> {
        let mut out = String::new();
        let count =
            self.format_cookie_header_into(url, Instant::now(), current_unix_secs(), &mut out);
        (count > 0).then_some(out)
    }

    /// Apply any active handoff session (bound [`CoherentFingerprintProfile`] +
    /// matching `Cookie` header) to `request`. Returns `Ok(true)` if a handoff
    /// session was applied, or `Ok(false)` if no active session matched.
    pub fn apply_to_request(&self, request: &mut HttpRequest) -> Result<bool, HttpError> {
        self.apply_to_request_at(request, Instant::now(), current_unix_secs())
    }

    /// Deterministic-clock version of [`Self::apply_to_request`].
    pub fn apply_to_request_at(
        &self,
        request: &mut HttpRequest,
        now: Instant,
        now_unix_secs: u64,
    ) -> Result<bool, HttpError> {
        let parsed = Url::parse(&request.url)
            .map_err(|_| HttpError::new(ErrorKind::InvalidRequest, "invalid request URL"))?;
        self.apply_to_request_with_url(request, &parsed, now, now_unix_secs)
    }

    /// Single-lock fast path applying any active handoff session for a
    /// pre-parsed [`Url`] without cloning [`CoherentFingerprintProfile`] or
    /// re-parsing the request URL.
    pub fn apply_to_request_with_url(
        &self,
        request: &mut HttpRequest,
        parsed: &Url,
        now: Instant,
        now_unix_secs: u64,
    ) -> Result<bool, HttpError> {
        let Some((https, host, port)) = origin_parts_from_url(parsed) else {
            return Ok(false);
        };
        let req_path = parsed.path();

        let inner = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = lookup_entry_zero_alloc(&inner, https, host, port, now) else {
            return Ok(false);
        };

        entry.profile.apply_to_request(request);

        let mut cookie_buf = String::new();
        let count = format_cookie_header_inner(
            &inner,
            https,
            host,
            port,
            req_path,
            now,
            now_unix_secs,
            &mut cookie_buf,
        );
        if count > 0 {
            let existing_key = request
                .headers
                .keys()
                .find(|k| k.eq_ignore_ascii_case("cookie"))
                .cloned();
            if let Some(key) = existing_key {
                if let Some(existing_val) = request.headers.get(&key) {
                    let existing_trimmed = existing_val.trim();
                    if !existing_trimmed.is_empty() {
                        cookie_buf.push_str("; ");
                        cookie_buf.push_str(existing_trimmed);
                    }
                }
                request.headers.remove(&key);
            }
            request.headers.insert("Cookie".to_owned(), cookie_buf);
        }

        if let Err(mismatch) = entry.profile.check_request_zero_alloc(request) {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "session handoff headers failed coherence check: {}",
                    mismatch.code()
                ),
            ));
        }

        Ok(true)
    }

    /// Remove any stored session for `origin_url`.
    pub fn invalidate_origin(&self, origin_url: &str) -> bool {
        let Ok(parsed) = Url::parse(origin_url) else {
            return false;
        };
        let Some((https, host, port)) = origin_parts_from_url(&parsed) else {
            return false;
        };
        let lookup = OriginKeyRef { https, host, port };
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = inner.origins.remove(&lookup as &dyn OriginLookup).is_some();
        if removed {
            inner.subdomain_dot_mask = recompute_subdomain_dot_mask(&inner.origins);
        }
        removed
    }

    /// Purge expired origin sessions and expired cookies, returning the number
    /// of origin entries removed.
    pub fn purge_expired(&self) -> usize {
        self.purge_expired_at(Instant::now(), current_unix_secs())
    }

    /// Deterministic-clock version of [`Self::purge_expired`].
    pub fn purge_expired_at(&self, now: Instant, now_unix_secs: u64) -> usize {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let before = inner.origins.len();
        inner.origins.retain(|_, entry| {
            if entry.is_expired(now) {
                return false;
            }
            entry.cookies.retain(|c| !c.is_expired(now_unix_secs));
            true
        });
        inner.subdomain_dot_mask = recompute_subdomain_dot_mask(&inner.origins);
        before - inner.origins.len()
    }

    /// Number of currently stored origin entries (including not-yet-purged expired ones).
    pub fn len(&self) -> usize {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .origins
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        let mut inner = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.origins.clear();
        inner.subdomain_dot_mask = 0;
    }

    /// Persist all non-expired sessions in this jar atomically to `path` with
    /// owner-only (`0600` on Unix) permissions, refusing symlinks.
    ///
    /// Designed for Human-in-the-Loop (HITL) session handoff so a user who
    /// legitimately completes verification or login in their own headed browser
    /// can reuse that authorized session across CLI invocations.
    ///
    /// Returns the number of active origins written.
    pub fn save_to_path(&self, path: &Path) -> Result<usize, HttpError> {
        self.save_to_path_at(path, Instant::now(), current_unix_secs())
    }

    /// Deterministic-clock version of [`Self::save_to_path`].
    pub fn save_to_path_at(
        &self,
        path: &Path,
        now: Instant,
        now_unix_secs: u64,
    ) -> Result<usize, HttpError> {
        let payload = {
            let inner = self
                .inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut origins = Vec::with_capacity(inner.origins.len());
            for (key, entry) in &inner.origins {
                let remaining = entry.remaining_ttl(now);
                if remaining.is_zero() {
                    continue;
                }
                let active_cookies: Vec<HandoffCookie> = entry
                    .cookies
                    .iter()
                    .filter(|c| !c.is_expired(now_unix_secs))
                    .cloned()
                    .collect();
                if active_cookies.is_empty() {
                    continue;
                }
                let remaining_secs = remaining.as_secs().max(1);
                origins.push(PersistedOriginEntry {
                    https: key.https,
                    host: key.host.clone(),
                    port: key.port,
                    profile: entry.profile.clone(),
                    cookies: active_cookies,
                    expires_at_unix_secs: now_unix_secs.saturating_add(remaining_secs),
                });
            }
            PersistedSessionHandoffJar {
                schema_version: SESSION_HANDOFF_JAR_SCHEMA_VERSION,
                max_origins: inner.max_origins,
                max_cookies_per_origin: inner.max_cookies_per_origin,
                default_ttl_secs: inner.default_ttl.as_secs(),
                origins,
            }
        };

        let persisted_count = payload.origins.len();
        let bytes = serde_json::to_vec(&payload).map_err(|err| {
            HttpError::new(
                ErrorKind::InvalidRequest,
                format!("serializing session handoff jar: {err}"),
            )
        })?;
        write_private_atomic(path, &bytes)?;
        Ok(persisted_count)
    }

    /// Load a previously persisted [`SessionHandoffJar`] from `path`, refusing
    /// symlinks, pruning TTL-expired origins and expired cookies, and enforcing
    /// domain-scoped cookie matching.
    pub fn load_from_path(path: &Path) -> Result<Self, HttpError> {
        Self::load_from_path_at(path, Instant::now(), current_unix_secs())
    }

    /// Deterministic-clock version of [`Self::load_from_path`].
    pub fn load_from_path_at(
        path: &Path,
        now: Instant,
        now_unix_secs: u64,
    ) -> Result<Self, HttpError> {
        let bytes = read_private_no_follow(path, MAX_PERSISTED_JAR_BYTES)?;
        let persisted: PersistedSessionHandoffJar =
            serde_json::from_slice(&bytes).map_err(|err| {
                HttpError::new(
                    ErrorKind::InvalidRequest,
                    format!("parsing session handoff jar {}: {err}", path.display()),
                )
            })?;
        if persisted.schema_version != SESSION_HANDOFF_JAR_SCHEMA_VERSION {
            return Err(HttpError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "unsupported session handoff jar schema version {} (expected {})",
                    persisted.schema_version, SESSION_HANDOFF_JAR_SCHEMA_VERSION
                ),
            ));
        }

        let max_origins = persisted.max_origins.max(1);
        let max_cookies = persisted.max_cookies_per_origin.max(1);
        let default_ttl = Duration::from_secs(persisted.default_ttl_secs.max(1));
        let jar = Self::new(max_origins, max_cookies, default_ttl);

        {
            let mut inner = jar
                .inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for origin in persisted.origins {
                if origin.expires_at_unix_secs <= now_unix_secs {
                    continue;
                }
                let host = normalize_cookie_domain(&origin.host);
                if host.is_empty() {
                    continue;
                }
                let remaining_ttl =
                    Duration::from_secs(origin.expires_at_unix_secs - now_unix_secs);
                let mut valid_cookies = Vec::with_capacity(origin.cookies.len().min(max_cookies));
                for mut cookie in origin.cookies {
                    let trimmed_name = cookie.name.trim();
                    if trimmed_name.is_empty() || cookie.is_expired(now_unix_secs) {
                        continue;
                    }
                    if trimmed_name.len() != cookie.name.len() {
                        cookie.name = trimmed_name.to_owned();
                    }
                    cookie.domain = normalize_cookie_domain(&cookie.domain);
                    if cookie.domain.is_empty() {
                        cookie.domain = host.clone();
                    }
                    if !host_matches_domain_suffix(&host, &cookie.domain) {
                        continue;
                    }
                    if !cookie.path.starts_with('/') {
                        cookie.path = "/".to_owned();
                    }
                    upsert_bounded_cookie(&mut valid_cookies, cookie, max_cookies);
                }
                if valid_cookies.is_empty() {
                    continue;
                }
                valid_cookies.sort_by_key(|a| std::cmp::Reverse(a.path.len()));
                let key = OriginKey {
                    https: origin.https,
                    host,
                    port: origin.port,
                };
                insert_origin_entry(
                    &mut inner,
                    key,
                    origin.profile,
                    valid_cookies,
                    now,
                    remaining_ttl,
                );
            }
        }

        Ok(jar)
    }

    /// Load a persisted jar from `path` if present, or return [`Self::default`]
    /// when `path` does not exist.
    pub fn load_or_default(path: &Path) -> Result<Self, HttpError> {
        match std::fs::symlink_metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            _ => Self::load_from_path(path),
        }
    }
}

#[cfg(unix)]
fn o_nofollow() -> i32 {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        0o400000
    } else {
        0x0100
    }
}

fn refuse_symlink(path: &Path) -> Result<(), HttpError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(HttpError::new(
            ErrorKind::InvalidRequest,
            format!("refusing symlink session handoff jar {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(HttpError::new(
            ErrorKind::Transport,
            format!("inspecting {}: {err}", path.display()),
        )),
    }
}

fn ensure_private_parent(path: &Path) -> Result<(), HttpError> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            let existed = parent.exists();
            std::fs::create_dir_all(parent).map_err(|err| {
                HttpError::new(
                    ErrorKind::Transport,
                    format!("creating directory {}: {err}", parent.display()),
                )
            })?;
            #[cfg(unix)]
            if !existed {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn temporary_sibling(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    path.with_file_name(name)
}

fn write_private_atomic(path: &Path, contents: &[u8]) -> Result<(), HttpError> {
    refuse_symlink(path)?;
    ensure_private_parent(path)?;
    let temporary = temporary_sibling(path);
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
            options.custom_flags(o_nofollow());
        }
        let mut file = options.open(&temporary).map_err(|err| {
            HttpError::new(
                ErrorKind::Transport,
                format!("creating {}: {err}", temporary.display()),
            )
        })?;
        file.write_all(contents)
            .and_then(|()| file.sync_all())
            .map_err(|err| {
                HttpError::new(
                    ErrorKind::Transport,
                    format!("writing {}: {err}", temporary.display()),
                )
            })?;
        refuse_symlink(path)?;
        std::fs::rename(&temporary, path).map_err(|err| {
            HttpError::new(
                ErrorKind::Transport,
                format!("replacing {}: {err}", path.display()),
            )
        })
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn read_private_no_follow(path: &Path, max_bytes: u64) -> Result<Vec<u8>, HttpError> {
    refuse_symlink(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(o_nofollow());
    }
    let file = options.open(path).map_err(|err| {
        HttpError::new(
            ErrorKind::Transport,
            format!("opening {}: {err}", path.display()),
        )
    })?;
    let meta = file.metadata().map_err(|err| {
        HttpError::new(
            ErrorKind::Transport,
            format!("inspecting {}: {err}", path.display()),
        )
    })?;
    if !meta.is_file() {
        return Err(HttpError::new(
            ErrorKind::InvalidRequest,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut buf = Vec::with_capacity((meta.len().min(max_bytes)) as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|err| {
            HttpError::new(
                ErrorKind::Transport,
                format!("reading {}: {err}", path.display()),
            )
        })?;
    if buf.len() as u64 > max_bytes {
        return Err(HttpError::new(
            ErrorKind::BodyTooLarge,
            format!(
                "{} exceeds maximum size of {max_bytes} bytes",
                path.display()
            ),
        ));
    }
    Ok(buf)
}

#[inline]
fn origin_parts_from_url(url: &Url) -> Option<(bool, &str, u16)> {
    let https = match url.scheme() {
        "https" => true,
        "http" => false,
        _ => return None,
    };
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    Some((https, host, port))
}

fn origin_key_from_url(url: &Url) -> Result<OriginKey, HttpError> {
    let (https, host, port) = origin_parts_from_url(url).ok_or_else(|| {
        HttpError::new(
            ErrorKind::InvalidRequest,
            "handoff origin must be an http or https URL with a host",
        )
    })?;
    Ok(OriginKey {
        https,
        host: normalize_cookie_domain(host),
        port,
    })
}

fn upsert_bounded_cookie(
    bucket: &mut Vec<HandoffCookie>,
    cookie: HandoffCookie,
    max_cookies: usize,
) {
    if let Some(existing) = bucket.iter_mut().find(|c| {
        c.name == cookie.name
            && c.domain.eq_ignore_ascii_case(&cookie.domain)
            && c.path == cookie.path
    }) {
        *existing = cookie;
    } else {
        if bucket.len() >= max_cookies {
            bucket.remove(0);
        }
        bucket.push(cookie);
    }
}

fn insert_origin_entry(
    inner: &mut JarInner,
    key: OriginKey,
    profile: CoherentFingerprintProfile,
    cookies: Vec<HandoffCookie>,
    now: Instant,
    ttl: Duration,
) {
    let mut evicted = false;
    if !inner.origins.contains_key(&key) && inner.origins.len() >= inner.max_origins {
        let before = inner.origins.len();
        inner.origins.retain(|_, entry| !entry.is_expired(now));
        if inner.origins.len() != before {
            evicted = true;
        }
        while inner.origins.len() >= inner.max_origins {
            if let Some(oldest_key) = inner
                .origins
                .iter()
                .min_by_key(|(_, entry)| entry.seq)
                .map(|(k, _)| k.clone())
            {
                inner.origins.remove(&oldest_key);
                evicted = true;
            } else {
                break;
            }
        }
    }
    let has_sub = cookies.iter().any(|c| c.include_subdomains);
    let all_cookies_match_key_host = cookies
        .iter()
        .all(|c| c.domain.eq_ignore_ascii_case(&key.host));
    let bit = if has_sub { host_dot_bit(&key.host) } else { 0 };
    inner.next_seq = inner.next_seq.wrapping_add(1);
    let seq = inner.next_seq;
    let replaced = inner.origins.insert(
        key,
        OriginEntry {
            profile,
            cookies,
            stored_at: now,
            ttl,
            seq,
            all_cookies_match_key_host,
        },
    );
    if evicted || (replaced.is_some() && !has_sub) {
        inner.subdomain_dot_mask = recompute_subdomain_dot_mask(&inner.origins);
    } else if bit != 0 {
        inner.subdomain_dot_mask |= bit;
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn format_cookie_header_inner(
    inner: &JarInner,
    https: bool,
    host: &str,
    port: u16,
    req_path: &str,
    now: Instant,
    now_unix_secs: u64,
    out: &mut String,
) -> usize {
    // Fast path: when no subdomain cookies exist anywhere in the jar, skip
    // `count_dots(host)` entirely and probe only the exact origin key.
    if inner.subdomain_dot_mask == 0 {
        let exact = OriginKeyRef { https, host, port };
        let Some(entry) = inner.origins.get(&exact as &dyn OriginLookup) else {
            return 0;
        };
        if entry.is_expired(now) || entry.cookies.is_empty() {
            return 0;
        }
        return write_sorted_entry_cookies(
            entry,
            https,
            host,
            req_path,
            now_unix_secs,
            entry.all_cookies_match_key_host,
            out,
        );
    }

    let host_dots = count_dots(host);
    let ancestor_mask = if host_dots >= 2 {
        ((1u32 << host_dots.min(31)) - 1) & !1u32
    } else {
        0
    };
    let may_have_ancestor = (inner.subdomain_dot_mask & ancestor_mask) != 0;

    // Fast path: no ancestor domain in the jar can possibly match `host`.
    // `entry.cookies` is already pre-sorted by descending `path.len()`, so we
    // format directly into `out` with zero stack-array zeroing, zero sorting,
    // and zero Vec allocations.
    if !may_have_ancestor {
        let exact = OriginKeyRef { https, host, port };
        let Some(entry) = inner.origins.get(&exact as &dyn OriginLookup) else {
            return 0;
        };
        if entry.is_expired(now) || entry.cookies.is_empty() {
            return 0;
        }
        return write_sorted_entry_cookies(
            entry,
            https,
            host,
            req_path,
            now_unix_secs,
            entry.all_cookies_match_key_host,
            out,
        );
    }

    // General path: check exact origin and matching ancestor dot levels.
    let exact = OriginKeyRef { https, host, port };
    let exact_entry = inner
        .origins
        .get(&exact as &dyn OriginLookup)
        .filter(|e| !e.is_expired(now) && !e.cookies.is_empty());

    // Collect up to 8 ancestor entries on the stack (no heap allocation).
    let mut ancestor_entries: [Option<&OriginEntry>; 8] = [None; 8];
    let mut ancestor_count = 0usize;
    let mut suffix = host;
    let mut dots_left = host_dots;
    while let Some(dot_idx) = suffix.find('.') {
        let parent = &suffix[dot_idx + 1..];
        dots_left -= 1;
        if dots_left == 0 {
            break;
        }
        if dots_left < 32 && (inner.subdomain_dot_mask & (1u32 << dots_left)) != 0 {
            let parent_key = OriginKeyRef {
                https,
                host: parent,
                port,
            };
            if let Some(entry) = inner.origins.get(&parent_key as &dyn OriginLookup) {
                if !entry.is_expired(now)
                    && !entry.cookies.is_empty()
                    && ancestor_count < ancestor_entries.len()
                {
                    ancestor_entries[ancestor_count] = Some(entry);
                    ancestor_count += 1;
                }
            }
        }
        suffix = parent;
    }

    // Single-origin fast path even when `subdomain_dot_mask` had a bit set:
    // if only exact OR only one ancestor matched, its cookies are already sorted!
    match (exact_entry, ancestor_count) {
        (None, 0) => return 0,
        (Some(entry), 0) => {
            return write_sorted_entry_cookies(
                entry,
                https,
                host,
                req_path,
                now_unix_secs,
                entry.all_cookies_match_key_host,
                out,
            );
        }
        (None, 1) => {
            if let Some(entry) = ancestor_entries[0] {
                return write_sorted_entry_cookies(
                    entry,
                    https,
                    host,
                    req_path,
                    now_unix_secs,
                    false,
                    out,
                );
            }
            return 0;
        }
        _ => {}
    }

    // Multi-origin merge: collect matching cookie refs onto stack (zero heap alloc <= 64).
    let mut stack_buf: [Option<&HandoffCookie>; 64] = [None; 64];
    let mut stack_len: usize = 0;
    let mut overflow: Vec<&HandoffCookie> = Vec::new();

    if let Some(entry) = exact_entry {
        collect_matching_cookies(
            entry,
            https,
            host,
            req_path,
            now,
            now_unix_secs,
            &mut stack_buf,
            &mut stack_len,
            &mut overflow,
        );
    }
    for entry in ancestor_entries[..ancestor_count].iter().flatten() {
        collect_matching_cookies(
            entry,
            https,
            host,
            req_path,
            now,
            now_unix_secs,
            &mut stack_buf,
            &mut stack_len,
            &mut overflow,
        );
    }

    if stack_len == 0 {
        return 0;
    }

    if overflow.is_empty() {
        let slice = &mut stack_buf[..stack_len];
        if stack_len > 1 {
            // Check if already sorted descending by path.len(); skip sort if so.
            let mut sorted = true;
            for i in 1..stack_len {
                let prev = slice[i - 1].map_or(0, |c| c.path.len());
                let cur = slice[i].map_or(0, |c| c.path.len());
                if cur > prev {
                    sorted = false;
                    break;
                }
            }
            if !sorted {
                slice.sort_by(|a, b| {
                    let pa = a.map_or(0, |c| c.path.len());
                    let pb = b.map_or(0, |c| c.path.len());
                    pb.cmp(&pa)
                });
            }
        }
        let mut needed = 0usize;
        for (idx, cookie) in slice.iter().flatten().enumerate() {
            if idx > 0 {
                needed += 2;
            }
            needed += cookie.name.len() + 1 + cookie.value.len();
        }
        if out.capacity() < needed {
            out.reserve(needed - out.len());
        }
        for (idx, cookie) in slice.iter().flatten().enumerate() {
            if idx > 0 {
                out.push_str("; ");
            }
            out.push_str(&cookie.name);
            out.push('=');
            out.push_str(&cookie.value);
        }
        stack_len
    } else {
        let mut all = Vec::with_capacity(stack_len + overflow.len());
        all.extend(stack_buf[..stack_len].iter().flatten().copied());
        all.extend(overflow);
        all.sort_by_key(|a| std::cmp::Reverse(a.path.len()));
        for (idx, cookie) in all.iter().enumerate() {
            if idx > 0 {
                out.push_str("; ");
            }
            out.push_str(&cookie.name);
            out.push('=');
            out.push_str(&cookie.value);
        }
        all.len()
    }
}

#[inline]
fn write_sorted_entry_cookies(
    entry: &OriginEntry,
    https: bool,
    host: &str,
    req_path: &str,
    now_unix_secs: u64,
    skip_domain_check: bool,
    out: &mut String,
) -> usize {
    let mut count = 0usize;
    for cookie in &entry.cookies {
        let matched = if skip_domain_check {
            !cookie.is_expired(now_unix_secs)
                && (!cookie.secure || https)
                && path_matches_cookie_path(req_path, &cookie.path)
        } else {
            cookie.matches_request(https, host, req_path, now_unix_secs)
        };
        if matched {
            if count > 0 {
                out.push_str("; ");
            }
            out.push_str(&cookie.name);
            out.push('=');
            out.push_str(&cookie.value);
            count += 1;
        }
    }
    count
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn collect_matching_cookies<'a>(
    entry: &'a OriginEntry,
    https: bool,
    host: &str,
    req_path: &str,
    now: Instant,
    now_unix_secs: u64,
    stack_buf: &mut [Option<&'a HandoffCookie>; 64],
    stack_len: &mut usize,
    overflow: &mut Vec<&'a HandoffCookie>,
) {
    if entry.is_expired(now) {
        return;
    }
    for cookie in &entry.cookies {
        if cookie.matches_request(https, host, req_path, now_unix_secs) {
            if *stack_len < stack_buf.len() {
                stack_buf[*stack_len] = Some(cookie);
                *stack_len += 1;
            } else {
                overflow.push(cookie);
            }
        }
    }
}

#[inline]
fn lookup_entry_zero_alloc<'a>(
    inner: &'a JarInner,
    https: bool,
    host: &str,
    port: u16,
    now: Instant,
) -> Option<&'a OriginEntry> {
    let exact = OriginKeyRef { https, host, port };
    if let Some(entry) = inner.origins.get(&exact as &dyn OriginLookup) {
        if !entry.is_expired(now) {
            return Some(entry);
        }
    }
    if inner.subdomain_dot_mask == 0 {
        return None;
    }
    let host_dots = count_dots(host);
    if host_dots < 2 {
        return None;
    }
    let ancestor_mask = ((1u32 << host_dots.min(31)) - 1) & !1u32;
    if (inner.subdomain_dot_mask & ancestor_mask) == 0 {
        return None;
    }
    let mut suffix = host;
    let mut dots_left = host_dots;
    while let Some(dot_idx) = suffix.find('.') {
        let parent = &suffix[dot_idx + 1..];
        dots_left -= 1;
        if dots_left == 0 {
            break;
        }
        if dots_left < 32 && (inner.subdomain_dot_mask & (1u32 << dots_left)) != 0 {
            let parent_key = OriginKeyRef {
                https,
                host: parent,
                port,
            };
            if let Some(entry) = inner.origins.get(&parent_key as &dyn OriginLookup) {
                if !entry.is_expired(now)
                    && entry.cookies.iter().any(|c| {
                        c.include_subdomains && host_matches_domain_suffix(host, &c.domain)
                    })
                {
                    return Some(entry);
                }
            }
        }
        suffix = parent;
    }
    None
}

/// Zero-allocation header coherence check mirroring [`validate_header_coherence`].
/// Returns `Ok(())` when coherent or the first detected [`CoherenceMismatch`].
pub fn check_header_coherence_zero_alloc<'a, I>(
    headers: I,
    expected_locale: Option<&str>,
    expected_mobile: Option<bool>,
) -> Result<(), CoherenceMismatch>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut ua: Option<&str> = None;
    let mut sec_ch_ua: Option<&str> = None;
    let mut sec_ch_ua_platform: Option<&str> = None;
    let mut sec_ch_ua_mobile: Option<&str> = None;
    let mut accept_language: Option<&str> = None;

    for (k, v) in headers {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if ua.is_none() && k.eq_ignore_ascii_case("user-agent") {
            ua = Some(trimmed);
        } else if sec_ch_ua.is_none() && k.eq_ignore_ascii_case("sec-ch-ua") {
            sec_ch_ua = Some(trimmed);
        } else if sec_ch_ua_platform.is_none() && k.eq_ignore_ascii_case("sec-ch-ua-platform") {
            sec_ch_ua_platform = Some(trimmed);
        } else if sec_ch_ua_mobile.is_none() && k.eq_ignore_ascii_case("sec-ch-ua-mobile") {
            sec_ch_ua_mobile = Some(trimmed);
        } else if accept_language.is_none() && k.eq_ignore_ascii_case("accept-language") {
            accept_language = Some(trimmed);
        }
    }

    check_extracted_headers_zero_alloc(
        ua,
        sec_ch_ua,
        sec_ch_ua_platform,
        sec_ch_ua_mobile,
        accept_language,
        expected_locale,
        expected_mobile,
    )
}

fn check_extracted_headers_zero_alloc(
    ua: Option<&str>,
    sec_ch_ua: Option<&str>,
    sec_ch_ua_platform: Option<&str>,
    sec_ch_ua_mobile: Option<&str>,
    accept_language: Option<&str>,
    expected_locale: Option<&str>,
    expected_mobile: Option<bool>,
) -> Result<(), CoherenceMismatch> {
    if let Some(ua_val) = ua {
        let is_non_chromium = is_non_chromium_browser_ua(ua_val);

        if is_non_chromium {
            if sec_ch_ua.is_some() || sec_ch_ua_platform.is_some() || sec_ch_ua_mobile.is_some() {
                return Err(CoherenceMismatch::SecChUaOnNonChromium);
            }
        } else if let Some(ch_ua) = sec_ch_ua {
            let chrome_major = parse_ua_token_major(ua_val, "Chrome/");
            let edge_major = parse_ua_token_major(ua_val, "Edg/")
                .or_else(|| parse_ua_token_major(ua_val, "EdgA/"));
            if chrome_major.is_some() || edge_major.is_some() {
                let mut chromium_brand_matches = false;
                let mut chromium_brand_mismatches = false;
                let mut edge_matches = false;
                for_each_sec_ch_ua_brand(ch_ua, |brand, ver| {
                    let maj = major_part(ver);
                    if let Some(cm) = chrome_major {
                        if brand.eq_ignore_ascii_case("Chromium")
                            || brand.eq_ignore_ascii_case("Google Chrome")
                        {
                            if maj == cm {
                                chromium_brand_matches = true;
                            } else {
                                chromium_brand_mismatches = true;
                            }
                        }
                    }
                    if let Some(em) = edge_major {
                        if brand.eq_ignore_ascii_case("Microsoft Edge") && maj == em {
                            edge_matches = true;
                        }
                    }
                });
                if chrome_major.is_some() && (chromium_brand_mismatches || !chromium_brand_matches)
                {
                    return Err(CoherenceMismatch::SecChUaVersionMismatch);
                }
                if edge_major.is_some() && !edge_matches {
                    return Err(CoherenceMismatch::SecChUaEdgeVersionMismatch);
                }
            }
        }

        if let (Some(ch_platform), Some(ua_platform)) =
            (sec_ch_ua_platform, infer_ua_platform(ua_val))
        {
            if !unquote_sf_string(ch_platform).eq_ignore_ascii_case(ua_platform) {
                return Err(CoherenceMismatch::SecChUaPlatformMismatch);
            }
        }

        let ua_mobile = infer_ua_mobile(ua_val);
        if let Some(ch_mobile) = sec_ch_ua_mobile {
            match parse_sf_bool(ch_mobile) {
                Some(hint_mobile) => {
                    if hint_mobile != ua_mobile {
                        return Err(CoherenceMismatch::SecChUaMobileUaMismatch);
                    }
                    if let Some(exp_mobile) = expected_mobile {
                        if hint_mobile != exp_mobile {
                            return Err(CoherenceMismatch::SecChUaMobileViewportMismatch);
                        }
                    }
                }
                None => return Err(CoherenceMismatch::SecChUaMobileInvalid),
            }
        }
        if let Some(exp_mobile) = expected_mobile {
            if ua_mobile != exp_mobile {
                return Err(CoherenceMismatch::UaMobileViewportMismatch);
            }
        }
    } else if let Some(ch_mobile) = sec_ch_ua_mobile {
        if parse_sf_bool(ch_mobile).is_none() {
            return Err(CoherenceMismatch::SecChUaMobileInvalid);
        }
    }

    if let Some(expected_loc) = expected_locale.map(str::trim).filter(|s| !s.is_empty()) {
        let (exp_lang, exp_region) = split_locale_tag(expected_loc);
        match accept_language {
            None => return Err(CoherenceMismatch::AcceptLanguageMissing),
            Some(al_val) => {
                let first_tag = primary_locale_from_accept_language(al_val).unwrap_or("");
                let (al_lang, al_region) = split_locale_tag(first_tag);
                if al_lang.is_empty() || !al_lang.eq_ignore_ascii_case(exp_lang) {
                    return Err(CoherenceMismatch::AcceptLanguageLocaleMismatch);
                } else if let (Some(er), Some(ar)) = (exp_region, al_region) {
                    if !er.eq_ignore_ascii_case(ar) {
                        return Err(CoherenceMismatch::AcceptLanguageRegionMismatch);
                    }
                }
            }
        }
    }

    Ok(())
}

/// Validate mutual coherence of `User-Agent`, `Sec-CH-UA*`, and `Accept-Language`
/// headers, optionally anchored to an expected BCP 47 `expected_locale` (e.g.
/// `"ja-JP"`, `"en-GB"`) and `expected_mobile` viewport/device class.
pub fn validate_header_coherence(
    headers: &[(String, String)],
    expected_locale: Option<&str>,
    expected_mobile: Option<bool>,
) -> HeaderCoherenceReport {
    validate_header_coherence_iter(
        headers.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        expected_locale,
        expected_mobile,
    )
}

fn validate_header_coherence_iter<'a, I>(
    headers: I,
    expected_locale: Option<&str>,
    expected_mobile: Option<bool>,
) -> HeaderCoherenceReport
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let mut issues = Vec::new();
    let mut ua: Option<&str> = None;
    let mut sec_ch_ua: Option<&str> = None;
    let mut sec_ch_ua_platform: Option<&str> = None;
    let mut sec_ch_ua_mobile: Option<&str> = None;
    let mut accept_language: Option<&str> = None;

    for (k, v) in headers {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            continue;
        }
        if ua.is_none() && k.eq_ignore_ascii_case("user-agent") {
            ua = Some(trimmed);
        } else if sec_ch_ua.is_none() && k.eq_ignore_ascii_case("sec-ch-ua") {
            sec_ch_ua = Some(trimmed);
        } else if sec_ch_ua_platform.is_none() && k.eq_ignore_ascii_case("sec-ch-ua-platform") {
            sec_ch_ua_platform = Some(trimmed);
        } else if sec_ch_ua_mobile.is_none() && k.eq_ignore_ascii_case("sec-ch-ua-mobile") {
            sec_ch_ua_mobile = Some(trimmed);
        } else if accept_language.is_none() && k.eq_ignore_ascii_case("accept-language") {
            accept_language = Some(trimmed);
        }
    }

    if let Some(ua_val) = ua {
        let is_non_chromium = is_non_chromium_browser_ua(ua_val);

        // 1. Non-Chromium browsers (Firefox / Safari) must never emit Sec-CH-UA* headers.
        if is_non_chromium {
            for (hdr, val) in [
                ("sec-ch-ua", sec_ch_ua),
                ("sec-ch-ua-platform", sec_ch_ua_platform),
                ("sec-ch-ua-mobile", sec_ch_ua_mobile),
            ] {
                if let Some(v) = val {
                    issues.push(HeaderCoherenceIssue {
                        code: "sec_ch_ua_on_non_chromium".into(),
                        message: format!(
                            "non-Chromium User-Agent '{ua_val}' must not send {hdr}: '{v}'"
                        ),
                    });
                }
            }
        } else {
            // 2. Sec-CH-UA major Chrome/Chromium/Edge version must match User-Agent major version.
            if let Some(ch_ua) = sec_ch_ua {
                let chrome_major = parse_ua_token_major(ua_val, "Chrome/");
                let edge_major = parse_ua_token_major(ua_val, "Edg/")
                    .or_else(|| parse_ua_token_major(ua_val, "EdgA/"));
                if chrome_major.is_some() || edge_major.is_some() {
                    let mut chromium_brand_matches = false;
                    let mut chromium_brand_mismatches = false;
                    let mut edge_matches = false;
                    for_each_sec_ch_ua_brand(ch_ua, |brand, ver| {
                        let maj = major_part(ver);
                        if let Some(cm) = chrome_major {
                            if brand.eq_ignore_ascii_case("Chromium")
                                || brand.eq_ignore_ascii_case("Google Chrome")
                            {
                                if maj == cm {
                                    chromium_brand_matches = true;
                                } else {
                                    chromium_brand_mismatches = true;
                                }
                            }
                        }
                        if let Some(em) = edge_major {
                            if brand.eq_ignore_ascii_case("Microsoft Edge") && maj == em {
                                edge_matches = true;
                            }
                        }
                    });
                    if let Some(cm) = chrome_major {
                        if chromium_brand_mismatches || !chromium_brand_matches {
                            issues.push(HeaderCoherenceIssue {
                                code: "sec_ch_ua_version_mismatch".into(),
                                message: format!(
                                    "Sec-CH-UA '{ch_ua}' does not match User-Agent Chrome major version {cm}"
                                ),
                            });
                        }
                    }
                    if let Some(em) = edge_major {
                        if !edge_matches {
                            issues.push(HeaderCoherenceIssue {
                                code: "sec_ch_ua_edge_version_mismatch".into(),
                                message: format!(
                                    "Sec-CH-UA '{ch_ua}' does not match User-Agent Edge major version {em}"
                                ),
                            });
                        }
                    }
                }
            }
        }

        // 3. Sec-CH-UA-Platform must match OS token in User-Agent (Windows, macOS, Linux, Android).
        if let (Some(ch_platform), Some(ua_platform)) =
            (sec_ch_ua_platform, infer_ua_platform(ua_val))
        {
            let unquoted = unquote_sf_string(ch_platform);
            if !unquoted.eq_ignore_ascii_case(ua_platform) {
                issues.push(HeaderCoherenceIssue {
                    code: "sec_ch_ua_platform_mismatch".into(),
                    message: format!(
                        "Sec-CH-UA-Platform '{ch_platform}' contradicts User-Agent OS '{ua_platform}'"
                    ),
                });
            }
        }

        // 4. Sec-CH-UA-Mobile (?0 vs ?1) must match mobile vs desktop UA and viewport.
        let ua_mobile = infer_ua_mobile(ua_val);
        if let Some(ch_mobile) = sec_ch_ua_mobile {
            match parse_sf_bool(ch_mobile) {
                Some(hint_mobile) => {
                    if hint_mobile != ua_mobile {
                        issues.push(HeaderCoherenceIssue {
                            code: "sec_ch_ua_mobile_ua_mismatch".into(),
                            message: format!(
                                "Sec-CH-UA-Mobile '{ch_mobile}' contradicts {} User-Agent",
                                if ua_mobile { "mobile" } else { "desktop" }
                            ),
                        });
                    }
                    if let Some(exp_mobile) = expected_mobile {
                        if hint_mobile != exp_mobile {
                            issues.push(HeaderCoherenceIssue {
                                code: "sec_ch_ua_mobile_viewport_mismatch".into(),
                                message: format!(
                                    "Sec-CH-UA-Mobile '{ch_mobile}' contradicts expected {} viewport/persona",
                                    if exp_mobile { "mobile" } else { "desktop" }
                                ),
                            });
                        }
                    }
                }
                None => {
                    issues.push(HeaderCoherenceIssue {
                        code: "sec_ch_ua_mobile_invalid".into(),
                        message: format!(
                            "Sec-CH-UA-Mobile must be '?0' or '?1', got '{ch_mobile}'"
                        ),
                    });
                }
            }
        }
        if let Some(exp_mobile) = expected_mobile {
            if ua_mobile != exp_mobile {
                issues.push(HeaderCoherenceIssue {
                    code: "ua_mobile_viewport_mismatch".into(),
                    message: format!(
                        "{} User-Agent contradicts expected {} viewport/persona",
                        if ua_mobile { "mobile" } else { "desktop" },
                        if exp_mobile { "mobile" } else { "desktop" }
                    ),
                });
            }
        }
    } else if let Some(ch_mobile) = sec_ch_ua_mobile {
        if parse_sf_bool(ch_mobile).is_none() {
            issues.push(HeaderCoherenceIssue {
                code: "sec_ch_ua_mobile_invalid".into(),
                message: format!("Sec-CH-UA-Mobile must be '?0' or '?1', got '{ch_mobile}'"),
            });
        }
    }

    // 5. Accept-Language must match expected persona/geo locale without conflicting defaults.
    if let Some(expected_loc) = expected_locale.map(str::trim).filter(|s| !s.is_empty()) {
        let (exp_lang, exp_region) = split_locale_tag(expected_loc);
        match accept_language {
            None => {
                issues.push(HeaderCoherenceIssue {
                    code: "accept_language_missing".into(),
                    message: format!(
                        "missing Accept-Language header for expected locale '{expected_loc}'"
                    ),
                });
            }
            Some(al_val) => {
                let first_tag = primary_locale_from_accept_language(al_val).unwrap_or("");
                let (al_lang, al_region) = split_locale_tag(first_tag);
                if al_lang.is_empty() || !al_lang.eq_ignore_ascii_case(exp_lang) {
                    issues.push(HeaderCoherenceIssue {
                        code: "accept_language_locale_mismatch".into(),
                        message: format!(
                            "Accept-Language '{al_val}' primary language '{al_lang}' does not match expected locale '{expected_loc}'"
                        ),
                    });
                } else if let (Some(er), Some(ar)) = (exp_region, al_region) {
                    if !er.eq_ignore_ascii_case(ar) {
                        issues.push(HeaderCoherenceIssue {
                            code: "accept_language_region_mismatch".into(),
                            message: format!(
                                "Accept-Language '{al_val}' primary region '{ar}' contradicts expected locale '{expected_loc}'"
                            ),
                        });
                    }
                }
            }
        }
    }

    HeaderCoherenceReport {
        ok: issues.is_empty(),
        issues,
    }
}

/// Convenience wrapper validating headers stored on an [`HttpRequest`].
pub fn validate_request_coherence(
    request: &HttpRequest,
    expected_locale: Option<&str>,
    expected_mobile: Option<bool>,
) -> HeaderCoherenceReport {
    validate_header_coherence_iter(
        request
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str())),
        expected_locale,
        expected_mobile,
    )
}

/// Parse the major numeric version immediately following `token` (e.g. `"Chrome/"`).
pub fn parse_ua_token_major<'a>(ua: &'a str, token: &str) -> Option<&'a str> {
    let idx = ua.find(token)?;
    let rest = &ua[idx + token.len()..];
    let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    (digits_len > 0).then_some(&rest[..digits_len])
}

/// Infer canonical `Sec-CH-UA-Platform` OS name (`"Windows"`, `"macOS"`, `"Linux"`,
/// `"Android"`, `"iOS"`) from a `User-Agent` string.
pub fn infer_ua_platform(ua: &str) -> Option<&'static str> {
    if ua.contains("Android") {
        Some("Android")
    } else if ua.contains("iPhone") || ua.contains("iPad") {
        Some("iOS")
    } else if ua.contains("Windows NT") || ua.contains("Windows") {
        Some("Windows")
    } else if ua.contains("Macintosh") || ua.contains("Mac OS X") {
        Some("macOS")
    } else if ua.contains("Linux") {
        Some("Linux")
    } else {
        None
    }
}

/// Infer whether a `User-Agent` represents a mobile device.
pub fn infer_ua_mobile(ua: &str) -> bool {
    ua.contains("Android") || ua.contains("Mobile") || ua.contains("iPhone") || ua.contains("iPad")
}

fn is_chromium_ua(ua: &str) -> bool {
    ua.contains("Chrome/")
        || ua.contains("Chromium/")
        || ua.contains("Edg/")
        || ua.contains("EdgA/")
}

fn is_non_chromium_browser_ua(ua: &str) -> bool {
    (ua.contains("Firefox/") || (ua.contains("Safari/") && ua.contains("Version/")))
        && !is_chromium_ua(ua)
}

fn for_each_sec_ch_ua_brand<F>(raw: &str, mut f: F)
where
    F: FnMut(&str, &str),
{
    for part in raw.split(',') {
        let mut segments = part.split(';');
        let Some(brand_raw) = segments.next() else {
            continue;
        };
        let brand = unquote_sf_string(brand_raw);
        if brand.is_empty() {
            continue;
        }
        for param in segments {
            let trimmed = param.trim();
            if let Some(val) = trimmed
                .strip_prefix("v=")
                .or_else(|| trimmed.strip_prefix("V="))
            {
                let version = unquote_sf_string(val);
                if !version.is_empty() {
                    f(brand, version);
                }
            }
        }
    }
}

fn unquote_sf_string(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed)
}

fn parse_sf_bool(raw: &str) -> Option<bool> {
    match raw.trim() {
        "?0" => Some(false),
        "?1" => Some(true),
        _ => None,
    }
}

fn major_part(version: &str) -> &str {
    version.trim().split('.').next().unwrap_or("")
}

fn primary_locale_from_accept_language(raw: &str) -> Option<&str> {
    let first = raw.split(',').next()?.split(';').next()?.trim();
    (!first.is_empty()).then_some(first)
}

fn split_locale_tag(raw: &str) -> (&str, Option<&str>) {
    let trimmed = raw.trim();
    let mut parts = trimmed.split(['-', '_']).filter(|p| !p.is_empty());
    let lang = parts.next().unwrap_or("");
    let mut region = None;
    for part in parts {
        if part.len() == 2 && part.bytes().all(|b| b.is_ascii_alphabetic()) {
            region = Some(part);
        }
    }
    (lang, region)
}

#[inline]
fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

#[inline]
fn parse_u32_ascii(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    let mut acc: u32 = 0;
    for b in s.bytes() {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(acc)
}

fn extract_trailing_version(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_digit() {
        i += 1;
    }
    let start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    (i > start)
        .then(|| parse_u32_ascii(&key[start..i]))
        .flatten()
}

fn extract_ua_major_for_family(ua: &str, family: BrowserFamily) -> Option<u32> {
    let raw = match family {
        BrowserFamily::Edge => {
            parse_ua_token_major(ua, "Edg/").or_else(|| parse_ua_token_major(ua, "EdgA/"))
        }
        BrowserFamily::Opera => parse_ua_token_major(ua, "OPR/"),
        BrowserFamily::Firefox => parse_ua_token_major(ua, "Firefox/"),
        BrowserFamily::Safari => parse_ua_token_major(ua, "Version/"),
        BrowserFamily::Chrome | BrowserFamily::Other => {
            parse_ua_token_major(ua, "Chrome/").or_else(|| parse_ua_token_major(ua, "Chromium/"))
        }
    }?;
    parse_u32_ascii(raw)
}

fn synthesize_sec_ch_ua(family: BrowserFamily, major: u32) -> String {
    match family {
        BrowserFamily::Edge => format!(
            "\"Chromium\";v=\"{major}\", \"Not:A-Brand\";v=\"24\", \"Microsoft Edge\";v=\"{major}\""
        ),
        BrowserFamily::Opera => {
            format!("\"Chromium\";v=\"{major}\", \"Not:A-Brand\";v=\"24\", \"Opera\";v=\"{major}\"")
        }
        _ => format!(
            "\"Chromium\";v=\"{major}\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"{major}\""
        ),
    }
}

fn synthesize_fallback_ua(family: BrowserFamily, major: Option<u32>) -> String {
    let maj = major.unwrap_or(149);
    match family {
        BrowserFamily::Firefox => {
            format!("Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:{maj}.0) Gecko/20100101 Firefox/{maj}.0")
        }
        BrowserFamily::Safari => {
            format!("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{maj}.0 Safari/605.1.15")
        }
        BrowserFamily::Edge => {
            format!("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{maj}.0.0.0 Safari/537.36 Edg/{maj}.0.0.0")
        }
        BrowserFamily::Opera => {
            format!("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{maj}.0.0.0 Safari/537.36 OPR/{maj}.0.0.0")
        }
        BrowserFamily::Chrome | BrowserFamily::Other => {
            format!("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{maj}.0.0.0 Safari/537.36")
        }
    }
}

fn canonicalize_platform_name(platform: &str) -> &'static str {
    let trimmed = unquote_sf_string(platform);
    if trimmed.eq_ignore_ascii_case("windows") || trimmed.eq_ignore_ascii_case("win32") {
        "Windows"
    } else if trimmed.eq_ignore_ascii_case("macos")
        || trimmed.eq_ignore_ascii_case("mac")
        || trimmed.eq_ignore_ascii_case("darwin")
    {
        "macOS"
    } else if trimmed.eq_ignore_ascii_case("android") {
        "Android"
    } else if trimmed.eq_ignore_ascii_case("ios") {
        "iOS"
    } else {
        "Linux"
    }
}

fn infer_architecture(ua: &str, platform: &str) -> &'static str {
    if matches!(platform, "Android" | "iOS")
        || ua.contains("aarch64")
        || ua.contains("arm64")
        || ua.contains("ARM")
    {
        "arm"
    } else {
        "x86"
    }
}

fn format_accept_language_for_locale(locale: &str) -> String {
    let (lang, region) = split_locale_tag(locale);
    if lang.is_empty() {
        return "en-US,en;q=0.9".to_owned();
    }
    let is_english = lang.eq_ignore_ascii_case("en");
    match (region, is_english) {
        (Some(_), true) => format!("{locale},en;q=0.9"),
        (Some(_), false) => format!("{locale},{lang};q=0.9,en-US;q=0.8,en;q=0.7"),
        (None, true) => "en-US,en;q=0.9".to_owned(),
        (None, false) => format!("{lang},en-US;q=0.8,en;q=0.7"),
    }
}

fn rewrite_ua_for_platform(
    current_ua: &str,
    family: BrowserFamily,
    major: Option<u32>,
    platform: &str,
    mobile: bool,
) -> String {
    let maj = major.unwrap_or(149);
    let os_token = match (platform, mobile) {
        ("Android", _) => "Linux; Android 14; Pixel 8",
        ("iOS", _) => "iPhone; CPU iPhone OS 18_0 like Mac OS X",
        ("Windows", _) => "Windows NT 10.0; Win64; x64",
        ("macOS", _) => {
            if family == BrowserFamily::Firefox {
                "Macintosh; Intel Mac OS X 10.15"
            } else {
                "Macintosh; Intel Mac OS X 10_15_7"
            }
        }
        _ => "X11; Linux x86_64",
    };
    let mobile_token = if mobile { "Mobile " } else { "" };

    match family {
        BrowserFamily::Chrome => format!(
            "Mozilla/5.0 ({os_token}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{maj}.0.0.0 {mobile_token}Safari/537.36"
        ),
        BrowserFamily::Edge => {
            let edge_tok = if mobile { "EdgA" } else { "Edg" };
            format!(
                "Mozilla/5.0 ({os_token}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{maj}.0.0.0 {mobile_token}Safari/537.36 {edge_tok}/{maj}.0.0.0"
            )
        }
        BrowserFamily::Opera => format!(
            "Mozilla/5.0 ({os_token}) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{maj}.0.0.0 {mobile_token}Safari/537.36 OPR/{maj}.0.0.0"
        ),
        BrowserFamily::Firefox => format!(
            "Mozilla/5.0 ({os_token}; rv:{maj}.0) Gecko/20100101 Firefox/{maj}.0"
        ),
        BrowserFamily::Safari => format!(
            "Mozilla/5.0 ({os_token}) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{maj}.0 {mobile_token}Safari/605.1.15"
        ),
        BrowserFamily::Other => current_ua.to_owned(),
    }
}

fn normalize_cookie_domain(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('.').trim_end_matches('.');
    trimmed.to_ascii_lowercase()
}

#[inline]
fn host_matches_domain_suffix(host: &str, domain: &str) -> bool {
    let host_clean = host.trim_end_matches('.');
    let domain_clean = domain.trim_start_matches('.').trim_end_matches('.');
    if domain_clean.is_empty() || host_clean.len() < domain_clean.len() {
        return false;
    }
    if host_clean.len() == domain_clean.len() {
        return host_clean.eq_ignore_ascii_case(domain_clean);
    }
    let split_idx = host_clean.len() - domain_clean.len();
    host_clean.as_bytes()[split_idx - 1] == b'.'
        && host_clean[split_idx..].eq_ignore_ascii_case(domain_clean)
}

#[inline]
fn path_matches_cookie_path(req_path: &str, cookie_path: &str) -> bool {
    if cookie_path.is_empty() || cookie_path == "/" {
        return true;
    }
    if req_path == cookie_path {
        return true;
    }
    if !req_path.starts_with(cookie_path) {
        return false;
    }
    cookie_path.ends_with('/') || req_path.as_bytes().get(cookie_path.len()) == Some(&b'/')
}

fn default_cookie_path(req_path: &str) -> &str {
    if !req_path.starts_with('/') {
        return "/";
    }
    match req_path.rfind('/') {
        Some(0) | None => "/",
        Some(idx) => &req_path[..idx],
    }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Minimal std-only parser for RFC 1123 / IMF-fixdate cookie `Expires` values
/// (e.g. `"Wed, 21 Oct 2026 07:28:00 GMT"`).
fn parse_http_date_unix_secs(raw: &str) -> Option<u64> {
    let after_comma = raw
        .split_once(',')
        .map_or(raw.trim(), |(_, rest)| rest.trim());
    let mut parts = after_comma.split_whitespace();
    let day: i64 = parts.next()?.parse().ok()?;
    let month: i64 = match parts.next()? {
        m if m.eq_ignore_ascii_case("jan") => 1,
        m if m.eq_ignore_ascii_case("feb") => 2,
        m if m.eq_ignore_ascii_case("mar") => 3,
        m if m.eq_ignore_ascii_case("apr") => 4,
        m if m.eq_ignore_ascii_case("may") => 5,
        m if m.eq_ignore_ascii_case("jun") => 6,
        m if m.eq_ignore_ascii_case("jul") => 7,
        m if m.eq_ignore_ascii_case("aug") => 8,
        m if m.eq_ignore_ascii_case("sep") => 9,
        m if m.eq_ignore_ascii_case("oct") => 10,
        m if m.eq_ignore_ascii_case("nov") => 11,
        m if m.eq_ignore_ascii_case("dec") => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let time_str = parts.next()?;
    let mut tparts = time_str.split(':');
    let hour: i64 = tparts.next()?.parse().ok()?;
    let min: i64 = tparts.next()?.parse().ok()?;
    let sec: i64 = tparts.next()?.parse().ok()?;
    if !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
        || year < 1970
    {
        return None;
    }
    // Howard Hinnant civil-from-days inverse algorithm (days since 1970-01-01).
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m_adj = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m_adj + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let total = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + min * 60 + sec)?;
    u64::try_from(total).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn coherent_desktop_and_mobile_headers_pass() {
        let win_chrome = hdrs(&[
            (
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
            ),
            (
                "Sec-CH-UA",
                "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"",
            ),
            ("Sec-CH-UA-Platform", "\"Windows\""),
            ("Sec-CH-UA-Mobile", "?0"),
            ("Accept-Language", "en-US,en;q=0.9"),
        ]);
        let r = validate_header_coherence(&win_chrome, Some("en-US"), Some(false));
        assert!(r.ok, "unexpected issues: {:?}", r.issues);

        let android_chrome = hdrs(&[
            (
                "User-Agent",
                "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Mobile Safari/537.36",
            ),
            (
                "Sec-CH-UA",
                "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"",
            ),
            ("Sec-CH-UA-Platform", "\"Android\""),
            ("Sec-CH-UA-Mobile", "?1"),
            ("Accept-Language", "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7"),
        ]);
        let r = validate_header_coherence(&android_chrome, Some("ja-JP"), Some(true));
        assert!(r.ok, "unexpected issues: {:?}", r.issues);
    }

    #[test]
    fn catches_version_platform_mobile_and_locale_drift() {
        let drifted = hdrs(&[
            (
                "User-Agent",
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36",
            ),
            (
                "Sec-CH-UA",
                "\"Chromium\";v=\"131\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"131\"",
            ),
            ("Sec-CH-UA-Platform", "\"Windows\""),
            ("Sec-CH-UA-Mobile", "?1"),
            ("Accept-Language", "en-US,en;q=0.9"),
        ]);
        let r = validate_header_coherence(&drifted, Some("en-GB"), Some(false));
        assert!(!r.ok);
        assert!(r.has_issue("sec_ch_ua_version_mismatch"));
        assert!(r.has_issue("sec_ch_ua_platform_mismatch"));
        assert!(r.has_issue("sec_ch_ua_mobile_ua_mismatch"));
        assert!(r.has_issue("sec_ch_ua_mobile_viewport_mismatch"));
        assert!(r.has_issue("accept_language_region_mismatch"));
    }

    #[test]
    fn catches_client_hints_leaked_on_firefox_and_safari() {
        let firefox = hdrs(&[
            (
                "User-Agent",
                "Mozilla/5.0 (X11; Linux x86_64; rv:151.0) Gecko/20100101 Firefox/151.0",
            ),
            ("Sec-CH-UA", "\"Chromium\";v=\"149\""),
            ("Accept-Language", "en-US,en;q=0.9"),
        ]);
        let r = validate_header_coherence(&firefox, Some("en-US"), Some(false));
        assert!(!r.ok);
        assert!(r.has_issue("sec_ch_ua_on_non_chromium"));
    }

    #[test]
    fn coherent_profile_derives_matching_headers_for_all_builtin_families() {
        for name in ["chrome", "edge", "firefox", "safari", "opera"] {
            let profile = CoherentFingerprintProfile::from_impersonate(name).unwrap();
            let pairs = profile.to_header_pairs();
            assert!(
                profile
                    .check_headers_zero_alloc(pairs.iter().copied())
                    .is_ok(),
                "derived profile '{name}' failed self-coherence check: {profile:?}"
            );
            if profile.family.is_chromium() {
                assert!(profile.sec_ch_ua.is_some());
                assert!(profile.sec_ch_ua_platform.is_some());
                assert!(profile.sec_ch_ua_mobile.is_some());
            } else {
                assert!(profile.sec_ch_ua.is_none());
                assert!(profile.sec_ch_ua_platform.is_none());
                assert!(profile.sec_ch_ua_mobile.is_none());
            }
        }
    }

    #[test]
    fn parse_http_date_handles_imf_fixdate() {
        let ts = parse_http_date_unix_secs("Wed, 21 Oct 2026 07:28:00 GMT").unwrap();
        assert_eq!(ts, 1_792_567_680);
    }
}
