//! Transport-layer alignment profiles, wire parsers, and self-verification (#312).
//!
//! Binds versioned, serializable TLS and HTTP/2 transport profiles to [`Persona`]
//! presets, parses raw TLS `ClientHello` and HTTP/2 preface/`SETTINGS`/`HEADERS`
//! wire bytes captured by a local loopback observer, and audits declared vs.
//! observed transport signals.
//!
//! Opt-in by design: default fetch paths without an explicit persona or
//! transport profile are unaffected.

use std::fmt;
use std::path::Path;

use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};

use crate::persona::{BrowserFamily, Persona, PersonaSeverity};

/// Schema version for serialized [`TransportProfile`] files.
pub const TRANSPORT_PROFILE_SCHEMA_VERSION: u32 = 1;

/// HTTP/2 client connection preface (RFC 9113 Section 3.4).
pub const HTTP2_CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Standard HTTP/2 SETTINGS parameter identifiers (RFC 9113 / RFC 9218).
pub const H2_SETTING_HEADER_TABLE_SIZE: u16 = 0x0001;
pub const H2_SETTING_ENABLE_PUSH: u16 = 0x0002;
pub const H2_SETTING_MAX_CONCURRENT_STREAMS: u16 = 0x0003;
pub const H2_SETTING_INITIAL_WINDOW_SIZE: u16 = 0x0004;
pub const H2_SETTING_MAX_FRAME_SIZE: u16 = 0x0005;
pub const H2_SETTING_MAX_HEADER_LIST_SIZE: u16 = 0x0006;
pub const H2_SETTING_NO_RFC7540_PRIORITIES: u16 = 0x0009;

/// Single HTTP/2 `SETTINGS` parameter pair `(id, value)`.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Http2Setting {
    pub id: u16,
    pub value: u32,
}

impl Http2Setting {
    pub const fn new(id: u16, value: u32) -> Self {
        Self { id, value }
    }

    /// Canonical RFC name for well-known HTTP/2 setting identifiers.
    pub fn name(&self) -> &'static str {
        h2_setting_name(self.id)
    }
}

/// Canonical RFC name for an HTTP/2 `SETTINGS` parameter ID.
pub fn h2_setting_name(id: u16) -> &'static str {
    match id {
        H2_SETTING_HEADER_TABLE_SIZE => "HEADER_TABLE_SIZE",
        H2_SETTING_ENABLE_PUSH => "ENABLE_PUSH",
        H2_SETTING_MAX_CONCURRENT_STREAMS => "MAX_CONCURRENT_STREAMS",
        H2_SETTING_INITIAL_WINDOW_SIZE => "INITIAL_WINDOW_SIZE",
        H2_SETTING_MAX_FRAME_SIZE => "MAX_FRAME_SIZE",
        H2_SETTING_MAX_HEADER_LIST_SIZE => "MAX_HEADER_LIST_SIZE",
        H2_SETTING_NO_RFC7540_PRIORITIES => "NO_RFC7540_PRIORITIES",
        _ => "UNKNOWN",
    }
}

/// Declared TLS handshake fingerprint parameters for a browser persona.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct TlsTransportProfile {
    /// Legacy ClientHello TLS version (e.g. `0x0303` for TLS 1.2).
    pub tls_version: u16,
    /// Advertised `supported_versions` extension values in wire order (non-GREASE).
    #[serde(default)]
    pub supported_versions: Vec<u16>,
    /// Cipher suites in exact wire order (non-GREASE IANA IDs).
    pub cipher_suites: Vec<u16>,
    /// ALPN protocol order (e.g. `["h2", "http/1.1"]`).
    pub alpn_protocols: Vec<String>,
    /// Optional reference extension order (non-GREASE IANA IDs).
    #[serde(default)]
    pub extensions: Vec<u16>,
    /// Whether the browser sends GREASE values in ClientHello.
    #[serde(default)]
    pub grease_enabled: bool,
    /// Optional JA3 raw fingerprint string (`ver,ciphers,exts,curves,formats`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ja3_fingerprint: Option<String>,
    /// Optional JA4-style fingerprint signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ja4_fingerprint: Option<String>,
}

/// Declared HTTP/2 transport parameters for a browser persona.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Http2TransportProfile {
    /// `SETTINGS` frame parameters in wire order.
    pub settings: Vec<Http2Setting>,
    /// Optional connection-level `WINDOW_UPDATE` increment sent after preface.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_update_increment: Option<u32>,
    /// Pseudo-header wire order (e.g. `[":method", ":authority", ":scheme", ":path"]`).
    pub pseudo_header_order: Vec<String>,
}

/// Optional HTTP/3 (QUIC) transport flags.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Http3TransportFlags {
    pub enabled: bool,
    #[serde(default)]
    pub alpn_protocols: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quic_version: Option<String>,
}

/// Versioned, serializable transport-layer profile bound to a [`Persona`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransportProfile {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub browser_family: BrowserFamily,
    pub browser_version: String,
    pub tls: TlsTransportProfile,
    pub http2: Http2TransportProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http3: Option<Http3TransportFlags>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captured_note: Option<String>,
}

fn default_schema_version() -> u32 {
    TRANSPORT_PROFILE_SCHEMA_VERSION
}

/// Raw TLS ClientHello signals parsed from a live wire connection.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObservedTlsSignals {
    pub record_version: u16,
    pub client_version: u16,
    pub cipher_suites: Vec<u16>,
    pub extensions: Vec<u16>,
    pub alpn_protocols: Vec<String>,
    pub supported_groups: Vec<u16>,
    pub ec_point_formats: Vec<u8>,
    pub supported_versions: Vec<u16>,
    pub signature_algorithms: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sni: Option<String>,
    pub has_grease: bool,
    pub ja3_string: String,
    pub ja4_fingerprint: String,
}

/// Raw HTTP/2 client connection signals parsed from a live wire connection.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObservedHttp2Signals {
    pub preface_valid: bool,
    pub settings: Vec<Http2Setting>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_update_increment: Option<u32>,
    pub pseudo_header_order: Vec<String>,
}

/// Combined transport signals captured by a local loopback observer.
#[derive(Debug, Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ObservedTransportSignals {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<ObservedTlsSignals>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http2: Option<ObservedHttp2Signals>,
    #[serde(default)]
    pub http3_attempted: bool,
}

/// Single transport-layer mismatch or warning emitted by [`audit_transport_alignment`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransportAuditIssue {
    pub code: String,
    pub severity: PersonaSeverity,
    pub layer: String,
    pub expected: String,
    pub observed: String,
    pub message: String,
    pub hint: String,
}

/// Structured report comparing declared [`TransportProfile`] against [`ObservedTransportSignals`].
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransportAuditReport {
    pub profile_id: String,
    /// `true` when there are zero `Error`-level mismatches.
    pub ok: bool,
    /// `true` when there are zero errors and zero warnings.
    pub aligned: bool,
    pub error_count: usize,
    pub warning_count: usize,
    pub issues: Vec<TransportAuditIssue>,
}

/// Errors returned when loading, saving, or parsing transport profiles and wire bytes.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum TransportProfileError {
    Io { path: String, message: String },
    InvalidFormat { message: String },
    UnsupportedVersion { version: u32 },
    ParseError { message: String },
}

impl fmt::Display for TransportProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(f, "transport profile I/O error at '{path}': {message}")
            }
            Self::InvalidFormat { message } => {
                write!(f, "invalid transport profile format: {message}")
            }
            Self::UnsupportedVersion { version } => {
                write!(f, "unsupported transport profile schema_version {version}")
            }
            Self::ParseError { message } => write!(f, "wire parse error: {message}"),
        }
    }
}

impl std::error::Error for TransportProfileError {}

impl TransportProfile {
    /// Return the built-in reference transport profile for a [`Persona`].
    pub fn for_persona(persona: &Persona) -> Self {
        let mut profile = Self::for_browser_family(persona.browser_family);
        profile.id = persona.id.clone();
        profile.browser_version = persona.browser_version.clone();
        profile
    }

    /// Look up a built-in reference transport profile by persona or browser preset name.
    pub fn builtin(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace('-', "_");
        if let Ok(persona) = Persona::preset(&normalized) {
            return Some(Self::for_persona(&persona));
        }
        if normalized.starts_with("chrome") {
            Some(Self::for_browser_family(BrowserFamily::Chrome))
        } else if normalized.starts_with("firefox") {
            Some(Self::for_browser_family(BrowserFamily::Firefox))
        } else if normalized.starts_with("safari") {
            Some(Self::for_browser_family(BrowserFamily::Safari))
        } else if normalized.starts_with("edge") {
            Some(Self::for_browser_family(BrowserFamily::Edge))
        } else {
            None
        }
    }

    /// Reference transport profile for each supported [`BrowserFamily`].
    pub fn for_browser_family(family: BrowserFamily) -> Self {
        match family {
            BrowserFamily::Chrome => Self::chrome_reference(),
            BrowserFamily::Edge => Self::edge_reference(),
            BrowserFamily::Firefox => Self::firefox_reference(),
            BrowserFamily::Safari => Self::safari_reference(),
        }
    }

    /// Build a refreshable [`TransportProfile`] from live observed transport signals.
    pub fn from_observed(persona: &Persona, observed: &ObservedTransportSignals) -> Self {
        let mut base = Self::for_persona(persona);
        if let Some(tls) = &observed.tls {
            // Chromium-family browsers randomize TLS extension order per handshake,
            // so JA4 (which sorts extensions) is stable while raw JA3 varies per connection.
            let pin_ja3 = !matches!(
                persona.browser_family,
                BrowserFamily::Chrome | BrowserFamily::Edge
            );
            base.tls = TlsTransportProfile {
                tls_version: tls.client_version,
                supported_versions: tls.supported_versions.clone(),
                cipher_suites: tls.cipher_suites.clone(),
                alpn_protocols: tls.alpn_protocols.clone(),
                extensions: tls.extensions.clone(),
                grease_enabled: tls.has_grease,
                ja3_fingerprint: pin_ja3.then(|| tls.ja3_string.clone()),
                ja4_fingerprint: Some(tls.ja4_fingerprint.clone()),
            };
        }
        if let Some(h2) = &observed.http2 {
            base.http2 = Http2TransportProfile {
                settings: h2.settings.clone(),
                window_update_increment: h2.window_update_increment,
                pseudo_header_order: h2.pseudo_header_order.clone(),
            };
        }
        if observed.http3_attempted {
            base.http3 = Some(Http3TransportFlags {
                enabled: true,
                alpn_protocols: vec!["h3".into()],
                quic_version: Some("rfc9000".into()),
            });
        }
        base.captured_note = Some("captured via local loopback transport observer".into());
        base
    }

    /// Load a [`TransportProfile`] from a JSON or TOML file on disk.
    pub fn load_from_file(path: &Path) -> Result<Self, TransportProfileError> {
        let content = std::fs::read_to_string(path).map_err(|e| TransportProfileError::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
        let is_toml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        let profile = if is_toml {
            Self::from_toml_str(&content)?
        } else {
            Self::from_json_str(&content).or_else(|_| Self::from_toml_str(&content))?
        };
        if profile.schema_version != TRANSPORT_PROFILE_SCHEMA_VERSION {
            return Err(TransportProfileError::UnsupportedVersion {
                version: profile.schema_version,
            });
        }
        Ok(profile)
    }

    /// Save this [`TransportProfile`] to disk as JSON (default) or TOML (when path ends in `.toml`).
    pub fn save_to_file(&self, path: &Path) -> Result<(), TransportProfileError> {
        let is_toml = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
        let serialized = if is_toml {
            self.to_toml_string()?
        } else {
            self.to_json_pretty()?
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| TransportProfileError::Io {
                path: parent.display().to_string(),
                message: e.to_string(),
            })?;
        }
        std::fs::write(path, serialized).map_err(|e| TransportProfileError::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        })
    }

    pub fn from_json_str(raw: &str) -> Result<Self, TransportProfileError> {
        serde_json::from_str(raw).map_err(|e| TransportProfileError::InvalidFormat {
            message: e.to_string(),
        })
    }

    pub fn from_toml_str(raw: &str) -> Result<Self, TransportProfileError> {
        toml::from_str(raw).map_err(|e| TransportProfileError::InvalidFormat {
            message: e.to_string(),
        })
    }

    pub fn to_json_pretty(&self) -> Result<String, TransportProfileError> {
        serde_json::to_string_pretty(self).map_err(|e| TransportProfileError::InvalidFormat {
            message: e.to_string(),
        })
    }

    pub fn to_toml_string(&self) -> Result<String, TransportProfileError> {
        toml::to_string_pretty(self).map_err(|e| TransportProfileError::InvalidFormat {
            message: e.to_string(),
        })
    }

    fn chrome_reference() -> Self {
        Self {
            schema_version: TRANSPORT_PROFILE_SCHEMA_VERSION,
            id: "chrome_149".into(),
            browser_family: BrowserFamily::Chrome,
            browser_version: "149.0.0.0".into(),
            tls: TlsTransportProfile {
                tls_version: 0x0303,
                supported_versions: vec![0x0304, 0x0303],
                cipher_suites: vec![
                    0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8, 0xc013,
                    0xc014, 0x009c, 0x009d, 0x002f, 0x0035,
                ],
                alpn_protocols: vec!["h2".into(), "http/1.1".into()],
                extensions: Vec::new(),
                grease_enabled: true,
                ja3_fingerprint: None,
                ja4_fingerprint: None,
            },
            http2: Http2TransportProfile {
                settings: vec![
                    Http2Setting::new(H2_SETTING_HEADER_TABLE_SIZE, 65536),
                    Http2Setting::new(H2_SETTING_ENABLE_PUSH, 0),
                    Http2Setting::new(H2_SETTING_INITIAL_WINDOW_SIZE, 6_291_456),
                    Http2Setting::new(H2_SETTING_MAX_HEADER_LIST_SIZE, 262_144),
                ],
                window_update_increment: Some(15_663_105),
                pseudo_header_order: vec![
                    ":method".into(),
                    ":authority".into(),
                    ":scheme".into(),
                    ":path".into(),
                ],
            },
            http3: Some(Http3TransportFlags {
                enabled: false,
                alpn_protocols: vec!["h3".into()],
                quic_version: Some("rfc9000".into()),
            }),
            captured_note: None,
        }
    }

    fn edge_reference() -> Self {
        let mut p = Self::chrome_reference();
        p.id = "edge_148".into();
        p.browser_family = BrowserFamily::Edge;
        p.browser_version = "148.0.0.0".into();
        p
    }

    fn firefox_reference() -> Self {
        Self {
            schema_version: TRANSPORT_PROFILE_SCHEMA_VERSION,
            id: "firefox_151".into(),
            browser_family: BrowserFamily::Firefox,
            browser_version: "151.0".into(),
            tls: TlsTransportProfile {
                tls_version: 0x0303,
                supported_versions: vec![0x0304, 0x0303],
                cipher_suites: vec![
                    0x1301, 0x1303, 0x1302, 0xc02b, 0xc02f, 0xcca9, 0xcca8, 0xc02c, 0xc030, 0xc00a,
                    0xc009, 0xc013, 0xc014, 0x009c, 0x009d, 0x002f, 0x0035,
                ],
                alpn_protocols: vec!["h2".into(), "http/1.1".into()],
                extensions: Vec::new(),
                grease_enabled: false,
                ja3_fingerprint: None,
                ja4_fingerprint: None,
            },
            http2: Http2TransportProfile {
                settings: vec![
                    Http2Setting::new(H2_SETTING_HEADER_TABLE_SIZE, 65536),
                    Http2Setting::new(H2_SETTING_ENABLE_PUSH, 0),
                    Http2Setting::new(H2_SETTING_INITIAL_WINDOW_SIZE, 131_072),
                    Http2Setting::new(H2_SETTING_MAX_FRAME_SIZE, 16_384),
                ],
                window_update_increment: Some(12_517_377),
                pseudo_header_order: vec![
                    ":method".into(),
                    ":path".into(),
                    ":authority".into(),
                    ":scheme".into(),
                ],
            },
            http3: Some(Http3TransportFlags {
                enabled: false,
                alpn_protocols: vec!["h3".into()],
                quic_version: Some("rfc9000".into()),
            }),
            captured_note: None,
        }
    }

    fn safari_reference() -> Self {
        Self {
            schema_version: TRANSPORT_PROFILE_SCHEMA_VERSION,
            id: "safari_26".into(),
            browser_family: BrowserFamily::Safari,
            browser_version: "26.0".into(),
            tls: TlsTransportProfile {
                tls_version: 0x0303,
                supported_versions: vec![0x0304, 0x0303],
                cipher_suites: vec![
                    0x1302, 0x1303, 0x1301, 0xc02c, 0xc02b, 0xcca9, 0xc030, 0xc02f, 0xcca8, 0xc00a,
                    0xc009, 0xc014, 0xc013, 0x009d, 0x009c, 0x0035, 0x002f, 0xc008, 0xc012, 0x000a,
                ],
                alpn_protocols: vec!["h2".into(), "http/1.1".into()],
                extensions: Vec::new(),
                grease_enabled: true,
                ja3_fingerprint: None,
                ja4_fingerprint: None,
            },
            http2: Http2TransportProfile {
                settings: vec![
                    Http2Setting::new(H2_SETTING_ENABLE_PUSH, 0),
                    Http2Setting::new(H2_SETTING_MAX_CONCURRENT_STREAMS, 100),
                    Http2Setting::new(H2_SETTING_INITIAL_WINDOW_SIZE, 2_097_152),
                    Http2Setting::new(H2_SETTING_NO_RFC7540_PRIORITIES, 1),
                ],
                window_update_increment: Some(10_420_225),
                pseudo_header_order: vec![
                    ":method".into(),
                    ":scheme".into(),
                    ":authority".into(),
                    ":path".into(),
                ],
            },
            http3: Some(Http3TransportFlags {
                enabled: false,
                alpn_protocols: vec!["h3".into()],
                quic_version: Some("rfc9000".into()),
            }),
            captured_note: None,
        }
    }
}

/// Returns `true` if `val` is a TLS GREASE value (RFC 8701: `0x?a?a` with identical bytes).
pub fn is_grease_u16(val: u16) -> bool {
    let hi = (val >> 8) as u8;
    let lo = (val & 0xff) as u8;
    hi == lo && (lo & 0x0f) == 0x0a
}

/// Parse a raw TLS record containing a `ClientHello` handshake message.
pub fn parse_tls_client_hello(bytes: &[u8]) -> Result<ObservedTlsSignals, TransportProfileError> {
    if bytes.len() < 5 {
        return Err(TransportProfileError::ParseError {
            message: "TLS record truncated (< 5 bytes)".into(),
        });
    }
    let content_type = bytes[0];
    if content_type != 0x16 {
        return Err(TransportProfileError::ParseError {
            message: format!("expected TLS Handshake record (0x16), got 0x{content_type:02x}"),
        });
    }
    let record_version = u16::from_be_bytes([bytes[1], bytes[2]]);
    let record_len = u16::from_be_bytes([bytes[3], bytes[4]]) as usize;
    if bytes.len() < 5 + record_len {
        return Err(TransportProfileError::ParseError {
            message: format!(
                "TLS record length {record_len} exceeds available {} bytes",
                bytes.len() - 5
            ),
        });
    }
    let record = &bytes[5..5 + record_len];
    if record.len() < 4 {
        return Err(TransportProfileError::ParseError {
            message: "TLS handshake header truncated".into(),
        });
    }
    let hs_type = record[0];
    if hs_type != 0x01 {
        return Err(TransportProfileError::ParseError {
            message: format!("expected ClientHello (0x01), got 0x{hs_type:02x}"),
        });
    }
    let hs_len = ((record[1] as usize) << 16) | ((record[2] as usize) << 8) | (record[3] as usize);
    if record.len() < 4 + hs_len {
        return Err(TransportProfileError::ParseError {
            message: format!(
                "ClientHello length {hs_len} exceeds record payload {}",
                record.len() - 4
            ),
        });
    }
    let body = &record[4..4 + hs_len];
    let mut pos = 0usize;

    // client_version (2) + random (32)
    if body.len() < 34 {
        return Err(TransportProfileError::ParseError {
            message: "ClientHello missing version/random".into(),
        });
    }
    let client_version = u16::from_be_bytes([body[0], body[1]]);
    pos += 34;

    // session_id
    if pos >= body.len() {
        return Err(TransportProfileError::ParseError {
            message: "ClientHello missing session_id length".into(),
        });
    }
    let sid_len = body[pos] as usize;
    pos += 1;
    if pos + sid_len > body.len() {
        return Err(TransportProfileError::ParseError {
            message: "ClientHello session_id truncated".into(),
        });
    }
    pos += sid_len;

    // cipher_suites
    if pos + 2 > body.len() {
        return Err(TransportProfileError::ParseError {
            message: "ClientHello missing cipher_suites length".into(),
        });
    }
    let cs_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
    pos += 2;
    if !cs_len.is_multiple_of(2) || pos + cs_len > body.len() {
        return Err(TransportProfileError::ParseError {
            message: "ClientHello cipher_suites malformed".into(),
        });
    }
    let mut has_grease = false;
    let mut cipher_suites = Vec::with_capacity(cs_len / 2);
    for chunk in body[pos..pos + cs_len].as_chunks::<2>().0 {
        let suite = u16::from_be_bytes(*chunk);
        if is_grease_u16(suite) {
            has_grease = true;
        } else {
            cipher_suites.push(suite);
        }
    }
    pos += cs_len;

    // compression_methods
    if pos >= body.len() {
        return Err(TransportProfileError::ParseError {
            message: "ClientHello missing compression_methods".into(),
        });
    }
    let comp_len = body[pos] as usize;
    pos += 1;
    if pos + comp_len > body.len() {
        return Err(TransportProfileError::ParseError {
            message: "ClientHello compression_methods truncated".into(),
        });
    }
    pos += comp_len;

    // extensions (optional)
    let mut extensions = Vec::new();
    let mut alpn_protocols = Vec::new();
    let mut supported_groups = Vec::new();
    let mut ec_point_formats = Vec::new();
    let mut supported_versions = Vec::new();
    let mut signature_algorithms = Vec::new();
    let mut sni = None;

    if pos + 2 <= body.len() {
        let exts_len = u16::from_be_bytes([body[pos], body[pos + 1]]) as usize;
        pos += 2;
        if pos + exts_len > body.len() {
            return Err(TransportProfileError::ParseError {
                message: "ClientHello extensions truncated".into(),
            });
        }
        let exts_end = pos + exts_len;
        while pos + 4 <= exts_end {
            let ext_type = u16::from_be_bytes([body[pos], body[pos + 1]]);
            let ext_len = u16::from_be_bytes([body[pos + 2], body[pos + 3]]) as usize;
            pos += 4;
            if pos + ext_len > exts_end {
                return Err(TransportProfileError::ParseError {
                    message: format!("ClientHello extension 0x{ext_type:04x} truncated"),
                });
            }
            let ext_data = &body[pos..pos + ext_len];
            pos += ext_len;

            if is_grease_u16(ext_type) {
                has_grease = true;
                continue;
            }
            extensions.push(ext_type);

            match ext_type {
                0x0000 => {
                    // SNI (server_name)
                    if ext_data.len() >= 5 {
                        let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
                        if 2 + list_len <= ext_data.len() && ext_data[2] == 0x00 {
                            let name_len = u16::from_be_bytes([ext_data[3], ext_data[4]]) as usize;
                            if 5 + name_len <= ext_data.len() {
                                if let Ok(host) = std::str::from_utf8(&ext_data[5..5 + name_len]) {
                                    sni = Some(host.to_owned());
                                }
                            }
                        }
                    }
                }
                0x000a => {
                    // supported_groups
                    if ext_data.len() >= 2 {
                        let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
                        if 2 + list_len <= ext_data.len() {
                            for c in ext_data[2..2 + list_len].as_chunks::<2>().0 {
                                let g = u16::from_be_bytes(*c);
                                if is_grease_u16(g) {
                                    has_grease = true;
                                } else {
                                    supported_groups.push(g);
                                }
                            }
                        }
                    }
                }
                0x000b => {
                    // ec_point_formats
                    if !ext_data.is_empty() {
                        let list_len = ext_data[0] as usize;
                        if list_len < ext_data.len() {
                            ec_point_formats.extend_from_slice(&ext_data[1..1 + list_len]);
                        }
                    }
                }
                0x000d => {
                    // signature_algorithms
                    if ext_data.len() >= 2 {
                        let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
                        if 2 + list_len <= ext_data.len() {
                            for c in ext_data[2..2 + list_len].as_chunks::<2>().0 {
                                signature_algorithms.push(u16::from_be_bytes(*c));
                            }
                        }
                    }
                }
                0x0010 => {
                    // ALPN
                    if ext_data.len() >= 2 {
                        let list_len = u16::from_be_bytes([ext_data[0], ext_data[1]]) as usize;
                        let mut p = 2usize;
                        let end = (2 + list_len).min(ext_data.len());
                        while p < end {
                            let proto_len = ext_data[p] as usize;
                            p += 1;
                            if p + proto_len > end {
                                break;
                            }
                            if let Ok(proto) = std::str::from_utf8(&ext_data[p..p + proto_len]) {
                                alpn_protocols.push(proto.to_owned());
                            }
                            p += proto_len;
                        }
                    }
                }
                0x002b => {
                    // supported_versions
                    if !ext_data.is_empty() {
                        let list_len = ext_data[0] as usize;
                        if list_len < ext_data.len() {
                            for c in ext_data[1..1 + list_len].as_chunks::<2>().0 {
                                let v = u16::from_be_bytes(*c);
                                if is_grease_u16(v) {
                                    has_grease = true;
                                } else {
                                    supported_versions.push(v);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let ja3_string = build_ja3_string(
        client_version,
        &cipher_suites,
        &extensions,
        &supported_groups,
        &ec_point_formats,
    );
    let ja4_fingerprint = build_ja4_fingerprint(
        client_version,
        &supported_versions,
        sni.as_deref(),
        &cipher_suites,
        &extensions,
        &alpn_protocols,
        &signature_algorithms,
    );

    Ok(ObservedTlsSignals {
        record_version,
        client_version,
        cipher_suites,
        extensions,
        alpn_protocols,
        supported_groups,
        ec_point_formats,
        supported_versions,
        signature_algorithms,
        sni,
        has_grease,
        ja3_string,
        ja4_fingerprint,
    })
}

fn build_ja3_string(
    version: u16,
    ciphers: &[u16],
    extensions: &[u16],
    groups: &[u16],
    point_formats: &[u8],
) -> String {
    let join_u16 = |items: &[u16]| -> String {
        items
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join("-")
    };
    let join_u8 = |items: &[u8]| -> String {
        items
            .iter()
            .map(u8::to_string)
            .collect::<Vec<_>>()
            .join("-")
    };
    format!(
        "{version},{},{},{},{}",
        join_u16(ciphers),
        join_u16(extensions),
        join_u16(groups),
        join_u8(point_formats),
    )
}

fn build_ja4_fingerprint(
    client_version: u16,
    supported_versions: &[u16],
    sni: Option<&str>,
    ciphers: &[u16],
    extensions: &[u16],
    alpn: &[String],
    sig_algs: &[u16],
) -> String {
    let highest_ver = supported_versions
        .iter()
        .copied()
        .max()
        .unwrap_or(client_version);
    let ver_str = match highest_ver {
        0x0304 => "13",
        0x0303 => "12",
        0x0302 => "11",
        0x0301 => "10",
        _ => "00",
    };
    let sni_flag = if sni.is_some() { 'd' } else { 'i' };
    let cipher_count = ciphers.len().min(99);
    let ext_count = extensions.len().min(99);
    let alpn_code = alpn
        .first()
        .map(|p| {
            let b = p.as_bytes();
            if b.len() >= 2 {
                format!("{}{}", b[0] as char, b[b.len() - 1] as char)
            } else if b.len() == 1 {
                format!("{}{}", b[0] as char, b[0] as char)
            } else {
                "00".to_owned()
            }
        })
        .unwrap_or_else(|| "00".to_owned());

    let mut sorted_ciphers = ciphers.to_vec();
    sorted_ciphers.sort_unstable();
    let cipher_csv = sorted_ciphers
        .iter()
        .map(|c| format!("{c:04x}"))
        .collect::<Vec<_>>()
        .join(",");
    let cipher_hash = sha256_prefix_12(&cipher_csv);

    let mut sorted_exts: Vec<u16> = extensions
        .iter()
        .copied()
        .filter(|e| *e != 0x0000 && *e != 0x0010)
        .collect();
    sorted_exts.sort_unstable();
    let ext_csv = sorted_exts
        .iter()
        .map(|e| format!("{e:04x}"))
        .collect::<Vec<_>>()
        .join(",");
    let sig_csv = sig_algs
        .iter()
        .map(|s| format!("{s:04x}"))
        .collect::<Vec<_>>()
        .join(",");
    let ext_sig_input = if sig_csv.is_empty() {
        ext_csv
    } else {
        format!("{ext_csv}_{sig_csv}")
    };
    let ext_hash = sha256_prefix_12(&ext_sig_input);

    format!(
        "t{ver_str}{sni_flag}{cipher_count:02}{ext_count:02}{alpn_code}_{cipher_hash}_{ext_hash}"
    )
}

fn sha256_prefix_12(input: &str) -> String {
    if input.is_empty() {
        return "000000000000".into();
    }
    let d = digest(&SHA256, input.as_bytes());
    let mut out = String::with_capacity(12);
    for b in &d.as_ref()[..6] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Parse an HTTP/2 client connection preface followed by initial frames
/// (`SETTINGS`, `WINDOW_UPDATE`, and `HEADERS` pseudo-header order).
pub fn parse_http2_client_frames(
    bytes: &[u8],
) -> Result<ObservedHttp2Signals, TransportProfileError> {
    if bytes.len() < HTTP2_CLIENT_PREFACE.len()
        || &bytes[..HTTP2_CLIENT_PREFACE.len()] != HTTP2_CLIENT_PREFACE
    {
        return Err(TransportProfileError::ParseError {
            message: "missing or invalid HTTP/2 client connection preface".into(),
        });
    }

    let mut pos = HTTP2_CLIENT_PREFACE.len();
    let mut settings = Vec::new();
    let mut settings_captured = false;
    let mut window_update_increment = None;
    let mut pseudo_header_order = Vec::new();

    while pos + 9 <= bytes.len() {
        let length = ((bytes[pos] as usize) << 16)
            | ((bytes[pos + 1] as usize) << 8)
            | (bytes[pos + 2] as usize);
        let frame_type = bytes[pos + 3];
        let flags = bytes[pos + 4];
        let stream_id = u32::from_be_bytes([
            bytes[pos + 5] & 0x7f,
            bytes[pos + 6],
            bytes[pos + 7],
            bytes[pos + 8],
        ]);
        pos += 9;
        if pos + length > bytes.len() {
            break;
        }
        let payload = &bytes[pos..pos + length];
        pos += length;

        match frame_type {
            0x04 => {
                // SETTINGS (ignore ACK flag 0x01)
                if (flags & 0x01) == 0 && !settings_captured {
                    for chunk in payload.as_chunks::<6>().0 {
                        let id = u16::from_be_bytes([chunk[0], chunk[1]]);
                        let val = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
                        settings.push(Http2Setting::new(id, val));
                    }
                    settings_captured = true;
                }
            }
            0x08 => {
                // WINDOW_UPDATE on connection stream 0
                if stream_id == 0 && payload.len() >= 4 && window_update_increment.is_none() {
                    let inc =
                        u32::from_be_bytes([payload[0] & 0x7f, payload[1], payload[2], payload[3]]);
                    window_update_increment = Some(inc);
                }
            }
            0x01 => {
                // HEADERS frame — decode pseudo-header names in exact wire order
                if pseudo_header_order.is_empty() {
                    let mut p = 0usize;
                    let mut pad_len = 0usize;
                    if (flags & 0x08) != 0 && p < payload.len() {
                        pad_len = payload[p] as usize;
                        p += 1;
                    }
                    if (flags & 0x20) != 0 {
                        p = p.saturating_add(5);
                    }
                    let end = payload.len().saturating_sub(pad_len);
                    if p < end {
                        pseudo_header_order = decode_hpack_pseudo_header_order(&payload[p..end]);
                    }
                }
            }
            _ => {}
        }
    }

    Ok(ObservedHttp2Signals {
        preface_valid: true,
        settings,
        window_update_increment,
        pseudo_header_order,
    })
}

/// Minimal HPACK header-block scanner (RFC 7541) for the first `HEADERS` frame
/// on a fresh HTTP/2 connection, extracting pseudo-header names (`:method`,
/// `:authority`, `:scheme`, `:path`) in exact wire order.
fn decode_hpack_pseudo_header_order(block: &[u8]) -> Vec<String> {
    let mut order = Vec::new();
    let mut pos = 0usize;
    while pos < block.len() {
        let first = block[pos];
        if (first & 0x80) != 0 {
            // Indexed Header Field Representation (prefix 7)
            let Some((idx, next)) = decode_hpack_int(block, pos, 7) else {
                break;
            };
            pos = next;
            if let Some(name) = hpack_static_pseudo_name(idx) {
                order.push(name.to_owned());
            }
        } else if (first & 0xc0) == 0x40 {
            // Literal Header Field with Incremental Indexing (prefix 6)
            let Some((idx, mut next)) = decode_hpack_int(block, pos, 6) else {
                break;
            };
            if idx == 0 {
                let Some((name_bytes, after_name)) = decode_hpack_string(block, next) else {
                    break;
                };
                if let Ok(name) = std::str::from_utf8(&name_bytes) {
                    if name.starts_with(':') {
                        order.push(name.to_owned());
                    }
                }
                next = after_name;
            } else if let Some(name) = hpack_static_pseudo_name(idx) {
                order.push(name.to_owned());
            }
            let Some((_, after_val)) = decode_hpack_string(block, next) else {
                break;
            };
            pos = after_val;
        } else if (first & 0xe0) == 0x20 {
            // Dynamic Table Size Update (prefix 5)
            let Some((_, next)) = decode_hpack_int(block, pos, 5) else {
                break;
            };
            pos = next;
        } else {
            // Literal Header Field without Indexing (0000xxxx) or Never Indexed (0001xxxx) (prefix 4)
            let Some((idx, mut next)) = decode_hpack_int(block, pos, 4) else {
                break;
            };
            if idx == 0 {
                let Some((name_bytes, after_name)) = decode_hpack_string(block, next) else {
                    break;
                };
                if let Ok(name) = std::str::from_utf8(&name_bytes) {
                    if name.starts_with(':') {
                        order.push(name.to_owned());
                    }
                }
                next = after_name;
            } else if let Some(name) = hpack_static_pseudo_name(idx) {
                order.push(name.to_owned());
            }
            let Some((_, after_val)) = decode_hpack_string(block, next) else {
                break;
            };
            pos = after_val;
        }
    }
    order
}

fn hpack_static_pseudo_name(index: usize) -> Option<&'static str> {
    match index {
        1 => Some(":authority"),
        2 | 3 => Some(":method"),
        4 | 5 => Some(":path"),
        6 | 7 => Some(":scheme"),
        8..=14 => Some(":status"),
        _ => None,
    }
}

fn decode_hpack_int(buf: &[u8], pos: usize, prefix_bits: u8) -> Option<(usize, usize)> {
    let mask = ((1u16 << prefix_bits) - 1) as u8;
    let mut val = (buf.get(pos)? & mask) as usize;
    let mut next = pos + 1;
    if val < mask as usize {
        return Some((val, next));
    }
    let mut m = 0u32;
    loop {
        let b = *buf.get(next)?;
        next += 1;
        val = val.checked_add(((b & 0x7f) as usize).checked_shl(m)?)?;
        if (b & 0x80) == 0 {
            break;
        }
        m += 7;
        if m > 28 {
            return None;
        }
    }
    Some((val, next))
}

fn decode_hpack_string(buf: &[u8], pos: usize) -> Option<(Vec<u8>, usize)> {
    let first = *buf.get(pos)?;
    let huffman = (first & 0x80) != 0;
    let (len, start) = decode_hpack_int(buf, pos, 7)?;
    let end = start.checked_add(len)?;
    if end > buf.len() {
        return None;
    }
    if huffman {
        // Only raw string names are needed for non-static pseudo-headers (which
        // RFC 7541 always encodes via static indices 1..7 anyway).
        Some((Vec::new(), end))
    } else {
        Some((buf[start..end].to_vec(), end))
    }
}

/// Audit declared [`TransportProfile`] against [`ObservedTransportSignals`]
/// captured from a live connection, emitting structured errors and warnings.
pub fn audit_transport_alignment(
    declared: &TransportProfile,
    observed: &ObservedTransportSignals,
) -> TransportAuditReport {
    let mut issues = Vec::new();

    if observed.tls.is_none() && observed.http2.is_none() {
        issues.push(TransportAuditIssue {
            code: "transport_signals_missing".into(),
            severity: PersonaSeverity::Error,
            layer: "transport".into(),
            expected: "TLS ClientHello and/or HTTP/2 SETTINGS".into(),
            observed: "none".into(),
            message: "no TLS or HTTP/2 transport signals were observed".into(),
            hint: "Ensure the local transport observer received a real connection".into(),
        });
    }

    if let Some(obs_tls) = &observed.tls {
        // 1. ALPN protocol order
        if !declared.tls.alpn_protocols.is_empty()
            && obs_tls.alpn_protocols != declared.tls.alpn_protocols
        {
            issues.push(TransportAuditIssue {
                code: "alpn_order_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer: "tls.alpn".into(),
                expected: declared.tls.alpn_protocols.join(","),
                observed: obs_tls.alpn_protocols.join(","),
                message: format!(
                    "observed ALPN {:?} does not match declared {:?}",
                    obs_tls.alpn_protocols, declared.tls.alpn_protocols
                ),
                hint: "Align protocol policy and TLS impersonation profile with persona".into(),
            });
        }

        // 2. TLS supported versions
        if !declared.tls.supported_versions.is_empty()
            && obs_tls.supported_versions != declared.tls.supported_versions
        {
            issues.push(TransportAuditIssue {
                code: "tls_supported_versions_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer: "tls.supported_versions".into(),
                expected: format_u16_hex_list(&declared.tls.supported_versions),
                observed: format_u16_hex_list(&obs_tls.supported_versions),
                message: format!(
                    "observed TLS supported_versions [{}] do not match declared [{}]",
                    format_u16_hex_list(&obs_tls.supported_versions),
                    format_u16_hex_list(&declared.tls.supported_versions),
                ),
                hint: "Ensure TLS impersonation advertises the same TLS version range".into(),
            });
        }

        // 3. Cipher suite order
        if !declared.tls.cipher_suites.is_empty()
            && obs_tls.cipher_suites != declared.tls.cipher_suites
        {
            issues.push(TransportAuditIssue {
                code: "tls_cipher_order_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer: "tls.cipher_suites".into(),
                expected: format_u16_hex_list(&declared.tls.cipher_suites),
                observed: format_u16_hex_list(&obs_tls.cipher_suites),
                message: format!(
                    "observed TLS cipher suite order ({} suites) does not match declared profile '{}' ({} suites)",
                    obs_tls.cipher_suites.len(),
                    declared.id,
                    declared.tls.cipher_suites.len(),
                ),
                hint: "Use a matching --impersonate profile or refresh the transport profile via `rscr persona capture-transport`".into(),
            });
        }

        // 4. GREASE presence
        if obs_tls.has_grease != declared.tls.grease_enabled {
            issues.push(TransportAuditIssue {
                code: "tls_grease_mismatch".into(),
                severity: PersonaSeverity::Warning,
                layer: "tls.grease".into(),
                expected: declared.tls.grease_enabled.to_string(),
                observed: obs_tls.has_grease.to_string(),
                message: format!(
                    "observed TLS GREASE={} contradicts declared grease_enabled={}",
                    obs_tls.has_grease, declared.tls.grease_enabled
                ),
                hint: "Chrome/Safari/Edge send GREASE values; Firefox does not".into(),
            });
        }

        // 5. Optional JA4 / JA3 comparison when pinned in declared profile
        if let Some(expected_ja4) = &declared.tls.ja4_fingerprint {
            if expected_ja4 != &obs_tls.ja4_fingerprint {
                issues.push(TransportAuditIssue {
                    code: "tls_ja4_mismatch".into(),
                    severity: PersonaSeverity::Warning,
                    layer: "tls.ja4".into(),
                    expected: expected_ja4.clone(),
                    observed: obs_tls.ja4_fingerprint.clone(),
                    message: format!(
                        "observed JA4 '{}' differs from declared '{}'",
                        obs_tls.ja4_fingerprint, expected_ja4
                    ),
                    hint: "Re-capture the transport profile if the browser version upgraded".into(),
                });
            }
        }
        if let Some(expected_ja3) = &declared.tls.ja3_fingerprint {
            if expected_ja3 != &obs_tls.ja3_string {
                issues.push(TransportAuditIssue {
                    code: "tls_ja3_mismatch".into(),
                    severity: PersonaSeverity::Warning,
                    layer: "tls.ja3".into(),
                    expected: expected_ja3.clone(),
                    observed: obs_tls.ja3_string.clone(),
                    message: "observed JA3 tuple differs from declared profile".into(),
                    hint: "Re-capture the transport profile if TLS extensions changed".into(),
                });
            }
        }
    }

    if let Some(obs_h2) = &observed.http2 {
        if !obs_h2.preface_valid {
            issues.push(TransportAuditIssue {
                code: "h2_preface_invalid".into(),
                severity: PersonaSeverity::Error,
                layer: "http2.preface".into(),
                expected: "valid HTTP/2 client preface".into(),
                observed: "invalid".into(),
                message: "observed connection did not send a valid HTTP/2 preface".into(),
                hint: "Check HTTP/2 protocol negotiation".into(),
            });
        }

        // 1. HTTP/2 SETTINGS values (presence + exact value)
        for expected_setting in &declared.http2.settings {
            match obs_h2.settings.iter().find(|s| s.id == expected_setting.id) {
                Some(actual) if actual.value == expected_setting.value => {}
                Some(actual) => issues.push(TransportAuditIssue {
                    code: "h2_settings_mismatch".into(),
                    severity: PersonaSeverity::Error,
                    layer: format!("http2.settings.{}", expected_setting.name()),
                    expected: expected_setting.value.to_string(),
                    observed: actual.value.to_string(),
                    message: format!(
                        "HTTP/2 setting {} (0x{:04x}) observed {}, expected {}",
                        expected_setting.name(),
                        expected_setting.id,
                        actual.value,
                        expected_setting.value
                    ),
                    hint: "Align HTTP/2 impersonation profile with the declared browser persona"
                        .into(),
                }),
                None => issues.push(TransportAuditIssue {
                    code: "h2_settings_mismatch".into(),
                    severity: PersonaSeverity::Error,
                    layer: format!("http2.settings.{}", expected_setting.name()),
                    expected: expected_setting.value.to_string(),
                    observed: "missing".into(),
                    message: format!(
                        "HTTP/2 setting {} (0x{:04x}) was omitted by the client (expected {})",
                        expected_setting.name(),
                        expected_setting.id,
                        expected_setting.value
                    ),
                    hint:
                        "Ensure the active impersonation profile configures browser HTTP/2 settings"
                            .into(),
                }),
            }
        }

        // 2. HTTP/2 SETTINGS wire order
        if !declared.http2.settings.is_empty() && !obs_h2.settings.is_empty() {
            let expected_ids: Vec<u16> = declared.http2.settings.iter().map(|s| s.id).collect();
            let observed_ids: Vec<u16> = obs_h2.settings.iter().map(|s| s.id).collect();
            if expected_ids != observed_ids
                && !issues.iter().any(|i| i.code == "h2_settings_mismatch")
            {
                issues.push(TransportAuditIssue {
                    code: "h2_settings_order_mismatch".into(),
                    severity: PersonaSeverity::Warning,
                    layer: "http2.settings_order".into(),
                    expected: format_u16_hex_list(&expected_ids),
                    observed: format_u16_hex_list(&observed_ids),
                    message: format!(
                        "HTTP/2 SETTINGS order [{}] differs from declared [{}]",
                        format_u16_hex_list(&observed_ids),
                        format_u16_hex_list(&expected_ids),
                    ),
                    hint: "Align HTTP/2 settings_order with the target browser".into(),
                });
            }
        }

        // 3. HTTP/2 WINDOW_UPDATE increment
        if let Some(expected_wu) = declared.http2.window_update_increment {
            if obs_h2.window_update_increment != Some(expected_wu) {
                issues.push(TransportAuditIssue {
                    code: "h2_window_update_mismatch".into(),
                    severity: PersonaSeverity::Warning,
                    layer: "http2.window_update".into(),
                    expected: expected_wu.to_string(),
                    observed: obs_h2
                        .window_update_increment
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "none".into()),
                    message: format!(
                        "HTTP/2 initial WINDOW_UPDATE {:?} differs from declared {}",
                        obs_h2.window_update_increment, expected_wu
                    ),
                    hint: "Align initial connection window size with the target browser".into(),
                });
            }
        }

        // 4. HTTP/2 pseudo-header order
        if !declared.http2.pseudo_header_order.is_empty()
            && !obs_h2.pseudo_header_order.is_empty()
            && obs_h2.pseudo_header_order != declared.http2.pseudo_header_order
        {
            issues.push(TransportAuditIssue {
                code: "h2_pseudo_header_order_mismatch".into(),
                severity: PersonaSeverity::Error,
                layer: "http2.pseudo_headers".into(),
                expected: declared.http2.pseudo_header_order.join(","),
                observed: obs_h2.pseudo_header_order.join(","),
                message: format!(
                    "HTTP/2 pseudo-header order {:?} does not match declared {:?}",
                    obs_h2.pseudo_header_order, declared.http2.pseudo_header_order
                ),
                hint: "Match HTTP/2 pseudo-header order to the browser family (Chrome: m,a,s,p; Firefox: m,p,a,s; Safari: m,s,a,p)".into(),
            });
        }
    }

    let error_count = issues
        .iter()
        .filter(|i| i.severity == PersonaSeverity::Error)
        .count();
    let warning_count = issues
        .iter()
        .filter(|i| i.severity == PersonaSeverity::Warning)
        .count();

    TransportAuditReport {
        profile_id: declared.id.clone(),
        ok: error_count == 0,
        aligned: error_count == 0 && warning_count == 0,
        error_count,
        warning_count,
        issues,
    }
}

fn format_u16_hex_list(vals: &[u16]) -> String {
    vals.iter()
        .map(|v| format!("0x{v:04x}"))
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a synthetic TLS 1.2/1.3 ClientHello record for deterministic unit testing.
    fn build_client_hello(
        ciphers: &[u16],
        alpn: &[&str],
        supported_versions: &[u16],
        groups: &[u16],
        sni: Option<&str>,
    ) -> Vec<u8> {
        let mut exts = Vec::new();

        // SNI (0x0000)
        if let Some(host) = sni {
            let hb = host.as_bytes();
            let list_len = (3 + hb.len()) as u16;
            let ext_len = 2 + list_len;
            exts.extend_from_slice(&0x0000u16.to_be_bytes());
            exts.extend_from_slice(&ext_len.to_be_bytes());
            exts.extend_from_slice(&list_len.to_be_bytes());
            exts.push(0x00);
            exts.extend_from_slice(&(hb.len() as u16).to_be_bytes());
            exts.extend_from_slice(hb);
        }

        // supported_groups (0x000a)
        if !groups.is_empty() {
            let list_len = (groups.len() * 2) as u16;
            exts.extend_from_slice(&0x000au16.to_be_bytes());
            exts.extend_from_slice(&(list_len + 2).to_be_bytes());
            exts.extend_from_slice(&list_len.to_be_bytes());
            for g in groups {
                exts.extend_from_slice(&g.to_be_bytes());
            }
        }

        // ALPN (0x0010)
        if !alpn.is_empty() {
            let mut list = Vec::new();
            for p in alpn {
                list.push(p.len() as u8);
                list.extend_from_slice(p.as_bytes());
            }
            let list_len = list.len() as u16;
            exts.extend_from_slice(&0x0010u16.to_be_bytes());
            exts.extend_from_slice(&(list_len + 2).to_be_bytes());
            exts.extend_from_slice(&list_len.to_be_bytes());
            exts.extend_from_slice(&list);
        }

        // supported_versions (0x002b)
        if !supported_versions.is_empty() {
            let list_len = (supported_versions.len() * 2) as u8;
            exts.extend_from_slice(&0x002bu16.to_be_bytes());
            exts.extend_from_slice(&(list_len as u16 + 1).to_be_bytes());
            exts.push(list_len);
            for v in supported_versions {
                exts.extend_from_slice(&v.to_be_bytes());
            }
        }

        let mut ch = Vec::new();
        ch.extend_from_slice(&0x0303u16.to_be_bytes()); // client_version TLS 1.2
        ch.extend_from_slice(&[0x11u8; 32]); // random
        ch.push(0); // session_id len
        ch.extend_from_slice(&((ciphers.len() * 2) as u16).to_be_bytes());
        for c in ciphers {
            ch.extend_from_slice(&c.to_be_bytes());
        }
        ch.push(1); // compression_methods len
        ch.push(0); // null compression
        ch.extend_from_slice(&(exts.len() as u16).to_be_bytes());
        ch.extend_from_slice(&exts);

        let mut hs = Vec::new();
        hs.push(0x01); // ClientHello
        let hs_len = ch.len();
        hs.push(((hs_len >> 16) & 0xff) as u8);
        hs.push(((hs_len >> 8) & 0xff) as u8);
        hs.push((hs_len & 0xff) as u8);
        hs.extend_from_slice(&ch);

        let mut record = Vec::new();
        record.push(0x16); // Handshake
        record.extend_from_slice(&0x0301u16.to_be_bytes()); // TLS 1.0 record header
        record.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        record.extend_from_slice(&hs);
        record
    }

    /// Build a synthetic HTTP/2 client preface + SETTINGS + WINDOW_UPDATE + HEADERS wire buffer.
    fn build_h2_wire(
        settings: &[Http2Setting],
        window_update: Option<u32>,
        hpack_block: &[u8],
    ) -> Vec<u8> {
        let mut buf = Vec::from(HTTP2_CLIENT_PREFACE);

        // SETTINGS frame (type 0x04, stream 0)
        let slen = settings.len() * 6;
        buf.extend_from_slice(&[
            ((slen >> 16) & 0xff) as u8,
            ((slen >> 8) & 0xff) as u8,
            (slen & 0xff) as u8,
            0x04,
            0x00,
            0,
            0,
            0,
            0,
        ]);
        for s in settings {
            buf.extend_from_slice(&s.id.to_be_bytes());
            buf.extend_from_slice(&s.value.to_be_bytes());
        }

        // WINDOW_UPDATE frame (type 0x08, stream 0)
        if let Some(inc) = window_update {
            buf.extend_from_slice(&[0, 0, 4, 0x08, 0x00, 0, 0, 0, 0]);
            buf.extend_from_slice(&inc.to_be_bytes());
        }

        // HEADERS frame (type 0x01, flags END_HEADERS=0x04, stream 1)
        let hlen = hpack_block.len();
        buf.extend_from_slice(&[
            ((hlen >> 16) & 0xff) as u8,
            ((hlen >> 8) & 0xff) as u8,
            (hlen & 0xff) as u8,
            0x01,
            0x04,
            0,
            0,
            0,
            1,
        ]);
        buf.extend_from_slice(hpack_block);
        buf
    }

    #[test]
    fn parses_tls_client_hello_with_grease_alpn_and_ja4() {
        let chrome = TransportProfile::for_browser_family(BrowserFamily::Chrome);
        let mut ciphers = vec![0x2a2a]; // GREASE
        ciphers.extend_from_slice(&chrome.tls.cipher_suites);
        let raw = build_client_hello(
            &ciphers,
            &["h2", "http/1.1"],
            &[0x4a4a, 0x0304, 0x0303],
            &[0x6a6a, 0x001d, 0x0017],
            Some("example.com"),
        );

        let parsed = parse_tls_client_hello(&raw).expect("parse ClientHello");
        assert!(parsed.has_grease);
        assert_eq!(parsed.client_version, 0x0303);
        assert_eq!(parsed.cipher_suites, chrome.tls.cipher_suites);
        assert_eq!(parsed.alpn_protocols, vec!["h2", "http/1.1"]);
        assert_eq!(parsed.supported_versions, vec![0x0304, 0x0303]);
        assert_eq!(parsed.sni.as_deref(), Some("example.com"));
        assert!(parsed.ja4_fingerprint.starts_with("t13d1504h2_"));
        assert!(parsed.ja3_string.starts_with("771,4865-4866-4867"));
    }

    #[test]
    fn parses_http2_settings_window_update_and_pseudo_header_order() {
        let chrome = TransportProfile::for_browser_family(BrowserFamily::Chrome);
        // HPACK static indices:
        // :method GET (2 -> 0x82), :authority literal (0x41 + "localhost"),
        // :scheme http (6 -> 0x86), :path / (4 -> 0x84)
        let mut hpack = vec![0x82, 0x41, 9];
        hpack.extend_from_slice(b"localhost");
        hpack.push(0x86);
        hpack.push(0x84);

        let wire = build_h2_wire(
            &chrome.http2.settings,
            chrome.http2.window_update_increment,
            &hpack,
        );
        let parsed = parse_http2_client_frames(&wire).expect("parse H2");
        assert!(parsed.preface_valid);
        assert_eq!(parsed.settings, chrome.http2.settings);
        assert_eq!(
            parsed.window_update_increment,
            chrome.http2.window_update_increment
        );
        assert_eq!(
            parsed.pseudo_header_order,
            vec![":method", ":authority", ":scheme", ":path"]
        );
    }

    #[test]
    fn audit_passes_when_declared_matches_observed_and_fails_on_mismatches() {
        let chrome = TransportProfile::for_browser_family(BrowserFamily::Chrome);
        let mut ciphers = vec![0x0a0a];
        ciphers.extend_from_slice(&chrome.tls.cipher_suites);
        let tls = parse_tls_client_hello(&build_client_hello(
            &ciphers,
            &["h2", "http/1.1"],
            &[0x0304, 0x0303],
            &[0x001d],
            None,
        ))
        .unwrap();
        let h2 = parse_http2_client_frames(&build_h2_wire(
            &chrome.http2.settings,
            chrome.http2.window_update_increment,
            &[0x82, 0x41, 1, b'x', 0x86, 0x84],
        ))
        .unwrap();

        let ok_report = audit_transport_alignment(
            &chrome,
            &ObservedTransportSignals {
                tls: Some(tls.clone()),
                http2: Some(h2.clone()),
                http3_attempted: false,
            },
        );
        assert!(
            ok_report.ok && ok_report.aligned,
            "expected clean audit, got: {:?}",
            ok_report.issues
        );

        // Compare Chrome wire signals against Firefox declared profile -> must report mismatches
        let firefox = TransportProfile::for_browser_family(BrowserFamily::Firefox);
        let bad_report = audit_transport_alignment(
            &firefox,
            &ObservedTransportSignals {
                tls: Some(tls),
                http2: Some(h2),
                http3_attempted: false,
            },
        );
        assert!(!bad_report.ok);
        assert!(bad_report
            .issues
            .iter()
            .any(|i| i.code == "tls_cipher_order_mismatch"));
        assert!(bad_report
            .issues
            .iter()
            .any(|i| i.code == "h2_settings_mismatch"));
        assert!(bad_report
            .issues
            .iter()
            .any(|i| i.code == "h2_pseudo_header_order_mismatch"));
    }

    #[test]
    fn profile_roundtrips_json_and_toml_files() {
        let chrome = TransportProfile::for_persona(&Persona::preset("chrome_mac_ja").unwrap());
        let dir = std::env::temp_dir().join(format!(
            "rscr_transport_profile_test_{}",
            std::process::id()
        ));
        let json_path = dir.join("chrome.json");
        let toml_path = dir.join("chrome.toml");

        chrome.save_to_file(&json_path).expect("save json");
        chrome.save_to_file(&toml_path).expect("save toml");

        let from_json = TransportProfile::load_from_file(&json_path).expect("load json");
        let from_toml = TransportProfile::load_from_file(&toml_path).expect("load toml");
        assert_eq!(chrome, from_json);
        assert_eq!(chrome, from_toml);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
