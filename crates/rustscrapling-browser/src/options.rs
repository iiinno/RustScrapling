//! Upstream browser-fetcher `additional_args`.
//!
//! Upstream keeps a Playwright `new_context()` options dictionary and applies
//! the caller's `additional_args` last, so they win over Scrapling's own
//! settings (`engines/_browsers/_base.py`:
//! `self._context_options.update(config.additional_args)`).
//!
//! This port has no Playwright, so [`parse_additional_args`] accepts exactly the
//! context options that have a CDP equivalent and
//! [`BrowserPage::apply_additional_args`] sends those commands. An option with
//! no equivalent here is refused with [`AdditionalArgsError::Unsupported`]
//! rather than silently dropped, and never reports success.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::{BrowserError, BrowserPage, PageSettings};

/// The Playwright context options [`parse_additional_args`] accepts.
pub const SUPPORTED_ADDITIONAL_ARGS: [&str; 13] = [
    "viewport",
    "screen",
    "device_scale_factor",
    "is_mobile",
    "has_touch",
    "locale",
    "timezone_id",
    "user_agent",
    "extra_http_headers",
    "ignore_https_errors",
    "java_script_enabled",
    "permissions",
    "geolocation",
];

/// Playwright context options this port knows and refuses on purpose: they need
/// machinery the CDP path does not have (a proxy adaptor that resolves
/// destinations, a recorder, a download manager, a service-worker policy).
/// Authentication for `proxy`/`http_credentials` is the owner's decision, so it
/// stays a typed refusal instead of an approximation.
pub const UNSUPPORTED_ADDITIONAL_ARGS: [&str; 13] = [
    "proxy",
    "http_credentials",
    "storage_state",
    "record_video_dir",
    "record_video_size",
    "record_har_path",
    "accept_downloads",
    "bypass_csp",
    "base_url",
    "offline",
    "service_workers",
    "color_scheme",
    "reduced_motion",
];

/// A geolocation override in Playwright's shape.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geolocation {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
}

/// Parsed `additional_args`. A field left `None` was not given, so the session
/// setting it would override stays as it is.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AdditionalArgs {
    pub viewport: Option<(u32, u32)>,
    pub screen: Option<(u32, u32)>,
    pub device_scale_factor: Option<f64>,
    pub is_mobile: Option<bool>,
    pub has_touch: Option<bool>,
    pub locale: Option<String>,
    pub timezone_id: Option<String>,
    pub user_agent: Option<String>,
    pub extra_http_headers: Option<BTreeMap<String, String>>,
    pub ignore_https_errors: Option<bool>,
    pub java_script_enabled: Option<bool>,
    /// Playwright permission names, e.g. `geolocation` or `clipboard-read`.
    pub permissions: Option<Vec<String>>,
    pub geolocation: Option<Geolocation>,
}

impl AdditionalArgs {
    /// True when the caller gave nothing, i.e. nothing has to be applied.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Return the `additional_args` keys set on this struct that are not
    /// supported by `backend` (for example, Chrome-only emulation/permission
    /// hooks on an external Lightpanda 1.0 CDP server).
    pub fn unsupported_for_backend(&self, backend: crate::BrowserBackend) -> Vec<&'static str> {
        if backend != crate::BrowserBackend::Lightpanda {
            return Vec::new();
        }
        let mut unsupported = Vec::new();
        if self.screen.is_some() {
            unsupported.push("screen");
        }
        if self.device_scale_factor.is_some() {
            unsupported.push("device_scale_factor");
        }
        if self.is_mobile.is_some() {
            unsupported.push("is_mobile");
        }
        if self.has_touch.is_some() {
            unsupported.push("has_touch");
        }
        if self.ignore_https_errors.is_some() {
            unsupported.push("ignore_https_errors");
        }
        if self.permissions.is_some() {
            unsupported.push("permissions");
        }
        if self.geolocation.is_some() {
            unsupported.push("geolocation");
        }
        unsupported
    }

    /// Returns `true` when applying these options on `backend` requires
    /// escalating to Native Chrome according to [`crate::BrowserBackend::fallback_policy`].
    pub fn requires_chrome_fallback(&self, backend: crate::BrowserBackend) -> bool {
        backend.fallback_policy().fallback_on_unsupported_cdp
            && !self.unsupported_for_backend(backend).is_empty()
    }
}

/// Why `additional_args` was refused. `Unsupported` is a known upstream option
/// with no CDP equivalent here; `Invalid` is a supported key with a value this
/// port cannot apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdditionalArgsError {
    NotAnObject,
    Unsupported { key: String },
    Invalid { key: String, reason: String },
}

impl std::fmt::Display for AdditionalArgsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnObject => write!(f, "additional_args must be an object"),
            Self::Unsupported { key } => write!(
                f,
                "unsupported additional_args option '{key}': this port has no CDP equivalent"
            ),
            Self::Invalid { key, reason } => {
                write!(f, "invalid additional_args option '{key}': {reason}")
            }
        }
    }
}

impl std::error::Error for AdditionalArgsError {}

impl From<AdditionalArgsError> for BrowserError {
    fn from(error: AdditionalArgsError) -> Self {
        BrowserError::InvalidArgument(error.to_string())
    }
}

/// Parse upstream `additional_args` into the options this port can apply.
pub fn parse_additional_args(value: &Value) -> Result<AdditionalArgs, AdditionalArgsError> {
    let Value::Object(options) = value else {
        return Err(AdditionalArgsError::NotAnObject);
    };
    let mut parsed = AdditionalArgs::default();
    for (key, value) in options {
        if value.is_null() {
            continue;
        }
        let key_name = key.as_str();
        match key_name {
            "viewport" => parsed.viewport = Some(size(key, value)?),
            "screen" => parsed.screen = Some(size(key, value)?),
            "device_scale_factor" => {
                parsed.device_scale_factor = Some(
                    value
                        .as_f64()
                        .filter(|scale| scale.is_finite() && *scale > 0.0)
                        .ok_or_else(|| AdditionalArgsError::Invalid {
                            key: key.clone(),
                            reason: "expected a positive number".into(),
                        })?,
                )
            }
            "is_mobile" => parsed.is_mobile = Some(boolean(key, value)?),
            "has_touch" => parsed.has_touch = Some(boolean(key, value)?),
            "locale" => parsed.locale = Some(text(key, value)?),
            "timezone_id" => parsed.timezone_id = Some(text(key, value)?),
            "user_agent" => parsed.user_agent = Some(text(key, value)?),
            "extra_http_headers" => {
                parsed.extra_http_headers = Some(headers(key, value)?);
            }
            "ignore_https_errors" => parsed.ignore_https_errors = Some(boolean(key, value)?),
            "java_script_enabled" => parsed.java_script_enabled = Some(boolean(key, value)?),
            "permissions" => {
                let Value::Array(items) = value else {
                    return Err(AdditionalArgsError::Invalid {
                        key: key.clone(),
                        reason: "expected a list of permission names".into(),
                    });
                };
                let mut names = Vec::with_capacity(items.len());
                for item in items {
                    let name = item.as_str().ok_or_else(|| AdditionalArgsError::Invalid {
                        key: key.clone(),
                        reason: "permission names must be strings".into(),
                    })?;
                    if cdp_permission(name).is_none() {
                        return Err(AdditionalArgsError::Unsupported {
                            key: format!("permissions:{name}"),
                        });
                    }
                    names.push(name.to_owned());
                }
                parsed.permissions = Some(names);
            }
            "geolocation" => {
                let field = |name: &str| {
                    value.get(name).and_then(Value::as_f64).ok_or_else(|| {
                        AdditionalArgsError::Invalid {
                            key: key.clone(),
                            reason: format!("geolocation.{name} must be a number"),
                        }
                    })
                };
                parsed.geolocation = Some(Geolocation {
                    latitude: field("latitude")?,
                    longitude: field("longitude")?,
                    accuracy: value.get("accuracy").and_then(Value::as_f64).unwrap_or(0.0),
                });
            }
            other => return Err(AdditionalArgsError::Unsupported { key: other.into() }),
        }
    }
    Ok(parsed)
}

fn text(key: &str, value: &Value) -> Result<String, AdditionalArgsError> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| AdditionalArgsError::Invalid {
            key: key.to_owned(),
            reason: "expected a string".into(),
        })
}

fn boolean(key: &str, value: &Value) -> Result<bool, AdditionalArgsError> {
    value.as_bool().ok_or_else(|| AdditionalArgsError::Invalid {
        key: key.to_owned(),
        reason: "expected true or false".into(),
    })
}

fn size(key: &str, value: &Value) -> Result<(u32, u32), AdditionalArgsError> {
    let dimension = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_u64)
            .filter(|size| *size > 0 && *size <= u32::MAX as u64)
            .map(|size| size as u32)
            .ok_or_else(|| AdditionalArgsError::Invalid {
                key: key.to_owned(),
                reason: format!("{key}.{name} must be a positive integer"),
            })
    };
    Ok((dimension("width")?, dimension("height")?))
}

fn headers(key: &str, value: &Value) -> Result<BTreeMap<String, String>, AdditionalArgsError> {
    let Value::Object(entries) = value else {
        return Err(AdditionalArgsError::Invalid {
            key: key.to_owned(),
            reason: "expected an object of header names and values".into(),
        });
    };
    let mut headers = BTreeMap::new();
    for (name, header) in entries {
        let header = header
            .as_str()
            .ok_or_else(|| AdditionalArgsError::Invalid {
                key: key.to_owned(),
                reason: format!("header '{name}' must be a string"),
            })?;
        headers.insert(name.clone(), header.to_owned());
    }
    Ok(headers)
}

/// Playwright permission name → CDP `Browser.PermissionType`.
fn cdp_permission(name: &str) -> Option<&'static str> {
    Some(match name {
        "geolocation" => "geolocation",
        "notifications" => "notifications",
        "camera" => "videoCapture",
        "microphone" => "audioCapture",
        "clipboard-read" | "clipboard-write" => "clipboardReadWrite",
        "background-sync" => "backgroundSync",
        "midi" => "midi",
        "midi-sysex" => "midiSysex",
        "payment-handler" => "paymentHandler",
        "idle-detection" => "idleDetection",
        "local-fonts" => "localFonts",
        "storage-access" => "storageAccess",
        "window-management" => "windowManagement",
        _ => return None,
    })
}

impl BrowserPage {
    /// Apply `additional_args` after the session settings, so they win. The
    /// order mirrors upstream's `_context_options.update(...)`.
    pub async fn apply_additional_args(&self, args: &AdditionalArgs) -> Result<(), BrowserError> {
        if args.is_empty() {
            return Ok(());
        }
        let overrides = PageSettings {
            locale: args.locale.clone(),
            timezone_id: args.timezone_id.clone(),
            accept_language: None,
            user_agent: args.user_agent.clone(),
            headless: false,
            cookies: Vec::new(),
            viewport: None,
            ..PageSettings::default()
        };
        if args.locale.is_some() || args.timezone_id.is_some() || args.user_agent.is_some() {
            // Shares the settings path, including the timezone read-back check.
            self.apply_settings(&overrides).await?;
        }
        let scale = args.device_scale_factor.unwrap_or(1.0);
        let mobile = args.is_mobile.unwrap_or(false);
        if args.viewport.is_some()
            || args.screen.is_some()
            || args.device_scale_factor.is_some()
            || args.is_mobile.is_some()
        {
            // Upstream's own context options use 1920x1080, so a metrics
            // option given without `viewport` refines that base, not an empty
            // one: CDP requires a size.
            let (width, height) = args.viewport.unwrap_or((1920, 1080));
            let (screen_width, screen_height) = args.screen.unwrap_or((width, height));
            self.raw(
                "Emulation.setDeviceMetricsOverride",
                json!({"width": width, "height": height, "deviceScaleFactor": scale,
                    "mobile": mobile, "screenWidth": screen_width, "screenHeight": screen_height}),
            )
            .await?;
        }
        if let Some(has_touch) = args.has_touch {
            self.raw(
                "Emulation.setTouchEmulationEnabled",
                json!({"enabled": has_touch, "maxTouchPoints": if has_touch { 5 } else { 1 }}),
            )
            .await?;
        }
        if let Some(ignore) = args.ignore_https_errors {
            self.raw(
                "Security.setIgnoreCertificateErrors",
                json!({"ignore": ignore}),
            )
            .await?;
        }
        if let Some(enabled) = args.java_script_enabled {
            self.raw(
                "Emulation.setScriptExecutionDisabled",
                json!({"value": !enabled}),
            )
            .await?;
        }
        if let Some(headers) = &args.extra_http_headers {
            self.set_extra_headers(headers).await?;
        }
        if let Some(permissions) = &args.permissions {
            if permissions.is_empty() {
                self.raw("Browser.resetPermissions", json!({})).await?;
            } else {
                let mut kinds = Vec::with_capacity(permissions.len());
                for permission in permissions {
                    let kind = cdp_permission(permission).ok_or_else(|| {
                        BrowserError::InvalidArgument(format!(
                            "unsupported additional_args permission '{permission}'"
                        ))
                    })?;
                    kinds.push(kind);
                }
                self.raw("Browser.grantPermissions", json!({"permissions": kinds}))
                    .await?;
            }
        }
        if let Some(geolocation) = &args.geolocation {
            self.raw(
                "Emulation.setGeolocationOverride",
                json!({"latitude": geolocation.latitude,
                    "longitude": geolocation.longitude,
                    "accuracy": geolocation.accuracy}),
            )
            .await?;
        }
        Ok(())
    }

    /// Parse and apply the JSON form a fetch call receives.
    pub async fn apply_additional_args_json(&self, value: &Value) -> Result<(), BrowserError> {
        let args = parse_additional_args(value)?;
        self.apply_additional_args(&args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_option_this_port_applies_is_parsed() {
        let args = parse_additional_args(&json!({
            "viewport": {"width": 1280, "height": 720},
            "screen": {"width": 2560, "height": 1440},
            "device_scale_factor": 2.0,
            "is_mobile": true,
            "has_touch": true,
            "locale": "ja-JP",
            "timezone_id": "Asia/Tokyo",
            "user_agent": "agent/1",
            "extra_http_headers": {"x-test": "yes"},
            "ignore_https_errors": true,
            "java_script_enabled": false,
            "permissions": ["geolocation", "notifications", "clipboard-read"],
            "geolocation": {"latitude": 35.68, "longitude": 139.76, "accuracy": 20}
        }))
        .expect("all supported options parse");
        assert_eq!(args.viewport, Some((1280, 720)));
        assert_eq!(args.screen, Some((2560, 1440)));
        assert_eq!(args.device_scale_factor, Some(2.0));
        assert_eq!(args.is_mobile, Some(true));
        assert_eq!(args.has_touch, Some(true));
        assert_eq!(args.locale.as_deref(), Some("ja-JP"));
        assert_eq!(args.timezone_id.as_deref(), Some("Asia/Tokyo"));
        assert_eq!(args.user_agent.as_deref(), Some("agent/1"));
        assert_eq!(
            args.extra_http_headers
                .as_ref()
                .and_then(|headers| headers.get("x-test"))
                .map(String::as_str),
            Some("yes")
        );
        assert_eq!(args.ignore_https_errors, Some(true));
        assert_eq!(args.java_script_enabled, Some(false));
        assert_eq!(
            args.permissions
                .as_deref()
                .map(|names| names.join(","))
                .as_deref(),
            Some("geolocation,notifications,clipboard-read")
        );
        assert_eq!(
            args.geolocation,
            Some(Geolocation {
                latitude: 35.68,
                longitude: 139.76,
                accuracy: 20.0
            })
        );
        assert!(!args.is_empty());
    }

    #[test]
    fn an_empty_object_is_no_work_and_null_fields_are_ignored() {
        assert!(parse_additional_args(&json!({})).unwrap().is_empty());
        assert_eq!(
            parse_additional_args(&json!({"storage_state": null})).unwrap(),
            AdditionalArgs::default()
        );
    }

    #[test]
    fn options_without_a_cdp_equivalent_are_refused_by_name() {
        for (value, key) in [
            (json!({"proxy": {"server": "http://127.0.0.1:9"}}), "proxy"),
            (
                json!({"http_credentials": {"username": "u", "pw": "p"}}),
                "http_credentials",
            ),
            (json!({"service_workers": "block"}), "service_workers"),
            (json!({"record_video_dir": "/tmp"}), "record_video_dir"),
            (json!({"something_else": 1}), "something_else"),
            (
                json!({"permissions": ["geolocation", "magnetometer"]}),
                "permissions:magnetometer",
            ),
        ] {
            match parse_additional_args(&value) {
                Err(AdditionalArgsError::Unsupported { key: refused }) => {
                    assert_eq!(refused, key, "{value}")
                }
                other => panic!("{value}: {other:?}"),
            }
        }
        // The typed error reaches callers as a typed argument error.
        let error: BrowserError = AdditionalArgsError::Unsupported {
            key: "proxy".into(),
        }
        .into();
        assert!(matches!(error, BrowserError::InvalidArgument(_)));
        assert!(error
            .to_string()
            .contains("unsupported additional_args option"));
    }

    #[test]
    fn wrong_shapes_and_non_objects_are_typed_errors() {
        assert_eq!(
            parse_additional_args(&json!("viewport")),
            Err(AdditionalArgsError::NotAnObject)
        );
        for value in [
            json!({"viewport": {"width": 0, "height": 720}}),
            json!({"viewport": {"width": 1280}}),
            json!({"locale": 1}),
            json!({"has_touch": "yes"}),
            json!({"device_scale_factor": 0}),
            json!({"permissions": "geolocation"}),
            json!({"geolocation": {"latitude": 1}}),
            json!({"extra_http_headers": {"x": 1}}),
        ] {
            assert!(
                matches!(
                    parse_additional_args(&value),
                    Err(AdditionalArgsError::Invalid { .. })
                ),
                "{value}"
            );
        }
    }

    #[test]
    fn every_supported_option_is_listed_once() {
        for key in SUPPORTED_ADDITIONAL_ARGS {
            assert!(!UNSUPPORTED_ADDITIONAL_ARGS.contains(&key), "{key}");
        }
        // Each advertised key really parses on its own, so the list cannot drift
        // away from the parser.
        let samples = [
            ("viewport", json!({"width": 1, "height": 1})),
            ("screen", json!({"width": 1, "height": 1})),
            ("device_scale_factor", json!(1.0)),
            ("is_mobile", json!(false)),
            ("has_touch", json!(false)),
            ("locale", json!("en-US")),
            ("timezone_id", json!("UTC")),
            ("user_agent", json!("a")),
            ("extra_http_headers", json!({"x": "y"})),
            ("ignore_https_errors", json!(false)),
            ("java_script_enabled", json!(true)),
            ("permissions", json!([])),
            ("geolocation", json!({"latitude": 0.0, "longitude": 0.0})),
        ];
        assert_eq!(samples.len(), SUPPORTED_ADDITIONAL_ARGS.len());
        for (key, value) in samples {
            assert!(SUPPORTED_ADDITIONAL_ARGS.contains(&key), "{key}");
            let mut object = serde_json::Map::new();
            object.insert(key.to_owned(), value);
            assert!(
                parse_additional_args(&Value::Object(object)).is_ok(),
                "{key}"
            );
        }
    }

    #[test]
    fn lightpanda_flags_chrome_only_additional_args_for_fallback() {
        let basic = parse_additional_args(&json!({
            "viewport": {"width": 1280, "height": 720},
            "user_agent": "agent/1",
            "extra_http_headers": {"x-test": "yes"},
            "locale": "en-US"
        }))
        .unwrap();
        assert!(basic
            .unsupported_for_backend(crate::BrowserBackend::Lightpanda)
            .is_empty());
        assert!(!basic.requires_chrome_fallback(crate::BrowserBackend::Lightpanda));

        let chrome_only = parse_additional_args(&json!({
            "permissions": ["geolocation"],
            "geolocation": {"latitude": 35.68, "longitude": 139.76}
        }))
        .unwrap();
        let unsupported = chrome_only.unsupported_for_backend(crate::BrowserBackend::Lightpanda);
        assert_eq!(unsupported, vec!["permissions", "geolocation"]);
        assert!(chrome_only.requires_chrome_fallback(crate::BrowserBackend::Lightpanda));
        assert!(!chrome_only.requires_chrome_fallback(crate::BrowserBackend::Chrome));
    }
}
