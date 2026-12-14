//! Persona consistency engine (#310).
//!
//! Unifies cross-layer client identity signals — User-Agent, Client Hints,
//! `Accept-Language`, timezone, locale, TLS/HTTP2 impersonation profile,
//! canonical header order, viewport, OS fonts, and hardware signals — into a
//! single [`Persona`] definition, with deterministic validation, local
//! observation auditing, and failure-attribution diffs.
//!
//! Opt-in by design: default fetch paths without an explicit persona are
//! unaffected.

use std::fmt;
use std::path::Path;

use rustscrapling_http::HttpRequest;
use serde::{Deserialize, Serialize};

use crate::fingerprint::{
    accept_language_for_locale, country_for_timezone, navigator_languages_from_accept_language,
    normalize_locale, FingerprintProfile,
};

/// Built-in persona preset identifiers.
pub const BUILTIN_PRESET_NAMES: &[&str] = &[
    "chrome_win_en",
    "chrome_mac_ja",
    "chrome_linux_en",
    "chrome_android_en",
    "firefox_linux_en",
    "safari_mac_en",
    "edge_win_en",
];

/// Browser engine family represented by a [`Persona`].
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserFamily {
    Chrome,
    Firefox,
    Safari,
    Edge,
}

impl BrowserFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chrome => "chrome",
            Self::Firefox => "firefox",
            Self::Safari => "safari",
            Self::Edge => "edge",
        }
    }

    /// Whether this browser family sends `Sec-CH-UA*` Client Hints headers.
    pub fn supports_client_hints(self) -> bool {
        matches!(self, Self::Chrome | Self::Edge)
    }

    /// Expected HTTP/2 profile label for this browser family.
    pub fn expected_http2_profile(self) -> &'static str {
        match self {
            Self::Chrome | Self::Edge => "chromium_h2",
            Self::Firefox => "gecko_h2",
            Self::Safari => "webkit_h2",
        }
    }

    /// Canonical HTTP header order matching `rustscrapling-http`'s browser profiles.
    pub fn canonical_header_order(self) -> Vec<String> {
        let headers: &[&str] = match self {
            Self::Firefox => &[
                "user-agent",
                "accept",
                "accept-language",
                "accept-encoding",
                "referer",
                "upgrade-insecure-requests",
                "sec-fetch-dest",
                "sec-fetch-mode",
                "sec-fetch-site",
                "sec-fetch-user",
                "priority",
                "te",
                "cookie",
            ],
            Self::Safari => &[
                "sec-fetch-dest",
                "user-agent",
                "accept",
                "sec-fetch-site",
                "sec-fetch-mode",
                "referer",
                "accept-language",
                "priority",
                "accept-encoding",
                "cookie",
            ],
            Self::Chrome | Self::Edge => &[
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
                "referer",
                "accept-encoding",
                "accept-language",
                "priority",
                "cookie",
            ],
        };
        headers.iter().map(|s| (*s).to_owned()).collect()
    }
}

/// Operating system family represented by a [`Persona`].
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsFamily {
    Windows,
    MacOs,
    Linux,
    Android,
}

impl OsFamily {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::MacOs => "macos",
            Self::Linux => "linux",
            Self::Android => "android",
        }
    }

    /// Whether this OS family represents a mobile platform.
    pub const fn is_mobile(self) -> bool {
        matches!(self, Self::Android)
    }

    /// Canonical `Sec-CH-UA-Platform` value (quoted as sent on the wire).
    pub fn sec_ch_ua_platform(self) -> &'static str {
        match self {
            Self::Windows => "\"Windows\"",
            Self::MacOs => "\"macOS\"",
            Self::Linux => "\"Linux\"",
            Self::Android => "\"Android\"",
        }
    }

    /// Expected `navigator.platform` values for browsers on this OS.
    pub fn valid_navigator_platforms(self) -> &'static [&'static str] {
        match self {
            Self::Windows => &["Win32", "Win64"],
            Self::MacOs => &["MacIntel"],
            Self::Linux => &["Linux x86_64", "Linux aarch64", "Linux i686"],
            Self::Android => &["Linux armv8l", "Linux armv81", "Linux aarch64"],
        }
    }
}

/// Chromium-family User-Agent Client Hints headers.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ClientHints {
    pub sec_ch_ua: String,
    pub sec_ch_ua_mobile: String,
    pub sec_ch_ua_platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sec_ch_ua_platform_version: Option<String>,
}

/// Display viewport geometry for the browser layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f32,
}

/// Browser-visible hardware and platform signals.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct HardwareSignals {
    pub platform: String,
    pub hardware_concurrency: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_memory_gb: Option<u8>,
    pub max_touch_points: u8,
}

/// Unified multi-layer client identity definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Persona {
    pub id: String,
    pub browser_family: BrowserFamily,
    pub browser_version: String,
    pub os_family: OsFamily,
    pub os_version: String,
    pub user_agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_hints: Option<ClientHints>,
    pub locale: String,
    pub accept_language: String,
    pub timezone: String,
    /// Transport TLS/JA3/JA4 impersonation profile name (aligned with `rustscrapling-http`).
    pub tls_profile: String,
    /// HTTP/2 fingerprint profile label (`chromium_h2`, `gecko_h2`, `webkit_h2`).
    pub http2_profile: String,
    pub header_order: Vec<String>,
    pub viewport: Viewport,
    pub fonts: Vec<String>,
    pub hardware: HardwareSignals,
}

/// Compact metadata emitted under `"persona"` in CLI JSON output when `--persona` is active.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersonaMetadata {
    pub id: String,
    pub browser_family: BrowserFamily,
    pub browser_version: String,
    pub os_family: OsFamily,
    pub tls_profile: String,
    pub http2_profile: String,
    pub timezone: String,
    pub locale: String,
    pub consistent: bool,
    pub error_count: usize,
    pub warning_count: usize,
}

/// Severity of a cross-layer consistency finding.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonaSeverity {
    Error,
    Warning,
}

/// Single cross-layer contradiction or drift detected by [`Persona::audit`]
/// or [`Persona::audit_observed_headers`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersonaIssue {
    pub code: String,
    pub severity: PersonaSeverity,
    pub layer_a: String,
    pub layer_b: String,
    pub message: String,
    pub hint: String,
}

/// Compact per-layer summary included in [`PersonaAuditReport`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersonaLayerSummary {
    pub browser: String,
    pub os: String,
    pub tls_profile: String,
    pub http2_profile: String,
    pub timezone: String,
    pub locale: String,
    pub client_hints_present: bool,
    pub viewport: String,
}

/// Structured self-diagnostic report for a [`Persona`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersonaAuditReport {
    pub persona_id: String,
    /// `true` when there are zero `Error`-level contradictions.
    pub ok: bool,
    /// `true` when there are zero errors and zero warnings.
    pub consistent: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub issues: Vec<PersonaIssue>,
    pub layers: PersonaLayerSummary,
}

/// One signal difference between a failed persona and a reference persona,
/// used as failure-attribution evidence for learning/diagnostics.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct PersonaSignalDiff {
    pub signal: String,
    pub failed_value: String,
    pub reference_value: String,
}

/// Errors returned when loading or resolving a [`Persona`].
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum PersonaError {
    UnknownPreset { name: String },
    Io { path: String, message: String },
    InvalidJson { message: String },
}

impl fmt::Display for PersonaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownPreset { name } => write!(
                f,
                "unknown persona preset '{name}' (available: {})",
                BUILTIN_PRESET_NAMES.join(", ")
            ),
            Self::Io { path, message } => write!(f, "reading persona file '{path}': {message}"),
            Self::InvalidJson { message } => write!(f, "invalid persona JSON: {message}"),
        }
    }
}

impl std::error::Error for PersonaError {}

impl Persona {
    /// Return the canonical list of built-in persona preset names.
    pub fn preset_names() -> &'static [&'static str] {
        BUILTIN_PRESET_NAMES
    }

    /// Resolve a built-in persona preset by name (case-insensitive, `-` and `_` equivalent).
    pub fn preset(name: &str) -> Result<Self, PersonaError> {
        let normalized = normalize_preset_key(name);
        match normalized.as_str() {
            "chrome_win_en" | "chrome_us" | "chrome" => Ok(Self::chrome_win_en()),
            "chrome_mac_ja" | "chrome_jp" => Ok(Self::chrome_mac_ja()),
            "chrome_linux_en" => Ok(Self::chrome_linux_en()),
            "chrome_android_en" | "chrome_android" | "android" => Ok(Self::chrome_android_en()),
            "firefox_linux_en" | "firefox" => Ok(Self::firefox_linux_en()),
            "safari_mac_en" | "safari" => Ok(Self::safari_mac_en()),
            "edge_win_en" | "edge" => Ok(Self::edge_win_en()),
            _ => Err(PersonaError::UnknownPreset {
                name: name.trim().to_owned(),
            }),
        }
    }

    /// Load a persona from either a built-in preset name or a local JSON file path.
    pub fn load(name_or_path: &str) -> Result<Self, PersonaError> {
        let trimmed = name_or_path.trim();
        if let Ok(preset) = Self::preset(trimmed) {
            return Ok(preset);
        }
        let path = Path::new(trimmed);
        if path.exists() || trimmed.ends_with(".json") || trimmed.contains('/') {
            return Self::from_file(path);
        }
        Err(PersonaError::UnknownPreset {
            name: trimmed.to_owned(),
        })
    }

    /// Parse a custom persona definition from a JSON string.
    pub fn from_json_str(raw: &str) -> Result<Self, PersonaError> {
        serde_json::from_str(raw).map_err(|e| PersonaError::InvalidJson {
            message: e.to_string(),
        })
    }

    /// Read a custom persona definition from a JSON file on disk.
    pub fn from_file(path: &Path) -> Result<Self, PersonaError> {
        let content = std::fs::read_to_string(path).map_err(|e| PersonaError::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
        Self::from_json_str(&content)
    }

    /// Return a copy of this persona with explicit CLI/caller overrides applied.
    ///
    /// Overrides are applied literally so [`Persona::audit`] can catch
    /// cross-layer contradictions (e.g. overriding `--impersonate firefox_151`
    /// on a Chrome persona, or `--locale en-US` on an `Asia/Tokyo` persona).
    pub fn with_overrides(
        mut self,
        impersonate: Option<&str>,
        timezone: Option<&str>,
        locale: Option<&str>,
        accept_language: Option<&str>,
    ) -> Self {
        if let Some(imp) = impersonate.map(str::trim).filter(|s| !s.is_empty()) {
            self.tls_profile = imp.to_owned();
        }
        if let Some(tz) = timezone.map(str::trim).filter(|s| !s.is_empty()) {
            self.timezone = tz.to_owned();
        }
        if let Some(loc) = locale.map(str::trim).filter(|s| !s.is_empty()) {
            let normalized = normalize_locale(loc);
            self.locale = normalized.clone();
            if accept_language
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                self.accept_language = accept_language_for_locale(&normalized);
            }
        }
        if let Some(al) = accept_language.map(str::trim).filter(|s| !s.is_empty()) {
            self.accept_language = al.to_owned();
        }
        self
    }

    /// Return the TLS/HTTP2 impersonation profile name for `rustscrapling-http`.
    pub fn impersonate_profile(&self) -> &str {
        &self.tls_profile
    }

    /// Derive the aligned geo-locale [`FingerprintProfile`] from this persona.
    pub fn to_fingerprint_profile(&self) -> FingerprintProfile {
        let egress_country = locale_region(&self.locale)
            .map(str::to_owned)
            .or_else(|| country_for_timezone(&self.timezone).map(str::to_owned));
        FingerprintProfile {
            timezone: self.timezone.clone(),
            locale: self.locale.clone(),
            accept_language: self.accept_language.clone(),
            egress_country,
        }
    }

    /// Whether this persona represents a mobile device (by OS family or UA token).
    pub fn is_mobile(&self) -> bool {
        self.os_family.is_mobile() || rustscrapling_http::infer_ua_mobile(&self.user_agent)
    }

    /// Validate end-to-end transport, persona, and HTTP header coherence (#393).
    ///
    /// Runs [`Self::audit`] and verifies that the persona's constructed HTTP
    /// headers (`User-Agent`, `Sec-CH-UA*`, `Accept-Language`) pass
    /// `rustscrapling_http::validate_header_coherence`.
    pub fn validate_coherence(&self) -> PersonaAuditReport {
        self.audit()
    }

    /// Return the validated, canonically ordered HTTP identity headers for this
    /// persona (`User-Agent`, `Accept-Language`, and Chromium `Sec-CH-UA*` hints).
    ///
    /// Returns `Err(report)` when [`Self::validate_coherence`] detects any
    /// error-level contradiction across transport, persona, or header layers (#393).
    pub fn coherent_headers(&self) -> Result<Vec<(String, String)>, PersonaAuditReport> {
        let report = self.validate_coherence();
        if !report.ok {
            return Err(report);
        }
        let mut pairs = Vec::with_capacity(5);
        pairs.push(("User-Agent".to_owned(), self.user_agent.clone()));
        pairs.push(("Accept-Language".to_owned(), self.accept_language.clone()));
        if let Some(hints) = &self.client_hints {
            pairs.push(("Sec-CH-UA".to_owned(), hints.sec_ch_ua.clone()));
            pairs.push((
                "Sec-CH-UA-Mobile".to_owned(),
                hints.sec_ch_ua_mobile.clone(),
            ));
            pairs.push((
                "Sec-CH-UA-Platform".to_owned(),
                hints.sec_ch_ua_platform.clone(),
            ));
        }
        pairs.sort_by_key(|(name, _)| {
            let lower = name.to_ascii_lowercase();
            self.header_order
                .iter()
                .position(|h| h.eq_ignore_ascii_case(&lower))
                .unwrap_or(usize::MAX)
        });
        Ok(pairs)
    }

    /// Apply this persona's HTTP-layer headers (`User-Agent`, `Accept-Language`,
    /// and Chromium `Sec-CH-UA*` Client Hints) consistently to an outgoing request.
    pub fn apply_to_http_request(&self, request: &mut HttpRequest) {
        set_header_ci(request, "User-Agent", &self.user_agent);
        set_header_ci(request, "Accept-Language", &self.accept_language);
        if let Some(hints) = &self.client_hints {
            set_header_ci(request, "Sec-CH-UA", &hints.sec_ch_ua);
            set_header_ci(request, "Sec-CH-UA-Mobile", &hints.sec_ch_ua_mobile);
            set_header_ci(request, "Sec-CH-UA-Platform", &hints.sec_ch_ua_platform);
        } else {
            remove_header_ci(request, "sec-ch-ua");
            remove_header_ci(request, "sec-ch-ua-mobile");
            remove_header_ci(request, "sec-ch-ua-platform");
        }
    }

    /// Generate a deterministic browser-layer init script aligning JS-visible
    /// `navigator` and `screen` properties with this persona.
    pub fn browser_init_script(&self) -> String {
        let languages = navigator_languages_from_accept_language(&self.accept_language);
        let languages_json = serde_json::to_string(&languages).unwrap_or_else(|_| "[]".to_owned());
        let locale_json =
            serde_json::to_string(&self.locale).unwrap_or_else(|_| "\"en-US\"".into());
        let platform_json =
            serde_json::to_string(&self.hardware.platform).unwrap_or_else(|_| "\"Win32\"".into());
        let device_memory_line = match self.hardware.device_memory_gb {
            Some(gb) => {
                format!("Object.defineProperty(navigator, 'deviceMemory', {{ get: () => {gb} }});")
            }
            None => String::new(),
        };
        format!(
            "(() => {{\n\
             Object.defineProperty(navigator, 'language', {{ get: () => {locale_json} }});\n\
             Object.defineProperty(navigator, 'languages', {{ get: () => Object.freeze({languages_json}) }});\n\
             Object.defineProperty(navigator, 'platform', {{ get: () => {platform_json} }});\n\
             Object.defineProperty(navigator, 'hardwareConcurrency', {{ get: () => {} }});\n\
             Object.defineProperty(navigator, 'maxTouchPoints', {{ get: () => {} }});\n\
             {device_memory_line}\n\
             Object.defineProperty(screen, 'width', {{ get: () => {} }});\n\
             Object.defineProperty(screen, 'height', {{ get: () => {} }});\n\
             Object.defineProperty(window, 'devicePixelRatio', {{ get: () => {} }});\n\
             }})();",
            self.hardware.hardware_concurrency,
            self.hardware.max_touch_points,
            self.viewport.width,
            self.viewport.height,
            self.viewport.device_scale_factor,
        )
    }

    /// Return compact metadata for JSON fetch receipts.
    pub fn metadata(&self) -> PersonaMetadata {
        let audit = self.audit();
        self.metadata_from_audit(&audit)
    }

    /// Return compact metadata using an already-computed [`PersonaAuditReport`].
    pub fn metadata_from_audit(&self, audit: &PersonaAuditReport) -> PersonaMetadata {
        PersonaMetadata {
            id: self.id.clone(),
            browser_family: self.browser_family,
            browser_version: self.browser_version.clone(),
            os_family: self.os_family,
            tls_profile: self.tls_profile.clone(),
            http2_profile: self.http2_profile.clone(),
            timezone: self.timezone.clone(),
            locale: self.locale.clone(),
            consistent: audit.consistent,
            error_count: audit.error_count,
            warning_count: audit.warning_count,
        }
    }

    /// Validate cross-layer consistency of this persona definition.
    pub fn audit(&self) -> PersonaAuditReport {
        let mut issues = Vec::new();
        let major = major_version(&self.browser_version);

        // 1. User-Agent <-> Browser family & major version
        self.check_ua_browser(&major, &mut issues);

        // 2. User-Agent <-> OS family
        self.check_ua_os(&mut issues);

        // 3. TLS impersonation profile <-> Browser family & major version
        self.check_tls_profile(&major, &mut issues);

        // 4. HTTP/2 profile <-> Browser family
        let expected_h2 = self.browser_family.expected_http2_profile();
        if !self.http2_profile.eq_ignore_ascii_case(expected_h2) {
            issues.push(PersonaIssue {
                code: "http2_browser_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "browser_family".into(),
                layer_b: "http2_profile".into(),
                message: format!(
                    "browser '{}' expects HTTP/2 profile '{expected_h2}', got '{}'",
                    self.browser_family.as_str(),
                    self.http2_profile
                ),
                hint: format!("Set http2_profile to '{expected_h2}'"),
            });
        }

        // 5. Client Hints <-> Browser family, OS family, and major version
        self.check_client_hints(&major, &mut issues);

        // 6. Locale <-> Accept-Language & Timezone
        self.check_locale_and_timezone(&mut issues);

        // 7. Hardware & OS fonts <-> OS family & Browser family
        self.check_hardware_and_fonts(&mut issues);

        // 8. Viewport geometry
        if self.viewport.width < 320
            || self.viewport.height < 240
            || !self.viewport.device_scale_factor.is_finite()
            || self.viewport.device_scale_factor <= 0.0
        {
            issues.push(PersonaIssue {
                code: "viewport_invalid".into(),
                severity: PersonaSeverity::Error,
                layer_a: "viewport".into(),
                layer_b: "browser".into(),
                message: format!(
                    "invalid viewport {}x{} @ {}x",
                    self.viewport.width, self.viewport.height, self.viewport.device_scale_factor
                ),
                hint: "Use realistic dimensions (e.g. 1920x1080 @ 1.0 or 1440x900 @ 2.0)".into(),
            });
        }

        // 9. Cross-layer HTTP header coherence (UA <-> Sec-CH-UA* <-> Accept-Language)
        self.check_http_header_coherence(&mut issues);

        self.build_report(issues)
    }

    /// Audit actual HTTP headers observed by a local echo/observation server
    /// against this persona definition.
    pub fn audit_observed_headers(&self, observed: &[(String, String)]) -> PersonaAuditReport {
        let mut issues = Vec::new();
        let find_header = |target: &str| -> Option<&str> {
            observed
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(target))
                .map(|(_, v)| v.as_str())
        };

        // User-Agent
        match find_header("user-agent") {
            Some(ua) if ua == self.user_agent => {}
            Some(ua) => issues.push(PersonaIssue {
                code: "observed_ua_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "persona.user_agent".into(),
                layer_b: "observed.user-agent".into(),
                message: format!(
                    "observed User-Agent '{}' does not match persona '{}'",
                    ua, self.user_agent
                ),
                hint: "Ensure persona.apply_to_http_request runs without conflicting UA overrides"
                    .into(),
            }),
            None => issues.push(PersonaIssue {
                code: "observed_ua_missing".into(),
                severity: PersonaSeverity::Error,
                layer_a: "persona.user_agent".into(),
                layer_b: "observed.user-agent".into(),
                message: "observed request did not include a User-Agent header".into(),
                hint: "Apply persona headers before sending the HTTP request".into(),
            }),
        }

        // Accept-Language
        match find_header("accept-language") {
            Some(al) if al.eq_ignore_ascii_case(&self.accept_language) => {}
            Some(al) => issues.push(PersonaIssue {
                code: "observed_accept_language_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "persona.accept_language".into(),
                layer_b: "observed.accept-language".into(),
                message: format!(
                    "observed Accept-Language '{}' does not match persona '{}'",
                    al, self.accept_language
                ),
                hint: "Align Accept-Language with the active persona locale".into(),
            }),
            None => issues.push(PersonaIssue {
                code: "observed_accept_language_missing".into(),
                severity: PersonaSeverity::Warning,
                layer_a: "persona.accept_language".into(),
                layer_b: "observed.accept-language".into(),
                message: "observed request did not include an Accept-Language header".into(),
                hint: "Apply persona headers before sending the HTTP request".into(),
            }),
        }

        // Client Hints
        if let Some(expected_hints) = &self.client_hints {
            for (name, expected_val) in [
                ("sec-ch-ua", expected_hints.sec_ch_ua.as_str()),
                ("sec-ch-ua-mobile", expected_hints.sec_ch_ua_mobile.as_str()),
                (
                    "sec-ch-ua-platform",
                    expected_hints.sec_ch_ua_platform.as_str(),
                ),
            ] {
                match find_header(name) {
                    Some(actual) if actual == expected_val => {}
                    Some(actual) => issues.push(PersonaIssue {
                        code: "observed_client_hints_mismatch".into(),
                        severity: PersonaSeverity::Error,
                        layer_a: format!("persona.{name}"),
                        layer_b: format!("observed.{name}"),
                        message: format!(
                            "observed {name} '{actual}' does not match persona '{expected_val}'"
                        ),
                        hint: "Ensure transport impersonate profile matches persona browser/OS"
                            .into(),
                    }),
                    None => issues.push(PersonaIssue {
                        code: "observed_client_hints_missing".into(),
                        severity: PersonaSeverity::Warning,
                        layer_a: format!("persona.{name}"),
                        layer_b: format!("observed.{name}"),
                        message: format!("observed request omitted expected {name} header"),
                        hint: "Apply persona Client Hints headers on Chromium personas".into(),
                    }),
                }
            }
        } else {
            for forbidden in ["sec-ch-ua", "sec-ch-ua-mobile", "sec-ch-ua-platform"] {
                if let Some(val) = find_header(forbidden) {
                    issues.push(PersonaIssue {
                        code: "observed_client_hints_leaked".into(),
                        severity: PersonaSeverity::Error,
                        layer_a: "browser_family".into(),
                        layer_b: format!("observed.{forbidden}"),
                        message: format!(
                            "{} persona leaked forbidden header {forbidden}: '{val}'",
                            self.browser_family.as_str()
                        ),
                        hint: "Use a matching non-Chromium TLS/impersonate profile and strip Sec-CH-UA headers".into(),
                    });
                }
            }
        }

        // Cross-check observed headers for internal coherence (UA <-> Sec-CH-UA* <-> Accept-Language).
        let coherence = rustscrapling_http::validate_header_coherence(
            observed,
            Some(&self.locale),
            Some(self.is_mobile()),
        );
        for finding in coherence.issues {
            let code = format!("observed_{}", finding.code);
            if !issues.iter().any(|existing| existing.code == code) {
                issues.push(PersonaIssue {
                    code,
                    severity: PersonaSeverity::Error,
                    layer_a: "observed.headers".into(),
                    layer_b: "persona".into(),
                    message: finding.message,
                    hint: "Keep observed User-Agent, Sec-CH-UA*, and Accept-Language coherent with the active persona".into(),
                });
            }
        }

        self.build_report(issues)
    }

    fn check_ua_browser(&self, major: &str, issues: &mut Vec<PersonaIssue>) {
        let ua = &self.user_agent;
        let ok = match self.browser_family {
            BrowserFamily::Chrome => {
                ua.contains(&format!("Chrome/{major}."))
                    && !ua.contains("Edg/")
                    && !ua.contains("Firefox/")
            }
            BrowserFamily::Edge => ua.contains(&format!("Edg/{major}.")) && ua.contains("Chrome/"),
            BrowserFamily::Firefox => {
                ua.contains(&format!("Firefox/{major}.")) && !ua.contains("Chrome/")
            }
            BrowserFamily::Safari => {
                ua.contains("Safari/")
                    && ua.contains(&format!("Version/{major}"))
                    && !ua.contains("Chrome/")
                    && !ua.contains("Firefox/")
            }
        };
        if !ok {
            issues.push(PersonaIssue {
                code: "ua_browser_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "browser_family".into(),
                layer_b: "user_agent".into(),
                message: format!(
                    "User-Agent does not match {} major version {major}: '{ua}'",
                    self.browser_family.as_str()
                ),
                hint: "Align user_agent with browser_family and browser_version".into(),
            });
        }
    }

    fn check_ua_os(&self, issues: &mut Vec<PersonaIssue>) {
        let ua = &self.user_agent;
        let ok = match self.os_family {
            OsFamily::Windows => ua.contains("Windows NT"),
            OsFamily::MacOs => ua.contains("Macintosh") || ua.contains("Mac OS X"),
            OsFamily::Linux => ua.contains("Linux") && !ua.contains("Android"),
            OsFamily::Android => ua.contains("Android"),
        };
        if !ok {
            issues.push(PersonaIssue {
                code: "ua_os_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "os_family".into(),
                layer_b: "user_agent".into(),
                message: format!(
                    "User-Agent OS token contradicts os_family '{}': '{ua}'",
                    self.os_family.as_str()
                ),
                hint: "Ensure User-Agent platform token matches os_family".into(),
            });
        }
    }

    fn check_tls_profile(&self, major: &str, issues: &mut Vec<PersonaIssue>) {
        let normalized_tls = normalize_profile_key(&self.tls_profile);
        let expected_prefix = self.browser_family.as_str();
        if !normalized_tls.starts_with(expected_prefix) {
            issues.push(PersonaIssue {
                code: "tls_browser_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "browser_family".into(),
                layer_b: "tls_profile".into(),
                message: format!(
                    "browser '{}' contradicts TLS impersonation profile '{}'",
                    self.browser_family.as_str(),
                    self.tls_profile
                ),
                hint: format!(
                    "Use a '{expected_prefix}_<version>' TLS profile matching browser_family"
                ),
            });
            return;
        }
        let tls_digits: String = normalized_tls
            .strip_prefix(expected_prefix)
            .unwrap_or("")
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !tls_digits.is_empty() && tls_digits != major {
            issues.push(PersonaIssue {
                code: "tls_version_drift".into(),
                severity: PersonaSeverity::Warning,
                layer_a: "browser_version".into(),
                layer_b: "tls_profile".into(),
                message: format!(
                    "TLS profile '{}' targets major version {tls_digits}, but browser_version is {}",
                    self.tls_profile, self.browser_version
                ),
                hint: format!("Align tls_profile version with browser major {major}"),
            });
        }
    }

    fn check_client_hints(&self, major: &str, issues: &mut Vec<PersonaIssue>) {
        if !self.browser_family.supports_client_hints() {
            if self.client_hints.is_some() {
                issues.push(PersonaIssue {
                    code: "client_hints_forbidden".into(),
                    severity: PersonaSeverity::Error,
                    layer_a: "browser_family".into(),
                    layer_b: "client_hints".into(),
                    message: format!(
                        "{} does not emit Sec-CH-UA Client Hints headers, but client_hints is set",
                        self.browser_family.as_str()
                    ),
                    hint: "Set client_hints to null for Firefox and Safari personas".into(),
                });
            }
            return;
        }
        let Some(hints) = &self.client_hints else {
            issues.push(PersonaIssue {
                code: "client_hints_missing".into(),
                severity: PersonaSeverity::Warning,
                layer_a: "browser_family".into(),
                layer_b: "client_hints".into(),
                message: format!(
                    "{} persona omits Sec-CH-UA Client Hints headers",
                    self.browser_family.as_str()
                ),
                hint: "Populate client_hints matching browser_version and os_family".into(),
            });
            return;
        };

        let expected_platform = self.os_family.sec_ch_ua_platform();
        if hints.sec_ch_ua_platform != expected_platform {
            issues.push(PersonaIssue {
                code: "client_hints_platform_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "os_family".into(),
                layer_b: "client_hints.sec_ch_ua_platform".into(),
                message: format!(
                    "Sec-CH-UA-Platform '{}' contradicts os_family '{}' (expected {expected_platform})",
                    hints.sec_ch_ua_platform,
                    self.os_family.as_str()
                ),
                hint: format!("Set sec_ch_ua_platform to {expected_platform}"),
            });
        }

        let version_token = format!("v=\"{major}\"");
        if !hints.sec_ch_ua.contains(&version_token) {
            issues.push(PersonaIssue {
                code: "client_hints_version_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "browser_version".into(),
                layer_b: "client_hints.sec_ch_ua".into(),
                message: format!(
                    "Sec-CH-UA '{}' does not match browser major version {major}",
                    hints.sec_ch_ua
                ),
                hint: format!("Include {version_token} in sec_ch_ua"),
            });
        }

        let mobile_trimmed = hints.sec_ch_ua_mobile.trim();
        let is_mobile = match mobile_trimmed {
            "?1" => true,
            "?0" => false,
            _ => {
                issues.push(PersonaIssue {
                    code: "client_hints_mobile_invalid".into(),
                    severity: PersonaSeverity::Error,
                    layer_a: "client_hints.sec_ch_ua_mobile".into(),
                    layer_b: "user_agent".into(),
                    message: format!(
                        "Sec-CH-UA-Mobile must be '?0' or '?1', got '{}'",
                        hints.sec_ch_ua_mobile
                    ),
                    hint: "Set sec_ch_ua_mobile to '?0' (desktop) or '?1' (mobile)".into(),
                });
                false
            }
        };

        let ua_mobile = rustscrapling_http::infer_ua_mobile(&self.user_agent);
        if (mobile_trimmed == "?0" || mobile_trimmed == "?1") && is_mobile != ua_mobile {
            issues.push(PersonaIssue {
                code: "client_hints_mobile_ua_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "client_hints.sec_ch_ua_mobile".into(),
                layer_b: "user_agent".into(),
                message: format!(
                    "Sec-CH-UA-Mobile ('{}') contradicts {} User-Agent",
                    hints.sec_ch_ua_mobile,
                    if ua_mobile { "mobile" } else { "desktop" }
                ),
                hint: "Align sec_ch_ua_mobile with mobile/desktop User-Agent tokens".into(),
            });
        }

        if mobile_trimmed == "?1" && self.viewport.width >= 1200 {
            issues.push(PersonaIssue {
                code: "client_hints_mobile_viewport_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "client_hints.sec_ch_ua_mobile".into(),
                layer_b: "viewport".into(),
                message: format!(
                    "mobile Sec-CH-UA-Mobile ('?1') paired with desktop viewport {}x{}",
                    self.viewport.width, self.viewport.height
                ),
                hint: "Use a mobile viewport width (< 1200px, e.g. 412x915) for mobile personas"
                    .into(),
            });
        } else if mobile_trimmed == "?0" && self.viewport.width < 600 {
            issues.push(PersonaIssue {
                code: "client_hints_mobile_viewport_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "client_hints.sec_ch_ua_mobile".into(),
                layer_b: "viewport".into(),
                message: format!(
                    "desktop Sec-CH-UA-Mobile ('?0') paired with mobile viewport {}x{}",
                    self.viewport.width, self.viewport.height
                ),
                hint: "Use a desktop viewport width (>= 600px) or set sec_ch_ua_mobile to '?1'"
                    .into(),
            });
        }

        if !is_mobile && self.hardware.max_touch_points > 5 {
            issues.push(PersonaIssue {
                code: "mobile_touch_mismatch".into(),
                severity: PersonaSeverity::Warning,
                layer_a: "client_hints.sec_ch_ua_mobile".into(),
                layer_b: "hardware.max_touch_points".into(),
                message: format!(
                    "desktop Sec-CH-UA-Mobile ('{}') paired with high max_touch_points ({})",
                    hints.sec_ch_ua_mobile, self.hardware.max_touch_points
                ),
                hint: "Use max_touch_points 0 for desktop personas".into(),
            });
        } else if is_mobile && self.hardware.max_touch_points == 0 {
            issues.push(PersonaIssue {
                code: "mobile_touch_mismatch".into(),
                severity: PersonaSeverity::Warning,
                layer_a: "client_hints.sec_ch_ua_mobile".into(),
                layer_b: "hardware.max_touch_points".into(),
                message: "mobile Sec-CH-UA-Mobile ('?1') paired with max_touch_points 0".into(),
                hint: "Use max_touch_points >= 1 (e.g. 5) for mobile personas".into(),
            });
        }
    }

    fn check_http_header_coherence(&self, issues: &mut Vec<PersonaIssue>) {
        let mut pairs = vec![
            ("User-Agent".to_owned(), self.user_agent.clone()),
            ("Accept-Language".to_owned(), self.accept_language.clone()),
        ];
        if let Some(hints) = &self.client_hints {
            pairs.push(("Sec-CH-UA".to_owned(), hints.sec_ch_ua.clone()));
            pairs.push((
                "Sec-CH-UA-Mobile".to_owned(),
                hints.sec_ch_ua_mobile.clone(),
            ));
            pairs.push((
                "Sec-CH-UA-Platform".to_owned(),
                hints.sec_ch_ua_platform.clone(),
            ));
        }
        let expected_mobile = self.os_family.is_mobile();
        let report = rustscrapling_http::validate_header_coherence(
            &pairs,
            Some(&self.locale),
            Some(expected_mobile),
        );
        for finding in report.issues {
            // Avoid duplicating issues already emitted by dedicated persona checks.
            let already_covered = match finding.code.as_str() {
                "sec_ch_ua_on_non_chromium" => {
                    issues.iter().any(|i| i.code == "client_hints_forbidden")
                }
                "sec_ch_ua_version_mismatch" | "sec_ch_ua_edge_version_mismatch" => issues
                    .iter()
                    .any(|i| i.code == "client_hints_version_mismatch"),
                "sec_ch_ua_platform_mismatch" => issues
                    .iter()
                    .any(|i| i.code == "client_hints_platform_mismatch"),
                "sec_ch_ua_mobile_invalid" => issues
                    .iter()
                    .any(|i| i.code == "client_hints_mobile_invalid"),
                "sec_ch_ua_mobile_ua_mismatch" => issues
                    .iter()
                    .any(|i| i.code == "client_hints_mobile_ua_mismatch"),
                "sec_ch_ua_mobile_viewport_mismatch" => issues
                    .iter()
                    .any(|i| i.code == "client_hints_mobile_viewport_mismatch"),
                "accept_language_locale_mismatch" => issues
                    .iter()
                    .any(|i| i.code == "accept_language_locale_mismatch"),
                "accept_language_region_mismatch" => issues
                    .iter()
                    .any(|i| i.code == "accept_language_region_mismatch"),
                _ => false,
            };
            if !already_covered {
                issues.push(PersonaIssue {
                    code: finding.code,
                    severity: PersonaSeverity::Error,
                    layer_a: "http_headers".into(),
                    layer_b: "persona".into(),
                    message: finding.message,
                    hint: "Align User-Agent, Sec-CH-UA*, and Accept-Language with persona OS, browser version, mobile class, and locale".into(),
                });
            }
        }
    }

    fn check_locale_and_timezone(&self, issues: &mut Vec<PersonaIssue>) {
        let normalized_locale = normalize_locale(&self.locale);
        let locale_lang = primary_lang(&normalized_locale);
        let nav_langs = navigator_languages_from_accept_language(&self.accept_language);
        let al_primary = nav_langs.first().map(|s| primary_lang(s)).unwrap_or("");

        if al_primary.is_empty() || !al_primary.eq_ignore_ascii_case(locale_lang) {
            issues.push(PersonaIssue {
                code: "accept_language_locale_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "locale".into(),
                layer_b: "accept_language".into(),
                message: format!(
                    "Accept-Language '{}' primary language '{}' does not match locale '{}'",
                    self.accept_language, al_primary, self.locale
                ),
                hint: format!(
                    "Set accept_language to '{}'",
                    accept_language_for_locale(&normalized_locale)
                ),
            });
        } else if let (Some(loc_cc), Some(al_cc)) = (
            locale_region(&normalized_locale),
            nav_langs.first().and_then(|s| locale_region(s)),
        ) {
            if !loc_cc.eq_ignore_ascii_case(al_cc) {
                issues.push(PersonaIssue {
                    code: "accept_language_region_mismatch".into(),
                    severity: PersonaSeverity::Error,
                    layer_a: "locale".into(),
                    layer_b: "accept_language".into(),
                    message: format!(
                        "Accept-Language '{}' primary region '{}' contradicts locale '{}' (region '{}')",
                        self.accept_language, al_cc, self.locale, loc_cc
                    ),
                    hint: format!(
                        "Set accept_language to '{}'",
                        accept_language_for_locale(&normalized_locale)
                    ),
                });
            }
        }

        if let (Some(tz_cc), Some(loc_cc)) = (
            country_for_timezone(&self.timezone),
            locale_region(&normalized_locale),
        ) {
            if !tz_cc.eq_ignore_ascii_case(loc_cc) {
                issues.push(PersonaIssue {
                    code: "timezone_locale_mismatch".into(),
                    severity: PersonaSeverity::Warning,
                    layer_a: "timezone".into(),
                    layer_b: "locale".into(),
                    message: format!(
                        "timezone '{}' (country {tz_cc}) does not match locale '{}' (region {loc_cc})",
                        self.timezone, self.locale
                    ),
                    hint: "Align timezone and locale to the same country/region".into(),
                });
            }
        }
    }

    fn check_hardware_and_fonts(&self, issues: &mut Vec<PersonaIssue>) {
        if !self
            .os_family
            .valid_navigator_platforms()
            .iter()
            .any(|p| *p == self.hardware.platform)
        {
            issues.push(PersonaIssue {
                code: "hardware_platform_os_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer_a: "os_family".into(),
                layer_b: "hardware.platform".into(),
                message: format!(
                    "navigator.platform '{}' does not match os_family '{}' (expected one of {:?})",
                    self.hardware.platform,
                    self.os_family.as_str(),
                    self.os_family.valid_navigator_platforms()
                ),
                hint: format!(
                    "Set hardware.platform to '{}'",
                    self.os_family.valid_navigator_platforms()[0]
                ),
            });
        }

        if !self.browser_family.supports_client_hints() && self.hardware.device_memory_gb.is_some()
        {
            issues.push(PersonaIssue {
                code: "device_memory_unsupported_browser".into(),
                severity: PersonaSeverity::Warning,
                layer_a: "browser_family".into(),
                layer_b: "hardware.device_memory_gb".into(),
                message: format!(
                    "{} does not expose navigator.deviceMemory, but device_memory_gb is set",
                    self.browser_family.as_str()
                ),
                hint: "Set hardware.device_memory_gb to null for Firefox and Safari".into(),
            });
        }

        // Check OS-exclusive fonts
        for font in &self.fonts {
            let lower = font.to_ascii_lowercase();
            let font_os = if lower.contains("segoe ui") || lower.contains("meiryo") {
                Some(OsFamily::Windows)
            } else if lower.contains("sf pro")
                || lower.contains("hiragino")
                || lower.contains("apple ")
                || lower == "helvetica neue"
            {
                Some(OsFamily::MacOs)
            } else if lower.contains("dejavu") || lower.contains("ubuntu") {
                Some(OsFamily::Linux)
            } else {
                None
            };
            if let Some(expected_os) = font_os {
                if expected_os != self.os_family {
                    issues.push(PersonaIssue {
                        code: "os_font_mismatch".into(),
                        severity: PersonaSeverity::Warning,
                        layer_a: "os_family".into(),
                        layer_b: "fonts".into(),
                        message: format!(
                            "font '{font}' is native to '{}' but persona os_family is '{}'",
                            expected_os.as_str(),
                            self.os_family.as_str()
                        ),
                        hint: format!(
                            "Use native {} fonts in persona.fonts",
                            self.os_family.as_str()
                        ),
                    });
                }
            }
        }
    }

    fn build_report(&self, issues: Vec<PersonaIssue>) -> PersonaAuditReport {
        let error_count = issues
            .iter()
            .filter(|i| i.severity == PersonaSeverity::Error)
            .count();
        let warning_count = issues
            .iter()
            .filter(|i| i.severity == PersonaSeverity::Warning)
            .count();
        PersonaAuditReport {
            persona_id: self.id.clone(),
            ok: error_count == 0,
            consistent: error_count == 0 && warning_count == 0,
            error_count,
            warning_count,
            issues,
            layers: PersonaLayerSummary {
                browser: format!("{} {}", self.browser_family.as_str(), self.browser_version),
                os: format!("{} {}", self.os_family.as_str(), self.os_version),
                tls_profile: self.tls_profile.clone(),
                http2_profile: self.http2_profile.clone(),
                timezone: self.timezone.clone(),
                locale: self.locale.clone(),
                client_hints_present: self.client_hints.is_some(),
                viewport: format!(
                    "{}x{}@{}x",
                    self.viewport.width, self.viewport.height, self.viewport.device_scale_factor
                ),
            },
        }
    }

    fn chrome_win_en() -> Self {
        Self {
            id: "chrome_win_en".into(),
            browser_family: BrowserFamily::Chrome,
            browser_version: "149.0.0.0".into(),
            os_family: OsFamily::Windows,
            os_version: "10.0".into(),
            user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36".into(),
            client_hints: Some(ClientHints {
                sec_ch_ua: "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"".into(),
                sec_ch_ua_mobile: "?0".into(),
                sec_ch_ua_platform: "\"Windows\"".into(),
                sec_ch_ua_platform_version: Some("\"15.0.0\"".into()),
            }),
            locale: "en-US".into(),
            accept_language: "en-US,en;q=0.9".into(),
            timezone: "America/New_York".into(),
            tls_profile: "chrome_149".into(),
            http2_profile: "chromium_h2".into(),
            header_order: BrowserFamily::Chrome.canonical_header_order(),
            viewport: Viewport {
                width: 1920,
                height: 1080,
                device_scale_factor: 1.0,
            },
            fonts: vec![
                "Segoe UI".into(),
                "Arial".into(),
                "Consolas".into(),
                "Times New Roman".into(),
            ],
            hardware: HardwareSignals {
                platform: "Win32".into(),
                hardware_concurrency: 8,
                device_memory_gb: Some(8),
                max_touch_points: 0,
            },
        }
    }

    fn chrome_mac_ja() -> Self {
        Self {
            id: "chrome_mac_ja".into(),
            browser_family: BrowserFamily::Chrome,
            browser_version: "149.0.0.0".into(),
            os_family: OsFamily::MacOs,
            os_version: "15.0".into(),
            user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36".into(),
            client_hints: Some(ClientHints {
                sec_ch_ua: "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"".into(),
                sec_ch_ua_mobile: "?0".into(),
                sec_ch_ua_platform: "\"macOS\"".into(),
                sec_ch_ua_platform_version: Some("\"15.0.0\"".into()),
            }),
            locale: "ja-JP".into(),
            accept_language: "ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7".into(),
            timezone: "Asia/Tokyo".into(),
            tls_profile: "chrome_149".into(),
            http2_profile: "chromium_h2".into(),
            header_order: BrowserFamily::Chrome.canonical_header_order(),
            viewport: Viewport {
                width: 1440,
                height: 900,
                device_scale_factor: 2.0,
            },
            fonts: vec![
                "SF Pro Text".into(),
                "Hiragino Sans".into(),
                "Helvetica Neue".into(),
                "Menlo".into(),
            ],
            hardware: HardwareSignals {
                platform: "MacIntel".into(),
                hardware_concurrency: 8,
                device_memory_gb: Some(8),
                max_touch_points: 0,
            },
        }
    }

    fn chrome_linux_en() -> Self {
        Self {
            id: "chrome_linux_en".into(),
            browser_family: BrowserFamily::Chrome,
            browser_version: "149.0.0.0".into(),
            os_family: OsFamily::Linux,
            os_version: "6.8".into(),
            user_agent: "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36".into(),
            client_hints: Some(ClientHints {
                sec_ch_ua: "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"".into(),
                sec_ch_ua_mobile: "?0".into(),
                sec_ch_ua_platform: "\"Linux\"".into(),
                sec_ch_ua_platform_version: Some("\"6.8.0\"".into()),
            }),
            locale: "en-US".into(),
            accept_language: "en-US,en;q=0.9".into(),
            timezone: "America/New_York".into(),
            tls_profile: "chrome_149".into(),
            http2_profile: "chromium_h2".into(),
            header_order: BrowserFamily::Chrome.canonical_header_order(),
            viewport: Viewport {
                width: 1920,
                height: 1080,
                device_scale_factor: 1.0,
            },
            fonts: vec![
                "Noto Sans".into(),
                "DejaVu Sans".into(),
                "Liberation Sans".into(),
            ],
            hardware: HardwareSignals {
                platform: "Linux x86_64".into(),
                hardware_concurrency: 8,
                device_memory_gb: Some(8),
                max_touch_points: 0,
            },
        }
    }

    fn chrome_android_en() -> Self {
        Self {
            id: "chrome_android_en".into(),
            browser_family: BrowserFamily::Chrome,
            browser_version: "149.0.0.0".into(),
            os_family: OsFamily::Android,
            os_version: "14.0".into(),
            user_agent: "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Mobile Safari/537.36".into(),
            client_hints: Some(ClientHints {
                sec_ch_ua: "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"".into(),
                sec_ch_ua_mobile: "?1".into(),
                sec_ch_ua_platform: "\"Android\"".into(),
                sec_ch_ua_platform_version: Some("\"14.0.0\"".into()),
            }),
            locale: "en-US".into(),
            accept_language: "en-US,en;q=0.9".into(),
            timezone: "America/New_York".into(),
            tls_profile: "chrome_149".into(),
            http2_profile: "chromium_h2".into(),
            header_order: BrowserFamily::Chrome.canonical_header_order(),
            viewport: Viewport {
                width: 412,
                height: 915,
                device_scale_factor: 2.625,
            },
            fonts: vec![
                "Roboto".into(),
                "Noto Sans".into(),
                "Droid Sans".into(),
            ],
            hardware: HardwareSignals {
                platform: "Linux armv8l".into(),
                hardware_concurrency: 8,
                device_memory_gb: Some(8),
                max_touch_points: 5,
            },
        }
    }

    fn firefox_linux_en() -> Self {
        Self {
            id: "firefox_linux_en".into(),
            browser_family: BrowserFamily::Firefox,
            browser_version: "151.0".into(),
            os_family: OsFamily::Linux,
            os_version: "6.8".into(),
            user_agent: "Mozilla/5.0 (X11; Linux x86_64; rv:151.0) Gecko/20100101 Firefox/151.0"
                .into(),
            client_hints: None,
            locale: "en-US".into(),
            accept_language: "en-US,en;q=0.9".into(),
            timezone: "America/New_York".into(),
            tls_profile: "firefox_151".into(),
            http2_profile: "gecko_h2".into(),
            header_order: BrowserFamily::Firefox.canonical_header_order(),
            viewport: Viewport {
                width: 1920,
                height: 1080,
                device_scale_factor: 1.0,
            },
            fonts: vec![
                "Noto Sans".into(),
                "DejaVu Sans".into(),
                "Liberation Serif".into(),
            ],
            hardware: HardwareSignals {
                platform: "Linux x86_64".into(),
                hardware_concurrency: 8,
                device_memory_gb: None,
                max_touch_points: 0,
            },
        }
    }

    fn safari_mac_en() -> Self {
        Self {
            id: "safari_mac_en".into(),
            browser_family: BrowserFamily::Safari,
            browser_version: "26.0".into(),
            os_family: OsFamily::MacOs,
            os_version: "15.0".into(),
            user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15".into(),
            client_hints: None,
            locale: "en-US".into(),
            accept_language: "en-US,en;q=0.9".into(),
            timezone: "America/Los_Angeles".into(),
            tls_profile: "safari_26".into(),
            http2_profile: "webkit_h2".into(),
            header_order: BrowserFamily::Safari.canonical_header_order(),
            viewport: Viewport {
                width: 1440,
                height: 900,
                device_scale_factor: 2.0,
            },
            fonts: vec![
                "SF Pro Text".into(),
                "Helvetica Neue".into(),
                "Menlo".into(),
            ],
            hardware: HardwareSignals {
                platform: "MacIntel".into(),
                hardware_concurrency: 8,
                device_memory_gb: None,
                max_touch_points: 0,
            },
        }
    }

    fn edge_win_en() -> Self {
        Self {
            id: "edge_win_en".into(),
            browser_family: BrowserFamily::Edge,
            browser_version: "148.0.0.0".into(),
            os_family: OsFamily::Windows,
            os_version: "10.0".into(),
            user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.0.0 Safari/537.36 Edg/148.0.0.0".into(),
            client_hints: Some(ClientHints {
                sec_ch_ua: "\"Chromium\";v=\"148\", \"Not:A-Brand\";v=\"24\", \"Microsoft Edge\";v=\"148\"".into(),
                sec_ch_ua_mobile: "?0".into(),
                sec_ch_ua_platform: "\"Windows\"".into(),
                sec_ch_ua_platform_version: Some("\"15.0.0\"".into()),
            }),
            locale: "en-US".into(),
            accept_language: "en-US,en;q=0.9".into(),
            timezone: "America/New_York".into(),
            tls_profile: "edge_148".into(),
            http2_profile: "chromium_h2".into(),
            header_order: BrowserFamily::Edge.canonical_header_order(),
            viewport: Viewport {
                width: 1920,
                height: 1080,
                device_scale_factor: 1.0,
            },
            fonts: vec![
                "Segoe UI".into(),
                "Arial".into(),
                "Consolas".into(),
            ],
            hardware: HardwareSignals {
                platform: "Win32".into(),
                hardware_concurrency: 8,
                device_memory_gb: Some(8),
                max_touch_points: 0,
            },
        }
    }
}

/// Compare a failed persona against a reference (succeeding) persona to produce
/// signal-level attribution evidence for learning/diagnostics.
pub fn diff_personas(failed: &Persona, reference: &Persona) -> Vec<PersonaSignalDiff> {
    let mut diffs = Vec::new();
    let mut push_if_diff = |signal: &str, a: String, b: String| {
        if a != b {
            diffs.push(PersonaSignalDiff {
                signal: signal.to_owned(),
                failed_value: a,
                reference_value: b,
            });
        }
    };
    push_if_diff(
        "browser_family",
        failed.browser_family.as_str().to_owned(),
        reference.browser_family.as_str().to_owned(),
    );
    push_if_diff(
        "browser_version",
        failed.browser_version.clone(),
        reference.browser_version.clone(),
    );
    push_if_diff(
        "os_family",
        failed.os_family.as_str().to_owned(),
        reference.os_family.as_str().to_owned(),
    );
    push_if_diff(
        "tls_profile",
        failed.tls_profile.clone(),
        reference.tls_profile.clone(),
    );
    push_if_diff(
        "http2_profile",
        failed.http2_profile.clone(),
        reference.http2_profile.clone(),
    );
    push_if_diff(
        "user_agent",
        failed.user_agent.clone(),
        reference.user_agent.clone(),
    );
    push_if_diff(
        "client_hints",
        failed
            .client_hints
            .as_ref()
            .map(|c| format!("{} | {}", c.sec_ch_ua, c.sec_ch_ua_platform))
            .unwrap_or_else(|| "none".into()),
        reference
            .client_hints
            .as_ref()
            .map(|c| format!("{} | {}", c.sec_ch_ua, c.sec_ch_ua_platform))
            .unwrap_or_else(|| "none".into()),
    );
    push_if_diff(
        "timezone",
        failed.timezone.clone(),
        reference.timezone.clone(),
    );
    push_if_diff("locale", failed.locale.clone(), reference.locale.clone());
    push_if_diff(
        "accept_language",
        failed.accept_language.clone(),
        reference.accept_language.clone(),
    );
    push_if_diff(
        "viewport",
        format!(
            "{}x{}@{}x",
            failed.viewport.width, failed.viewport.height, failed.viewport.device_scale_factor
        ),
        format!(
            "{}x{}@{}x",
            reference.viewport.width,
            reference.viewport.height,
            reference.viewport.device_scale_factor
        ),
    );
    push_if_diff(
        "hardware.platform",
        failed.hardware.platform.clone(),
        reference.hardware.platform.clone(),
    );
    diffs
}

fn normalize_preset_key(raw: &str) -> String {
    raw.trim().to_ascii_lowercase().replace('-', "_")
}

fn normalize_profile_key(raw: &str) -> String {
    raw.trim()
        .bytes()
        .filter(|b| *b != b'_' && *b != b'-')
        .map(|b| b.to_ascii_lowercase() as char)
        .collect()
}

fn major_version(version: &str) -> String {
    version
        .trim()
        .split('.')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned()
}

fn primary_lang(tag: &str) -> &str {
    tag.split('-').next().unwrap_or("").trim()
}

fn locale_region(locale: &str) -> Option<&str> {
    let last = locale.rsplit('-').next()?;
    if last.len() == 2 && last.bytes().all(|b| b.is_ascii_alphabetic()) {
        Some(last)
    } else {
        None
    }
}

fn set_header_ci(request: &mut HttpRequest, canonical_name: &str, value: &str) {
    remove_header_ci(request, canonical_name);
    request
        .headers
        .insert(canonical_name.to_owned(), value.to_owned());
}

fn remove_header_ci(request: &mut HttpRequest, name: &str) {
    let existing: Vec<String> = request
        .headers
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(name))
        .cloned()
        .collect();
    for key in existing {
        request.headers.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_builtin_presets_are_fully_consistent() {
        for &name in Persona::preset_names() {
            let persona = Persona::preset(name).expect("builtin preset");
            let report = persona.audit();
            assert!(
                report.ok && report.consistent,
                "preset '{name}' had consistency issues: {:?}",
                report.issues
            );
            assert_eq!(report.error_count, 0);
            assert_eq!(report.warning_count, 0);
        }
    }

    #[test]
    fn preset_lookup_accepts_hyphen_and_case_aliases() {
        assert_eq!(
            Persona::preset("Chrome-Mac-JA").unwrap().id,
            "chrome_mac_ja"
        );
        assert_eq!(Persona::preset("chrome_jp").unwrap().id, "chrome_mac_ja");
        assert_eq!(Persona::preset("FIREFOX").unwrap().id, "firefox_linux_en");
        assert!(Persona::preset("does_not_exist").is_err());
    }

    #[test]
    fn detects_tls_and_http2_contradictions() {
        let mut p = Persona::preset("chrome_win_en").unwrap();
        p.tls_profile = "firefox_151".into();
        p.http2_profile = "gecko_h2".into();
        let report = p.audit();
        assert!(!report.ok);
        assert!(!report.consistent);
        assert!(report
            .issues
            .iter()
            .any(|i| i.code == "tls_browser_mismatch"));
        assert!(report
            .issues
            .iter()
            .any(|i| i.code == "http2_browser_mismatch"));
    }

    #[test]
    fn detects_timezone_locale_and_accept_language_contradictions() {
        let mut p = Persona::preset("chrome_mac_ja").unwrap();
        p.locale = "en-US".into();
        // accept_language is still ja-JP, timezone is still Asia/Tokyo
        let report = p.audit();
        assert!(!report.ok);
        assert!(report
            .issues
            .iter()
            .any(|i| i.code == "accept_language_locale_mismatch"));
        assert!(report
            .issues
            .iter()
            .any(|i| i.code == "timezone_locale_mismatch"));
    }

    #[test]
    fn detects_os_font_hardware_and_client_hints_contradictions() {
        let mut firefox = Persona::preset("firefox_linux_en").unwrap();
        firefox.client_hints = Some(ClientHints {
            sec_ch_ua: "\"Chromium\";v=\"149\"".into(),
            sec_ch_ua_mobile: "?0".into(),
            sec_ch_ua_platform: "\"Linux\"".into(),
            sec_ch_ua_platform_version: None,
        });
        firefox.hardware.platform = "Win32".into();
        firefox.fonts.push("Segoe UI".into());
        let report = firefox.audit();
        assert!(!report.ok);
        assert!(report
            .issues
            .iter()
            .any(|i| i.code == "client_hints_forbidden"));
        assert!(report
            .issues
            .iter()
            .any(|i| i.code == "hardware_platform_os_mismatch"));
        assert!(report.issues.iter().any(|i| i.code == "os_font_mismatch"));
    }

    #[test]
    fn apply_to_http_request_sets_and_cleans_headers_per_family() {
        let chrome = Persona::preset("chrome_mac_ja").unwrap();
        let mut req = HttpRequest::get("https://example.com/");
        chrome.apply_to_http_request(&mut req);
        assert_eq!(req.headers.get("User-Agent"), Some(&chrome.user_agent));
        assert_eq!(
            req.headers.get("Accept-Language"),
            Some(&chrome.accept_language)
        );
        assert_eq!(
            req.headers.get("Sec-CH-UA-Platform").map(String::as_str),
            Some("\"macOS\"")
        );

        let firefox = Persona::preset("firefox_linux_en").unwrap();
        firefox.apply_to_http_request(&mut req);
        assert_eq!(req.headers.get("User-Agent"), Some(&firefox.user_agent));
        assert!(!req.headers.contains_key("Sec-CH-UA"));
        assert!(!req.headers.contains_key("Sec-CH-UA-Platform"));
    }

    #[test]
    fn audit_observed_headers_catches_leaks_and_mismatches() {
        let firefox = Persona::preset("firefox_linux_en").unwrap();
        let observed_clean = vec![
            ("user-agent".into(), firefox.user_agent.clone()),
            ("accept-language".into(), firefox.accept_language.clone()),
        ];
        let clean_report = firefox.audit_observed_headers(&observed_clean);
        assert!(clean_report.ok && clean_report.consistent);

        let observed_leaky = vec![
            ("user-agent".into(), firefox.user_agent.clone()),
            ("accept-language".into(), "ja-JP,ja;q=0.9".into()),
            ("sec-ch-ua".into(), "\"Chromium\";v=\"149\"".into()),
        ];
        let leaky_report = firefox.audit_observed_headers(&observed_leaky);
        assert!(!leaky_report.ok);
        assert!(leaky_report
            .issues
            .iter()
            .any(|i| i.code == "observed_accept_language_mismatch"));
        assert!(leaky_report
            .issues
            .iter()
            .any(|i| i.code == "observed_client_hints_leaked"));
    }

    #[test]
    fn browser_init_script_and_diff_personas_are_deterministic() {
        let mac = Persona::preset("chrome_mac_ja").unwrap();
        let script = mac.browser_init_script();
        assert!(script.contains("\"ja-JP\""));
        assert!(script.contains("\"MacIntel\""));
        assert!(script.contains("1440"));

        let win = Persona::preset("chrome_win_en").unwrap();
        let diffs = diff_personas(&mac, &win);
        assert!(diffs.iter().any(|d| d.signal == "os_family"));
        assert!(diffs.iter().any(|d| d.signal == "timezone"));
        assert!(diffs.iter().any(|d| d.signal == "locale"));
    }

    #[test]
    fn coherent_headers_and_validate_coherence_pass_across_all_desktop_and_mobile_presets() {
        for &name in Persona::preset_names() {
            let persona = Persona::preset(name).expect("builtin preset");
            let report = persona.validate_coherence();
            assert!(
                report.ok && report.consistent,
                "preset '{name}' failed coherence: {:?}",
                report.issues
            );
            let headers = persona
                .coherent_headers()
                .unwrap_or_else(|r| panic!("preset '{name}' coherent_headers failed: {r:?}"));
            let fp = persona.to_fingerprint_profile();
            let fp_report = fp.validate_coherence(&headers, Some(persona.is_mobile()));
            assert!(
                fp_report.ok,
                "preset '{name}' headers failed FingerprintProfile coherence: {:?}",
                fp_report.issues
            );
            let observed_report = persona.audit_observed_headers(&headers);
            assert!(
                observed_report.ok && observed_report.consistent,
                "preset '{name}' observed audit failed: {:?}",
                observed_report.issues
            );
        }

        // Verify mobile Android preset specifically.
        let android = Persona::preset("chrome_android_en").unwrap();
        assert!(android.is_mobile());
        let headers = android.coherent_headers().unwrap();
        assert!(headers
            .iter()
            .any(|(k, v)| k == "Sec-CH-UA-Platform" && v == "\"Android\""));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "Sec-CH-UA-Mobile" && v == "?1"));
    }

    #[test]
    fn validate_coherence_catches_version_platform_mobile_viewport_and_region_drift() {
        // 1. Mobile Sec-CH-UA-Mobile with desktop UA & desktop viewport
        let mut p = Persona::preset("chrome_win_en").unwrap();
        p.client_hints.as_mut().unwrap().sec_ch_ua_mobile = "?1".into();
        let r = p.validate_coherence();
        assert!(!r.ok);
        assert!(r
            .issues
            .iter()
            .any(|i| i.code == "client_hints_mobile_ua_mismatch"));
        assert!(r
            .issues
            .iter()
            .any(|i| i.code == "client_hints_mobile_viewport_mismatch"));
        assert!(p.coherent_headers().is_err());

        // 2. Desktop Sec-CH-UA-Mobile on mobile Android preset + wrong platform + stale Sec-CH-UA version
        let mut mobile = Persona::preset("chrome_android_en").unwrap();
        mobile.client_hints.as_mut().unwrap().sec_ch_ua =
            "\"Chromium\";v=\"131\", \"Google Chrome\";v=\"131\"".into();
        mobile.client_hints.as_mut().unwrap().sec_ch_ua_platform = "\"Linux\"".into();
        mobile.client_hints.as_mut().unwrap().sec_ch_ua_mobile = "?0".into();
        let r = mobile.validate_coherence();
        assert!(!r.ok);
        assert!(r
            .issues
            .iter()
            .any(|i| i.code == "client_hints_version_mismatch"));
        assert!(r
            .issues
            .iter()
            .any(|i| i.code == "client_hints_platform_mismatch"));
        assert!(r
            .issues
            .iter()
            .any(|i| i.code == "client_hints_mobile_ua_mismatch"));
        assert!(r
            .issues
            .iter()
            .any(|i| i.code == "client_hints_mobile_viewport_mismatch"));

        // 3. Conflicting default Accept-Language region (en-US when locale is en-GB)
        let mut uk = Persona::preset("chrome_win_en").unwrap();
        uk.locale = "en-GB".into();
        uk.timezone = "Europe/London".into();
        // accept_language is still "en-US,en;q=0.9"
        let r = uk.validate_coherence();
        assert!(!r.ok);
        assert!(r
            .issues
            .iter()
            .any(|i| i.code == "accept_language_region_mismatch"));
    }
}
