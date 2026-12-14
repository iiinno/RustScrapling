//! Shared fingerprint / geo-locale alignment across HTTP, browser, and CLI tiers (#137).
//!
//! - Direct connections (no proxy) derive a consistent `(timezone, locale, Accept-Language)`
//!   triple from OS / environment settings (`TZ`, `/etc/timezone`, `/etc/localtime`,
//!   `LC_ALL`, `LC_MESSAGES`, `LANG`).
//! - Proxied connections resolve the egress country, timezone, and locale via a local
//!   offline GeoIP CIDR lookup (optional user-provided CSV database via `--geoip-db` or
//!   `RUSTSCRAPLING_GEOIP_DB`, backed by a built-in lightweight offline IPv4/IPv6 table).
//!   External IP-lookup HTTP requests are **never** made.
//! - Explicit user overrides (`--timezone`, `--locale`, `--accept-language`, or an
//!   explicit `Accept-Language` request header) always take precedence.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

use rustscrapling_http::HttpRequest;
use serde::{Deserialize, Serialize};
use url::Url;

/// Environment variable pointing to an optional local offline GeoIP CSV file.
pub const GEOIP_DB_ENV: &str = "RUSTSCRAPLING_GEOIP_DB";

/// Resolved geo-locale fingerprint applied consistently to HTTP and browser tiers.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct FingerprintProfile {
    /// IANA timezone ID (e.g. `"Asia/Tokyo"`, `"America/New_York"`, `"UTC"`).
    pub timezone: String,
    /// BCP 47 locale tag (e.g. `"ja-JP"`, `"en-US"`, `"de-DE"`).
    pub locale: String,
    /// HTTP `Accept-Language` header value (e.g. `"ja-JP,ja;q=0.9,en-US;q=0.8,en;q=0.7"`).
    pub accept_language: String,
    /// ISO 3166-1 alpha-2 country code of the egress (e.g. `"JP"`, `"US"`),
    /// or `None` when unknown.
    pub egress_country: Option<String>,
}

/// Compact metadata emitted under `"fingerprint"` in fetch and CLI JSON output.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct FingerprintMetadata {
    pub timezone: String,
    pub locale: String,
    pub egress_country: Option<String>,
}

/// Explicit caller overrides that always take precedence over OS or GeoIP derivation.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct FingerprintOverrides {
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub accept_language: Option<String>,
    /// Optional path to a local offline GeoIP CSV file (`cidr,country[,timezone[,locale]]`).
    /// Falls back to `RUSTSCRAPLING_GEOIP_DB` when `None`.
    pub geoip_db_path: Option<PathBuf>,
}

/// Snapshot of OS/environment timezone and locale inputs.
/// Injectable so unit tests remain 100% deterministic regardless of host locale.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct OsEnvironment {
    pub tz: Option<String>,
    pub etc_timezone: Option<String>,
    pub localtime_target: Option<String>,
    pub lc_all: Option<String>,
    pub lc_messages: Option<String>,
    pub lang: Option<String>,
}

impl OsEnvironment {
    /// Read timezone and locale hints from the current host environment and filesystem.
    pub fn from_system() -> Self {
        Self {
            tz: std::env::var("TZ").ok(),
            etc_timezone: std::fs::read_to_string("/etc/timezone").ok(),
            localtime_target: std::fs::read_link("/etc/localtime")
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
            lc_all: std::env::var("LC_ALL").ok(),
            lc_messages: std::env::var("LC_MESSAGES").ok(),
            lang: std::env::var("LANG").ok(),
        }
    }
}

/// Result of an offline GeoIP lookup.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ResolvedGeoIp {
    pub country: String,
    pub timezone: String,
    pub locale: String,
    pub accept_language: String,
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct CidrEntry {
    prefix: CidrPrefix,
    country: String,
    timezone: Option<String>,
    locale: Option<String>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum CidrPrefix {
    V4 { network: u32, prefix_len: u8 },
    V6 { network: u128, prefix_len: u8 },
}

impl CidrPrefix {
    fn parse(raw: &str) -> Option<Self> {
        let (addr_str, len_str) = raw.trim().split_once('/')?;
        let prefix_len: u8 = len_str.trim().parse().ok()?;
        let addr: IpAddr = addr_str.trim().parse().ok()?;
        match addr {
            IpAddr::V4(v4) if prefix_len <= 32 => {
                let mask = ipv4_mask(prefix_len);
                Some(Self::V4 {
                    network: u32::from(v4) & mask,
                    prefix_len,
                })
            }
            IpAddr::V6(v6) if prefix_len <= 128 => {
                let mask = ipv6_mask(prefix_len);
                Some(Self::V6 {
                    network: u128::from(v6) & mask,
                    prefix_len,
                })
            }
            _ => None,
        }
    }

    fn matches(&self, ip: IpAddr) -> bool {
        match (*self, ip) {
            (
                Self::V4 {
                    network,
                    prefix_len,
                },
                IpAddr::V4(v4),
            ) => (u32::from(v4) & ipv4_mask(prefix_len)) == network,
            (
                Self::V6 {
                    network,
                    prefix_len,
                },
                IpAddr::V6(v6),
            ) => (u128::from(v6) & ipv6_mask(prefix_len)) == network,
            (
                Self::V4 {
                    network,
                    prefix_len,
                },
                IpAddr::V6(v6),
            ) => v6
                .to_ipv4_mapped()
                .is_some_and(|v4| (u32::from(v4) & ipv4_mask(prefix_len)) == network),
            _ => false,
        }
    }

    fn prefix_len(&self) -> u8 {
        match *self {
            Self::V4 { prefix_len, .. } | Self::V6 { prefix_len, .. } => prefix_len,
        }
    }
}

fn ipv4_mask(prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len)
    }
}

fn ipv6_mask(prefix_len: u8) -> u128 {
    if prefix_len == 0 {
        0
    } else {
        u128::MAX << (128 - prefix_len)
    }
}

/// Offline CIDR-to-country/timezone/locale resolver.
///
/// Combines optional user-supplied CSV entries (checked first by longest prefix match)
/// with a built-in lightweight offline CIDR table derived from public RIR delegations.
#[derive(Debug, Clone, Default)]
pub struct OfflineGeoIp {
    custom_entries: Vec<CidrEntry>,
}

impl OfflineGeoIp {
    /// Create a resolver backed only by the built-in lightweight offline CIDR table.
    pub fn builtin() -> Self {
        Self::default()
    }

    /// Parse a local offline GeoIP CSV/TSV database.
    ///
    /// Format per line (blank lines and `#` comments ignored; optional header row skipped):
    /// `cidr,country_code[,timezone[,locale]]`
    pub fn from_csv_str(content: &str) -> Result<Self, String> {
        let mut custom_entries = Vec::new();
        for (line_no, raw_line) in content.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let sep = if line.contains('\t') && !line.contains(',') {
                '\t'
            } else {
                ','
            };
            let cols: Vec<&str> = line.split(sep).map(str::trim).collect();
            if cols.len() < 2 {
                return Err(format!(
                    "GeoIP DB line {}: expected at least 2 columns (cidr,country_code)",
                    line_no + 1
                ));
            }
            if custom_entries.is_empty()
                && (cols[0].eq_ignore_ascii_case("cidr")
                    || cols[0].eq_ignore_ascii_case("network")
                    || cols[0].eq_ignore_ascii_case("prefix"))
            {
                continue;
            }
            let prefix = CidrPrefix::parse(cols[0]).ok_or_else(|| {
                format!("GeoIP DB line {}: invalid CIDR '{}'", line_no + 1, cols[0])
            })?;
            let country = cols[1].to_ascii_uppercase();
            if country.len() != 2 || !country.bytes().all(|b| b.is_ascii_alphabetic()) {
                return Err(format!(
                    "GeoIP DB line {}: invalid ISO-3166-1 alpha-2 country code '{}'",
                    line_no + 1,
                    cols[1]
                ));
            }
            let timezone = cols
                .get(2)
                .copied()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let locale = cols
                .get(3)
                .copied()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(normalize_locale);
            custom_entries.push(CidrEntry {
                prefix,
                country,
                timezone,
                locale,
            });
        }
        Ok(Self { custom_entries })
    }

    /// Load a local offline GeoIP CSV/TSV file from disk.
    pub fn from_csv_file(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("reading GeoIP DB '{}': {e}", path.display()))?;
        Self::from_csv_str(&content)
    }

    /// Look up an IP address offline without making any network calls.
    pub fn lookup(&self, ip: IpAddr) -> Option<ResolvedGeoIp> {
        // 1. Check custom DB entries first (longest prefix match).
        if let Some(entry) = self
            .custom_entries
            .iter()
            .filter(|e| e.prefix.matches(ip))
            .max_by_key(|e| e.prefix.prefix_len())
        {
            let defaults = country_defaults(&entry.country);
            let timezone = entry
                .timezone
                .clone()
                .unwrap_or_else(|| defaults.timezone.to_owned());
            let locale = entry
                .locale
                .clone()
                .unwrap_or_else(|| defaults.locale.to_owned());
            let accept_language = accept_language_for_locale(&locale);
            return Some(ResolvedGeoIp {
                country: entry.country.clone(),
                timezone,
                locale,
                accept_language,
            });
        }

        // 2. Fall back to the built-in lightweight offline CIDR table (longest prefix match).
        let cc = match ip {
            IpAddr::V4(v4) => lookup_builtin_v4(v4),
            IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .and_then(lookup_builtin_v4)
                .or_else(|| lookup_builtin_v6(v6)),
        }?;
        let defaults = country_defaults(cc);
        Some(ResolvedGeoIp {
            country: cc.to_owned(),
            timezone: defaults.timezone.to_owned(),
            locale: defaults.locale.to_owned(),
            accept_language: accept_language_for_locale(defaults.locale),
        })
    }

    /// Extract the host from a proxy URL and perform an offline GeoIP lookup if it is an IP literal.
    pub fn lookup_proxy(&self, proxy_url: &str) -> Option<ResolvedGeoIp> {
        let host = extract_proxy_host(proxy_url)?;
        let ip: IpAddr = host.parse().ok()?;
        self.lookup(ip)
    }
}

impl FingerprintProfile {
    /// Resolve a consistent fingerprint using the host OS environment and optional
    /// local offline GeoIP database (`overrides.geoip_db_path` or `RUSTSCRAPLING_GEOIP_DB`).
    ///
    /// Never makes external network requests.
    pub fn resolve(proxy: Option<&str>, overrides: &FingerprintOverrides) -> Self {
        let env = OsEnvironment::from_system();
        let db_path = overrides
            .geoip_db_path
            .clone()
            .or_else(|| std::env::var_os(GEOIP_DB_ENV).map(PathBuf::from));
        let geoip = db_path
            .as_deref()
            .and_then(|path| OfflineGeoIp::from_csv_file(path).ok())
            .unwrap_or_else(OfflineGeoIp::builtin);
        Self::resolve_with_env(proxy, overrides, &env, &geoip)
    }

    /// Deterministic resolution with explicit OS environment and offline GeoIP resolver.
    pub fn resolve_with_env(
        proxy: Option<&str>,
        overrides: &FingerprintOverrides,
        env: &OsEnvironment,
        geoip: &OfflineGeoIp,
    ) -> Self {
        let proxy_trimmed = proxy.map(str::trim).filter(|s| !s.is_empty());
        let mut profile = match proxy_trimmed {
            Some(proxy_url) => match geoip.lookup_proxy(proxy_url) {
                Some(geo) => Self {
                    timezone: geo.timezone,
                    locale: geo.locale,
                    accept_language: geo.accept_language,
                    egress_country: Some(geo.country),
                },
                // When proxied through an unmapped IP or hostname, avoid leaking
                // the local host's real timezone/locale.
                None => Self {
                    timezone: "UTC".to_owned(),
                    locale: "en-US".to_owned(),
                    accept_language: accept_language_for_locale("en-US"),
                    egress_country: None,
                },
            },
            None => derive_from_os(env),
        };

        // Explicit user overrides always take precedence.
        if let Some(tz) = overrides
            .timezone
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            profile.timezone = tz.to_owned();
        }
        if let Some(loc) = overrides
            .locale
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let normalized = normalize_locale(loc);
            profile.locale = normalized.clone();
            if overrides
                .accept_language
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .is_none()
            {
                profile.accept_language = accept_language_for_locale(&normalized);
            }
        }
        if let Some(al) = overrides
            .accept_language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            profile.accept_language = al.to_owned();
        }

        profile
    }

    /// Return the metadata object emitted in fetch and CLI JSON output.
    pub fn metadata(&self) -> FingerprintMetadata {
        FingerprintMetadata {
            timezone: self.timezone.clone(),
            locale: self.locale.clone(),
            egress_country: self.egress_country.clone(),
        }
    }

    /// Apply `Accept-Language` to an outgoing `HttpRequest` unless the caller
    /// already supplied an explicit `Accept-Language` header (case-insensitive).
    pub fn apply_to_http_request(&self, request: &mut HttpRequest) {
        let already_set = request
            .headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("accept-language"));
        if !already_set && !self.accept_language.is_empty() {
            request
                .headers
                .insert("Accept-Language".to_owned(), self.accept_language.clone());
        }
    }

    /// Return the ordered `navigator.languages` list corresponding to `self.accept_language`.
    pub fn navigator_languages(&self) -> Vec<String> {
        navigator_languages_from_accept_language(&self.accept_language)
    }

    /// Validate that outgoing or observed HTTP headers are coherent with this
    /// fingerprint profile's locale and optional mobile device class (#393).
    pub fn validate_coherence(
        &self,
        headers: &[(String, String)],
        expected_mobile: Option<bool>,
    ) -> rustscrapling_http::HeaderCoherenceReport {
        rustscrapling_http::validate_header_coherence(headers, Some(&self.locale), expected_mobile)
    }
}

/// Derive a consistent `(timezone, locale, Accept-Language, egress_country)` from OS settings.
pub fn derive_from_os(env: &OsEnvironment) -> FingerprintProfile {
    let os_tz = parse_os_timezone(env);
    let os_locale = parse_os_locale(env);

    let (timezone, locale, egress_country) = match (os_tz, os_locale) {
        (Some(tz), Some(loc)) => {
            let country = region_from_locale(&loc)
                .map(str::to_owned)
                .or_else(|| country_for_timezone(&tz).map(str::to_owned));
            (tz, loc, country)
        }
        (Some(tz), None) => {
            if let Some(cc) = country_for_timezone(&tz) {
                let d = country_defaults(cc);
                (tz, d.locale.to_owned(), Some(cc.to_owned()))
            } else {
                (tz, "en-US".to_owned(), None)
            }
        }
        (None, Some(loc)) => {
            if let Some(cc) = region_from_locale(&loc).map(str::to_owned) {
                let d = country_defaults(&cc);
                (d.timezone.to_owned(), loc, Some(cc))
            } else {
                ("UTC".to_owned(), loc, None)
            }
        }
        (None, None) => ("UTC".to_owned(), "en-US".to_owned(), None),
    };

    let accept_language = accept_language_for_locale(&locale);
    FingerprintProfile {
        timezone,
        locale,
        accept_language,
        egress_country,
    }
}

fn parse_os_timezone(env: &OsEnvironment) -> Option<String> {
    if let Some(tz) = env.tz.as_deref().and_then(clean_timezone_value) {
        return Some(tz);
    }
    if let Some(tz) = env
        .etc_timezone
        .as_deref()
        .and_then(|s| s.lines().next())
        .and_then(clean_timezone_value)
    {
        return Some(tz);
    }
    if let Some(target) = env.localtime_target.as_deref() {
        if let Some((_, suffix)) = target.rsplit_once("zoneinfo/") {
            if let Some(tz) = clean_timezone_value(suffix) {
                return Some(tz);
            }
        }
    }
    None
}

fn clean_timezone_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches(':');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_owned())
}

fn parse_os_locale(env: &OsEnvironment) -> Option<String> {
    for candidate in [
        env.lc_all.as_deref(),
        env.lc_messages.as_deref(),
        env.lang.as_deref(),
    ] {
        let Some(raw) = candidate.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let base = raw
            .split('@')
            .next()
            .unwrap_or(raw)
            .split('.')
            .next()
            .unwrap_or(raw)
            .trim();
        if base.is_empty() || base.eq_ignore_ascii_case("C") || base.eq_ignore_ascii_case("POSIX") {
            continue;
        }
        return Some(normalize_locale(base));
    }
    None
}

/// Normalize a POSIX or BCP 47 locale tag into canonical `ll-RR` form (e.g. `ja_JP.UTF-8` -> `ja-JP`).
pub fn normalize_locale(raw: &str) -> String {
    let base = raw
        .trim()
        .split('@')
        .next()
        .unwrap_or("")
        .split('.')
        .next()
        .unwrap_or("")
        .replace('_', "-");
    let parts: Vec<&str> = base.split('-').filter(|p| !p.is_empty()).collect();
    match parts.as_slice() {
        [] => "en-US".to_owned(),
        [lang] => default_locale_for_language(&lang.to_ascii_lowercase()).to_owned(),
        [lang, region] => format!(
            "{}-{}",
            lang.to_ascii_lowercase(),
            region.to_ascii_uppercase()
        ),
        [lang, script, region, ..] if script.len() == 4 => {
            let mut s = script.to_ascii_lowercase();
            if let Some(first) = s.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            format!(
                "{}-{}-{}",
                lang.to_ascii_lowercase(),
                s,
                region.to_ascii_uppercase()
            )
        }
        [lang, second, ..] => format!(
            "{}-{}",
            lang.to_ascii_lowercase(),
            second.to_ascii_uppercase()
        ),
    }
}

fn default_locale_for_language(lang: &str) -> &'static str {
    match lang {
        "ja" => "ja-JP",
        "en" => "en-US",
        "de" => "de-DE",
        "fr" => "fr-FR",
        "es" => "es-ES",
        "it" => "it-IT",
        "pt" => "pt-BR",
        "nl" => "nl-NL",
        "ko" => "ko-KR",
        "zh" => "zh-CN",
        "sv" => "sv-SE",
        "pl" => "pl-PL",
        "ru" => "ru-RU",
        "tr" => "tr-TR",
        "id" => "id-ID",
        "th" => "th-TH",
        "vi" => "vi-VN",
        "hi" => "hi-IN",
        "ar" => "ar-AE",
        "he" => "he-IL",
        "fi" => "fi-FI",
        "nb" | "no" => "nb-NO",
        "da" => "da-DK",
        "cs" => "cs-CZ",
        _ => "en-US",
    }
}

fn region_from_locale(locale: &str) -> Option<&str> {
    let last = locale.rsplit('-').next()?;
    if last.len() == 2 && last.bytes().all(|b| b.is_ascii_alphabetic()) {
        Some(last)
    } else {
        None
    }
}

/// Build a realistic, consistent `Accept-Language` header from a BCP 47 locale tag.
pub fn accept_language_for_locale(locale: &str) -> String {
    let normalized = normalize_locale(locale);
    let primary_lang = normalized
        .split('-')
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase();
    if primary_lang == "en" {
        format!("{normalized},en;q=0.9")
    } else {
        format!("{normalized},{primary_lang};q=0.9,en-US;q=0.8,en;q=0.7")
    }
}

/// Parse an `Accept-Language` header into the ordered `navigator.languages` list
/// (stripping `;q=...` quality parameters and deduplicating).
pub fn navigator_languages_from_accept_language(accept_language: &str) -> Vec<String> {
    let mut out = Vec::new();
    for item in accept_language.split(',') {
        let tag = item.split(';').next().unwrap_or("").trim();
        if !tag.is_empty() && tag != "*" && !out.iter().any(|existing| existing == tag) {
            out.push(tag.to_owned());
        }
    }
    out
}

/// Extract the host (without port, brackets, or credentials) from a proxy URL.
pub fn extract_proxy_host(proxy_url: &str) -> Option<String> {
    let trimmed = proxy_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = if trimmed.contains("://") {
        Url::parse(trimmed).ok()?
    } else {
        Url::parse(&format!("http://{trimmed}")).ok()?
    };
    let host = parsed.host_str()?;
    Some(
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned(),
    )
}

#[derive(Clone, Copy)]
struct CountryDefaults {
    timezone: &'static str,
    locale: &'static str,
}

fn country_defaults(country_code: &str) -> CountryDefaults {
    match country_code.to_ascii_uppercase().as_str() {
        "JP" => CountryDefaults {
            timezone: "Asia/Tokyo",
            locale: "ja-JP",
        },
        "US" => CountryDefaults {
            timezone: "America/New_York",
            locale: "en-US",
        },
        "GB" | "UK" => CountryDefaults {
            timezone: "Europe/London",
            locale: "en-GB",
        },
        "DE" => CountryDefaults {
            timezone: "Europe/Berlin",
            locale: "de-DE",
        },
        "FR" => CountryDefaults {
            timezone: "Europe/Paris",
            locale: "fr-FR",
        },
        "NL" => CountryDefaults {
            timezone: "Europe/Amsterdam",
            locale: "nl-NL",
        },
        "SG" => CountryDefaults {
            timezone: "Asia/Singapore",
            locale: "en-SG",
        },
        "AU" => CountryDefaults {
            timezone: "Australia/Sydney",
            locale: "en-AU",
        },
        "CA" => CountryDefaults {
            timezone: "America/Toronto",
            locale: "en-CA",
        },
        "KR" => CountryDefaults {
            timezone: "Asia/Seoul",
            locale: "ko-KR",
        },
        "BR" => CountryDefaults {
            timezone: "America/Sao_Paulo",
            locale: "pt-BR",
        },
        "IN" => CountryDefaults {
            timezone: "Asia/Kolkata",
            locale: "en-IN",
        },
        "SE" => CountryDefaults {
            timezone: "Europe/Stockholm",
            locale: "sv-SE",
        },
        "CH" => CountryDefaults {
            timezone: "Europe/Zurich",
            locale: "de-CH",
        },
        "IT" => CountryDefaults {
            timezone: "Europe/Rome",
            locale: "it-IT",
        },
        "ES" => CountryDefaults {
            timezone: "Europe/Madrid",
            locale: "es-ES",
        },
        "PL" => CountryDefaults {
            timezone: "Europe/Warsaw",
            locale: "pl-PL",
        },
        "IE" => CountryDefaults {
            timezone: "Europe/Dublin",
            locale: "en-IE",
        },
        "FI" => CountryDefaults {
            timezone: "Europe/Helsinki",
            locale: "fi-FI",
        },
        "NO" => CountryDefaults {
            timezone: "Europe/Oslo",
            locale: "nb-NO",
        },
        "DK" => CountryDefaults {
            timezone: "Europe/Copenhagen",
            locale: "da-DK",
        },
        "AT" => CountryDefaults {
            timezone: "Europe/Vienna",
            locale: "de-AT",
        },
        "BE" => CountryDefaults {
            timezone: "Europe/Brussels",
            locale: "nl-BE",
        },
        "CZ" => CountryDefaults {
            timezone: "Europe/Prague",
            locale: "cs-CZ",
        },
        "PT" => CountryDefaults {
            timezone: "Europe/Lisbon",
            locale: "pt-PT",
        },
        "TW" => CountryDefaults {
            timezone: "Asia/Taipei",
            locale: "zh-TW",
        },
        "HK" => CountryDefaults {
            timezone: "Asia/Hong_Kong",
            locale: "zh-HK",
        },
        "CN" => CountryDefaults {
            timezone: "Asia/Shanghai",
            locale: "zh-CN",
        },
        "NZ" => CountryDefaults {
            timezone: "Pacific/Auckland",
            locale: "en-NZ",
        },
        "MX" => CountryDefaults {
            timezone: "America/Mexico_City",
            locale: "es-MX",
        },
        "ZA" => CountryDefaults {
            timezone: "Africa/Johannesburg",
            locale: "en-ZA",
        },
        "IL" => CountryDefaults {
            timezone: "Asia/Jerusalem",
            locale: "he-IL",
        },
        "AE" => CountryDefaults {
            timezone: "Asia/Dubai",
            locale: "ar-AE",
        },
        "TR" => CountryDefaults {
            timezone: "Europe/Istanbul",
            locale: "tr-TR",
        },
        "ID" => CountryDefaults {
            timezone: "Asia/Jakarta",
            locale: "id-ID",
        },
        "TH" => CountryDefaults {
            timezone: "Asia/Bangkok",
            locale: "th-TH",
        },
        "VN" => CountryDefaults {
            timezone: "Asia/Ho_Chi_Minh",
            locale: "vi-VN",
        },
        _ => CountryDefaults {
            timezone: "UTC",
            locale: "en-US",
        },
    }
}

/// Map common IANA timezone IDs to their ISO 3166-1 alpha-2 country code.
pub fn country_for_timezone(tz: &str) -> Option<&'static str> {
    match tz {
        "Asia/Tokyo" | "Japan" => Some("JP"),
        "America/New_York"
        | "America/Chicago"
        | "America/Denver"
        | "America/Los_Angeles"
        | "America/Phoenix"
        | "America/Anchorage"
        | "Pacific/Honolulu"
        | "US/Eastern"
        | "US/Central"
        | "US/Mountain"
        | "US/Pacific" => Some("US"),
        "Europe/London" | "GB" => Some("GB"),
        "Europe/Berlin" => Some("DE"),
        "Europe/Paris" => Some("FR"),
        "Europe/Amsterdam" => Some("NL"),
        "Asia/Singapore" => Some("SG"),
        "Australia/Sydney" | "Australia/Melbourne" | "Australia/Brisbane" | "Australia/Perth" => {
            Some("AU")
        }
        "America/Toronto" | "America/Vancouver" | "America/Montreal" => Some("CA"),
        "Asia/Seoul" => Some("KR"),
        "America/Sao_Paulo" => Some("BR"),
        "Asia/Kolkata" | "Asia/Calcutta" => Some("IN"),
        "Europe/Stockholm" => Some("SE"),
        "Europe/Zurich" => Some("CH"),
        "Europe/Rome" => Some("IT"),
        "Europe/Madrid" => Some("ES"),
        "Europe/Warsaw" => Some("PL"),
        "Europe/Dublin" => Some("IE"),
        "Europe/Helsinki" => Some("FI"),
        "Europe/Oslo" => Some("NO"),
        "Europe/Copenhagen" => Some("DK"),
        "Europe/Vienna" => Some("AT"),
        "Europe/Brussels" => Some("BE"),
        "Europe/Prague" => Some("CZ"),
        "Europe/Lisbon" => Some("PT"),
        "Asia/Taipei" => Some("TW"),
        "Asia/Hong_Kong" => Some("HK"),
        "Asia/Shanghai" => Some("CN"),
        "Pacific/Auckland" => Some("NZ"),
        "America/Mexico_City" => Some("MX"),
        "Africa/Johannesburg" => Some("ZA"),
        "Asia/Jerusalem" => Some("IL"),
        "Asia/Dubai" => Some("AE"),
        "Europe/Istanbul" => Some("TR"),
        "Asia/Jakarta" => Some("ID"),
        "Asia/Bangkok" => Some("TH"),
        "Asia/Ho_Chi_Minh" => Some("VN"),
        _ => None,
    }
}

/// Lightweight built-in offline IPv4 CIDR-to-country table derived from public RIR
/// delegation records (APNIC, ARIN, RIPE NCC, LACNIC). For comprehensive global
/// coverage, load a local CSV database via `--geoip-db` or `RUSTSCRAPLING_GEOIP_DB`
/// (see `docs/GEOIP.md`).
const BUILTIN_IPV4_CIDRS: &[([u8; 4], u8, &str)] = &[
    // Japan (APNIC / JPNIC)
    ([1, 0, 16, 0], 20, "JP"),
    ([14, 8, 0, 0], 13, "JP"),
    ([27, 80, 0, 0], 12, "JP"),
    ([106, 128, 0, 0], 10, "JP"),
    ([126, 0, 0, 0], 8, "JP"),
    ([133, 0, 0, 0], 8, "JP"),
    ([153, 120, 0, 0], 13, "JP"),
    ([210, 128, 0, 0], 11, "JP"),
    // United States (ARIN)
    ([3, 0, 0, 0], 8, "US"),
    ([4, 0, 0, 0], 8, "US"),
    ([8, 0, 0, 0], 8, "US"),
    ([12, 0, 0, 0], 8, "US"),
    ([13, 0, 0, 0], 8, "US"),
    ([15, 0, 0, 0], 8, "US"),
    ([17, 0, 0, 0], 8, "US"),
    ([23, 0, 0, 0], 8, "US"),
    ([34, 0, 0, 0], 8, "US"),
    ([35, 0, 0, 0], 8, "US"),
    ([44, 0, 0, 0], 8, "US"),
    ([52, 0, 0, 0], 8, "US"),
    ([54, 0, 0, 0], 8, "US"),
    ([64, 0, 0, 0], 8, "US"),
    ([66, 0, 0, 0], 8, "US"),
    ([72, 0, 0, 0], 8, "US"),
    ([98, 0, 0, 0], 8, "US"),
    ([104, 16, 0, 0], 12, "US"),
    ([142, 250, 0, 0], 15, "US"),
    ([172, 217, 0, 0], 16, "US"),
    ([198, 41, 0, 0], 16, "US"),
    ([208, 67, 220, 0], 22, "US"),
    // United Kingdom (RIPE NCC)
    ([2, 16, 0, 0], 13, "GB"),
    ([5, 64, 0, 0], 13, "GB"),
    ([25, 0, 0, 0], 8, "GB"),
    ([51, 140, 0, 0], 14, "GB"),
    ([81, 128, 0, 0], 10, "GB"),
    ([86, 0, 0, 0], 11, "GB"),
    ([194, 72, 0, 0], 14, "GB"),
    // Germany (RIPE NCC)
    ([2, 200, 0, 0], 13, "DE"),
    ([5, 83, 0, 0], 16, "DE"),
    ([46, 5, 0, 0], 16, "DE"),
    ([78, 46, 0, 0], 15, "DE"),
    ([80, 128, 0, 0], 11, "DE"),
    ([88, 198, 0, 0], 16, "DE"),
    ([91, 0, 0, 0], 10, "DE"),
    ([138, 201, 0, 0], 16, "DE"),
    ([176, 9, 0, 0], 16, "DE"),
    ([195, 145, 0, 0], 16, "DE"),
    // France (RIPE NCC)
    ([2, 0, 0, 0], 12, "FR"),
    ([51, 15, 0, 0], 16, "FR"),
    ([51, 38, 0, 0], 16, "FR"),
    ([51, 68, 0, 0], 16, "FR"),
    ([80, 11, 0, 0], 16, "FR"),
    ([82, 64, 0, 0], 13, "FR"),
    ([90, 0, 0, 0], 10, "FR"),
    ([163, 172, 0, 0], 16, "FR"),
    ([195, 154, 0, 0], 16, "FR"),
    // Netherlands (RIPE NCC)
    ([5, 255, 64, 0], 18, "NL"),
    ([31, 149, 0, 0], 16, "NL"),
    ([77, 160, 0, 0], 12, "NL"),
    ([82, 161, 0, 0], 16, "NL"),
    ([84, 80, 0, 0], 12, "NL"),
    ([94, 208, 0, 0], 12, "NL"),
    ([145, 0, 0, 0], 16, "NL"),
    ([185, 107, 56, 0], 22, "NL"),
    // Singapore (APNIC)
    ([1, 32, 0, 0], 16, "SG"),
    ([43, 224, 0, 0], 15, "SG"),
    ([103, 6, 148, 0], 22, "SG"),
    ([116, 14, 0, 0], 15, "SG"),
    ([118, 189, 0, 0], 16, "SG"),
    ([121, 6, 0, 0], 15, "SG"),
    ([175, 156, 0, 0], 16, "SG"),
    ([202, 166, 0, 0], 16, "SG"),
    // Australia (APNIC)
    ([1, 120, 0, 0], 13, "AU"),
    ([14, 200, 0, 0], 14, "AU"),
    ([27, 32, 0, 0], 14, "AU"),
    ([49, 176, 0, 0], 12, "AU"),
    ([58, 160, 0, 0], 12, "AU"),
    ([101, 160, 0, 0], 11, "AU"),
    ([120, 144, 0, 0], 12, "AU"),
    // Canada (ARIN)
    ([24, 114, 0, 0], 15, "CA"),
    ([64, 228, 0, 0], 14, "CA"),
    ([70, 24, 0, 0], 13, "CA"),
    ([99, 224, 0, 0], 12, "CA"),
    ([142, 112, 0, 0], 12, "CA"),
    ([174, 88, 0, 0], 13, "CA"),
    ([184, 144, 0, 0], 12, "CA"),
    // South Korea (APNIC / KRNIC)
    ([1, 208, 0, 0], 12, "KR"),
    ([14, 32, 0, 0], 11, "KR"),
    ([59, 0, 0, 0], 11, "KR"),
    ([110, 8, 0, 0], 13, "KR"),
    ([112, 144, 0, 0], 12, "KR"),
    ([121, 128, 0, 0], 10, "KR"),
    ([175, 192, 0, 0], 10, "KR"),
    ([211, 32, 0, 0], 11, "KR"),
    // Brazil (LACNIC)
    ([177, 0, 0, 0], 9, "BR"),
    ([179, 96, 0, 0], 11, "BR"),
    ([186, 192, 0, 0], 10, "BR"),
    ([187, 0, 0, 0], 9, "BR"),
    ([189, 0, 0, 0], 9, "BR"),
    ([191, 0, 0, 0], 10, "BR"),
    ([200, 128, 0, 0], 10, "BR"),
    // India (APNIC / IRINN)
    ([14, 96, 0, 0], 12, "IN"),
    ([27, 56, 0, 0], 13, "IN"),
    ([49, 32, 0, 0], 12, "IN"),
    ([59, 88, 0, 0], 13, "IN"),
    ([106, 192, 0, 0], 11, "IN"),
    ([117, 192, 0, 0], 10, "IN"),
    ([122, 160, 0, 0], 11, "IN"),
    // Sweden (RIPE NCC)
    ([46, 59, 0, 0], 16, "SE"),
    ([78, 64, 0, 0], 12, "SE"),
    ([81, 224, 0, 0], 12, "SE"),
    ([83, 248, 0, 0], 13, "SE"),
    ([85, 224, 0, 0], 12, "SE"),
    ([193, 10, 0, 0], 15, "SE"),
    // Switzerland (RIPE NCC)
    ([5, 144, 0, 0], 16, "CH"),
    ([62, 2, 0, 0], 16, "CH"),
    ([77, 56, 0, 0], 13, "CH"),
    ([83, 76, 0, 0], 14, "CH"),
    ([85, 0, 0, 0], 12, "CH"),
    ([178, 192, 0, 0], 12, "CH"),
];

/// Lightweight built-in offline IPv6 CIDR-to-country table.
const BUILTIN_IPV6_CIDRS: &[([u16; 8], u8, &str)] = &[
    // Japan
    ([0x2001, 0x0268, 0, 0, 0, 0, 0, 0], 32, "JP"),
    ([0x2400, 0x2410, 0, 0, 0, 0, 0, 0], 32, "JP"),
    // United States
    ([0x2001, 0x4860, 0, 0, 0, 0, 0, 0], 32, "US"),
    ([0x2606, 0x4700, 0, 0, 0, 0, 0, 0], 32, "US"),
    // Germany
    ([0x2a01, 0x04f8, 0, 0, 0, 0, 0, 0], 32, "DE"),
    // United Kingdom
    ([0x2a00, 0x23c0, 0, 0, 0, 0, 0, 0], 26, "GB"),
    // France
    ([0x2001, 0x41d0, 0, 0, 0, 0, 0, 0], 32, "FR"),
    // Ireland
    ([0x2a00, 0x1450, 0, 0, 0, 0, 0, 0], 32, "IE"),
];

fn lookup_builtin_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let val = u32::from(ip);
    let mut best: Option<(u8, &'static str)> = None;
    for &(octets, prefix_len, cc) in BUILTIN_IPV4_CIDRS {
        let mask = ipv4_mask(prefix_len);
        let net = u32::from(Ipv4Addr::from(octets)) & mask;
        if (val & mask) == net && best.is_none_or(|(best_len, _)| prefix_len > best_len) {
            best = Some((prefix_len, cc));
        }
    }
    best.map(|(_, cc)| cc)
}

fn lookup_builtin_v6(ip: Ipv6Addr) -> Option<&'static str> {
    let val = u128::from(ip);
    let mut best: Option<(u8, &'static str)> = None;
    for &(segs, prefix_len, cc) in BUILTIN_IPV6_CIDRS {
        let mask = ipv6_mask(prefix_len);
        let net = u128::from(Ipv6Addr::from(segs)) & mask;
        if (val & mask) == net && best.is_none_or(|(best_len, _)| prefix_len > best_len) {
            best = Some((prefix_len, cc));
        }
    }
    best.map(|(_, cc)| cc)
}
