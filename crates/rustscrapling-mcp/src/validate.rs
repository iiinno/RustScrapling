//! Upstream `scrapling.engines._browsers._validators` for the MCP surface.
//!
//! Pinned source (`D4Vinci/Scrapling@95cf9019ab5a5d6f3e9654b7ef1c6a26e29dc5c0`,
//! `scrapling/engines/_browsers/_validators.py`): browser options are a
//! dictionary validated by msgspec.
//!
//! * `validate(params, model)` converts the dictionary into `PlaywrightConfig`
//!   (35 fields) or `StealthConfig` (+4 stealth fields) and turns a msgspec
//!   `ValidationError` into `TypeError("Invalid argument type: ...")`.
//! * `validate_fetch(method_kwargs, session, model)` validates only the keys a
//!   fetch call overrides and leaves the rest at the session's values.
//! * Both raise `TypeError("capture_xhr was removed; use record_requests=True
//!   and session.network.")` before any conversion, and both ignore keys the
//!   model does not declare (msgspec's default `forbid_unknown_fields=False`).
//! * `PlaywrightConfig.__post_init__` adds cross-field rules. The ones that can
//!   be expressed here are enforced: a callable `page_action`/`page_setup` and
//!   a `ProxyRotator` are refused by name (which is also why upstream's
//!   `proxy` XOR `proxy_rotator` rule cannot be reached from MCP). The rest
//!   stay where upstream puts them for this port: `block_ads` is the pinned
//!   ad-domain union in `rustscrapling_browser::resolve_blocked_domains`,
//!   `cdp_url` is checked when the endpoint is dialled (`check_cdp_endpoint`),
//!   and `init_script`/`executable_path` are reported by the launch as typed
//!   errors. `StealthConfig` additionally raises `timeout` to 60 s when
//!   `solve_cloudflare` is set; that floor is applied to the request
//!   ([`fetch_timeout_ms`]).
//!
//! Rust has no msgspec model and no way to express a Python callable, so the
//! same acceptance rules are kept in a table over the pinned field list and
//! applied at the MCP entry points, before a browser exists. The MCP input
//! schemas (`src/tools.json`) expose a subset of these keys; a key outside a
//! tool's schema is refused earlier, by name, in `RustScraplingMcp::execute_tool`.

use serde_json::{Map, Value};

use crate::backend::BackendError;

/// Which upstream config model a call validates against. The MCP browser
/// tools build a stealth session (`browser_open`, `browser_fetch_once`) or
/// fetch on one (`browser_fetch`), so both use `StealthConfig` upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigModel {
    /// Upstream `PlaywrightConfig`.
    Playwright,
    /// Upstream `StealthConfig`: `PlaywrightConfig` plus four stealth fields.
    Stealth,
}

/// The JSON shape an upstream field accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bool,
    /// `Annotated[int, Meta(ge=.., le=..)]`.
    Int {
        min: i64,
        max: i64,
    },
    /// `Annotated[float, Meta(ge=0)]`: an int is accepted, a negative is not.
    Seconds,
    /// `str` / `str | None`.
    Text,
    /// `Literal[...]`.
    TextEnum(&'static [&'static str]),
    /// `Dict` / `Dict[str, str]`.
    Object,
    /// `Dict[str, str]` with every value a string.
    StringMap,
    /// `List[str]` / `Set[str]`.
    TextList,
    /// `str | Dict[str, str] | Tuple`.
    Proxy,
    /// `Sequence[SetCookieParam]`: msgspec accepts any object per cookie.
    Cookies,
    /// A value JSON cannot carry (a Python callable, a `ProxyRotator`); the
    /// payload is the upstream type named in the refusal.
    NotExpressible(&'static str),
}

struct Field {
    name: &'static str,
    kind: Kind,
    /// `X` (false) versus `X | None` / a defaulted field (true) upstream.
    nullable: bool,
    /// Declared by `StealthConfig` rather than `PlaywrightConfig`.
    stealth_only: bool,
}

const fn field(name: &'static str, kind: Kind, nullable: bool) -> Field {
    Field {
        name,
        kind,
        nullable,
        stealth_only: false,
    }
}

const fn stealth_field(name: &'static str, kind: Kind, nullable: bool) -> Field {
    Field {
        name,
        kind,
        nullable,
        stealth_only: true,
    }
}

const WAIT_STATES: &[&str] = &["attached", "detached", "hidden", "visible"];
/// Upstream cookie `sameSite` literal (`core/_types.py`).
const SAME_SITE: &[&str] = &["Lax", "None", "Strict"];

/// `PlaywrightConfig` (35) then `StealthConfig`'s four extra fields, in the
/// pinned declaration order.
const FIELDS: &[Field] = &[
    field("max_pages", Kind::Int { min: 1, max: 50 }, false),
    field("headless", Kind::Bool, false),
    field("disable_resources", Kind::Bool, false),
    field("network_idle", Kind::Bool, false),
    field("load_dom", Kind::Bool, false),
    field("pierce_shadow", Kind::Bool, false),
    field("wait_selector", Kind::Text, true),
    field("wait_selector_state", Kind::TextEnum(WAIT_STATES), false),
    field("cookies", Kind::Cookies, true),
    field("google_search", Kind::Bool, false),
    field("wait", Kind::Seconds, false),
    field("timezone_id", Kind::Text, true),
    field(
        "page_action",
        Kind::NotExpressible("a Python callable"),
        true,
    ),
    field(
        "page_setup",
        Kind::NotExpressible("a Python callable"),
        true,
    ),
    field("proxy", Kind::Proxy, true),
    field(
        "proxy_rotator",
        Kind::NotExpressible("a ProxyRotator instance"),
        true,
    ),
    field("extra_headers", Kind::StringMap, true),
    field("timeout", Kind::Seconds, false),
    field("init_script", Kind::Text, true),
    field("user_data_dir", Kind::Text, false),
    field("selector_config", Kind::Object, true),
    field("additional_args", Kind::Object, true),
    field("locale", Kind::Text, true),
    field("real_chrome", Kind::Bool, false),
    field("cdp_url", Kind::Text, true),
    field("useragent", Kind::Text, true),
    field("extra_flags", Kind::TextList, true),
    field("blocked_domains", Kind::TextList, true),
    field("block_ads", Kind::Bool, false),
    field("retries", Kind::Int { min: 1, max: 10 }, false),
    field("retry_delay", Kind::Seconds, false),
    field("record_requests", Kind::Bool, false),
    field(
        "max_recorded_requests",
        Kind::Int {
            min: 1,
            max: i64::MAX,
        },
        false,
    ),
    field("executable_path", Kind::Text, true),
    field("dns_over_https", Kind::Bool, false),
    stealth_field("allow_webgl", Kind::Bool, false),
    stealth_field("hide_canvas", Kind::Bool, false),
    stealth_field("block_webrtc", Kind::Bool, false),
    stealth_field("solve_cloudflare", Kind::Bool, false),
];

/// The option upstream removed in v0.5 and refuses by name.
pub(crate) const REMOVED_FETCH_OPTION: &str = "capture_xhr";

/// Upstream `TypeError("capture_xhr was removed; ...")`.
pub(crate) const REMOVED_FETCH_OPTION_MESSAGE: &str =
    "capture_xhr was removed; use record_requests=True and session.network.";

/// Upstream `StealthConfig.__post_init__`: a Cloudflare solve needs at least
/// 60 s, so the request timeout is raised to it.
pub(crate) const SOLVE_CLOUDFLARE_MIN_TIMEOUT_MS: f64 = 60_000.0;

/// Upstream `StealthConfig.__post_init__` timeout floor for `solve_cloudflare`.
pub(crate) fn fetch_timeout_ms(timeout_ms: f64, solve_cloudflare: bool) -> f64 {
    if solve_cloudflare {
        timeout_ms.max(SOLVE_CLOUDFLARE_MIN_TIMEOUT_MS)
    } else {
        timeout_ms
    }
}

/// The tools upstream validates with `validate`/`validate_fetch`: they either
/// construct a stealth session or fetch through one.
pub(crate) fn validates_fetch_options(tool: &str) -> bool {
    matches!(
        tool,
        "browser_open" | "browser_fetch" | "browser_fetch_once"
    )
}

fn invalid(name: &str, expected: &str) -> BackendError {
    // Upstream wraps msgspec's message as `Invalid argument type: <detail>`;
    // the field name is what a caller can act on.
    BackendError::new(
        "invalid_arguments",
        format!("Invalid argument type: '{name}' {expected}"),
    )
}

/// O(1) compile-time lookup of a field's index in `FIELDS`.
fn field_index(name: &str) -> Option<usize> {
    match name {
        "max_pages" => Some(0),
        "headless" => Some(1),
        "disable_resources" => Some(2),
        "network_idle" => Some(3),
        "load_dom" => Some(4),
        "pierce_shadow" => Some(5),
        "wait_selector" => Some(6),
        "wait_selector_state" => Some(7),
        "cookies" => Some(8),
        "google_search" => Some(9),
        "wait" => Some(10),
        "timezone_id" => Some(11),
        "page_action" => Some(12),
        "page_setup" => Some(13),
        "proxy" => Some(14),
        "proxy_rotator" => Some(15),
        "extra_headers" => Some(16),
        "timeout" => Some(17),
        "init_script" => Some(18),
        "user_data_dir" => Some(19),
        "selector_config" => Some(20),
        "additional_args" => Some(21),
        "locale" => Some(22),
        "real_chrome" => Some(23),
        "cdp_url" => Some(24),
        "useragent" => Some(25),
        "extra_flags" => Some(26),
        "blocked_domains" => Some(27),
        "block_ads" => Some(28),
        "retries" => Some(29),
        "retry_delay" => Some(30),
        "record_requests" => Some(31),
        "max_recorded_requests" => Some(32),
        "executable_path" => Some(33),
        "dns_over_https" => Some(34),
        "allow_webgl" => Some(35),
        "hide_canvas" => Some(36),
        "block_webrtc" => Some(37),
        "solve_cloudflare" => Some(38),
        _ => None,
    }
}

/// Upstream `validate(params, model)`: refuse `capture_xhr`, then check every
/// declared field the caller supplied. Keys outside the model are ignored,
/// exactly like msgspec's `convert` without `forbid_unknown_fields`.
pub(crate) fn validate(
    params: &Map<String, Value>,
    model: ConfigModel,
) -> Result<(), BackendError> {
    reject_removed_fetch_option(params)?;
    for (key, value) in params {
        let Some(idx) = field_index(key.as_str()) else {
            continue;
        };
        let definition = &FIELDS[idx];
        if definition.stealth_only && model == ConfigModel::Playwright {
            continue;
        }
        check(definition, value)?;
    }
    Ok(())
}

/// Upstream `validate_fetch(method_kwargs, session, model)`. Its only
/// observable rules are the `capture_xhr` refusal and validating the keys the
/// call overrides — validating what is present *is* that behaviour, because
/// the session's own values never appear in a fetch call's arguments.
pub(crate) fn validate_fetch(
    params: &Map<String, Value>,
    model: ConfigModel,
) -> Result<(), BackendError> {
    validate(params, model)
}

/// Upstream `validate`/`validate_fetch`'s first statement, applied before the
/// tool's own input schema (which would only call the key unknown).
pub(crate) fn reject_removed_fetch_option(params: &Map<String, Value>) -> Result<(), BackendError> {
    if params.contains_key(REMOVED_FETCH_OPTION) {
        return Err(BackendError::new(
            "invalid_arguments",
            REMOVED_FETCH_OPTION_MESSAGE,
        ));
    }
    Ok(())
}

fn check(definition: &Field, value: &Value) -> Result<(), BackendError> {
    if let Kind::NotExpressible(type_name) = definition.kind {
        if !value.is_null() {
            return Err(BackendError::new(
                "unsupported_option",
                format!(
                    "'{}' is {type_name} upstream and cannot be passed over MCP",
                    definition.name
                ),
            ));
        }
        return Ok(());
    }
    if value.is_null() {
        return if definition.nullable {
            Ok(())
        } else {
            Err(invalid(definition.name, "must not be null"))
        };
    }
    if accepts(definition.kind, value) {
        return Ok(());
    }
    Err(invalid(definition.name, &expected(definition.kind)))
}

fn accepts(kind: Kind, value: &Value) -> bool {
    match kind {
        Kind::Bool => value.is_boolean(),
        Kind::Int { min, max } => value
            .as_i64()
            .is_some_and(|number| number >= min && number <= max),
        Kind::Seconds => value
            .as_f64()
            .is_some_and(|number| number.is_finite() && number >= 0.0),
        Kind::Text => value.is_string(),
        Kind::TextEnum(allowed) => value.as_str().is_some_and(|text| allowed.contains(&text)),
        Kind::Object => value.is_object(),
        Kind::StringMap => value
            .as_object()
            .is_some_and(|map| map.values().all(Value::is_string)),
        Kind::TextList => value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string)),
        Kind::Proxy => match value {
            Value::String(_) => true,
            Value::Object(map) => map.values().all(Value::is_string),
            Value::Array(items) => items.iter().all(Value::is_string),
            _ => false,
        },
        Kind::Cookies => value
            .as_array()
            .is_some_and(|items| items.iter().all(cookie_is_an_object)),
        Kind::NotExpressible(_) => false,
    }
}

/// Upstream `SetCookieParam` is a `total=False` `TypedDict`, so msgspec
/// accepts any object; Playwright then rejects the fields it needs.
fn cookie_is_an_object(cookie: &Value) -> bool {
    let Some(cookie) = cookie.as_object() else {
        return false;
    };
    let text = |key: &str| {
        cookie
            .get(key)
            .is_none_or(|value| value.is_null() || value.is_string())
    };
    let flag = |key: &str| {
        cookie
            .get(key)
            .is_none_or(|value| value.is_null() || value.is_boolean())
    };
    let same_site = cookie.get("sameSite").is_none_or(|value| {
        value.is_null() || value.as_str().is_some_and(|site| SAME_SITE.contains(&site))
    });
    text("name")
        && text("value")
        && text("url")
        && text("domain")
        && text("path")
        && text("partitionKey")
        && cookie
            .get("expires")
            .is_none_or(|value| value.is_null() || value.is_number())
        && flag("httpOnly")
        && flag("secure")
        && same_site
}

fn expected(kind: Kind) -> String {
    match kind {
        Kind::Bool => "must be boolean".to_owned(),
        Kind::Int { min, max } if max == i64::MAX => {
            format!("must be an integer of at least {min}")
        }
        Kind::Int { min, max } => format!("must be an integer between {min} and {max}"),
        Kind::Seconds => "must be a nonnegative number".to_owned(),
        Kind::Text => "must be a string".to_owned(),
        Kind::TextEnum(allowed) => format!("must be one of {}", allowed.join(", ")),
        Kind::Object => "must be an object".to_owned(),
        Kind::StringMap => "must be an object of strings".to_owned(),
        Kind::TextList => "must be a list of strings".to_owned(),
        Kind::Proxy => {
            "must be a URL string, an object of strings, or a list of strings".to_owned()
        }
        Kind::Cookies => "must be a list of cookie objects".to_owned(),
        Kind::NotExpressible(type_name) => format!("cannot be {type_name} over MCP"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The pinned declaration order, so a field cannot be dropped, renamed or
    /// silently re-typed without this test and the table agreeing.
    const UPSTREAM_FIELDS: &[&str] = &[
        // `PlaywrightConfig`, `_validators.py:47-84`.
        "max_pages",
        "headless",
        "disable_resources",
        "network_idle",
        "load_dom",
        "pierce_shadow",
        "wait_selector",
        "wait_selector_state",
        "cookies",
        "google_search",
        "wait",
        "timezone_id",
        "page_action",
        "page_setup",
        "proxy",
        "proxy_rotator",
        "extra_headers",
        "timeout",
        "init_script",
        "user_data_dir",
        "selector_config",
        "additional_args",
        "locale",
        "real_chrome",
        "cdp_url",
        "useragent",
        "extra_flags",
        "blocked_domains",
        "block_ads",
        "retries",
        "retry_delay",
        "record_requests",
        "max_recorded_requests",
        "executable_path",
        "dns_over_https",
        // `StealthConfig`, `_validators.py:132-135`.
        "allow_webgl",
        "hide_canvas",
        "block_webrtc",
        "solve_cloudflare",
    ];

    /// One value the upstream model accepts, and one it refuses, per kind.
    fn samples() -> Vec<(&'static str, Value, Value)> {
        vec![
            ("max_pages", json!(2), json!(51)),
            ("headless", json!(false), json!("false")),
            ("disable_resources", json!(true), json!(1)),
            ("network_idle", json!(true), json!("yes")),
            ("load_dom", json!(true), json!([true])),
            ("pierce_shadow", json!(true), json!(null)),
            ("wait_selector", json!("#ready"), json!(7)),
            ("wait_selector_state", json!("visible"), json!("ready")),
            (
                "cookies",
                json!([{"name": "a", "value": "b"}]),
                json!("a=b"),
            ),
            ("google_search", json!(false), json!("google")),
            ("wait", json!(250), json!(-1)),
            ("timezone_id", json!("Asia/Tokyo"), json!(9)),
            ("page_action", json!(null), json!("scroll")),
            ("page_setup", json!(null), json!(0)),
            ("proxy", json!("http://127.0.0.1:9"), json!(7)),
            ("proxy_rotator", json!(null), json!(["http://127.0.0.1:9"])),
            ("extra_headers", json!({"X-A": "1"}), json!({"X-A": 1})),
            ("timeout", json!(30_000), json!(-0.5)),
            ("init_script", json!("/tmp/init.js"), json!([])),
            ("user_data_dir", json!("/tmp/profile"), json!(false)),
            ("selector_config", json!({}), json!("config")),
            ("additional_args", json!({"has_touch": true}), json!(true)),
            ("locale", json!("ja-JP"), json!(81)),
            ("real_chrome", json!(true), json!("chrome")),
            ("cdp_url", json!("ws://127.0.0.1:9/devtools"), json!({})),
            ("useragent", json!("RustScrapling/1.0"), json!(1)),
            (
                "extra_flags",
                json!(["--no-sandbox"]),
                json!("--no-sandbox"),
            ),
            (
                "blocked_domains",
                json!(["ads.test"]),
                json!({"ads.test": 1}),
            ),
            ("block_ads", json!(true), json!("ads")),
            ("retries", json!(2), json!(0)),
            ("retry_delay", json!(0.5), json!(-1)),
            ("record_requests", json!(true), json!("records")),
            ("max_recorded_requests", json!(10), json!(0)),
            ("executable_path", json!("/usr/bin/chromium"), json!(0)),
            ("dns_over_https", json!(false), json!("doh")),
            ("allow_webgl", json!(true), json!("webgl")),
            ("hide_canvas", json!(true), json!(1)),
            ("block_webrtc", json!(true), json!("rtc")),
            ("solve_cloudflare", json!(true), json!("yes")),
        ]
    }

    fn params(pairs: &[(&str, Value)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect()
    }

    #[test]
    fn the_field_table_is_the_pinned_upstream_model() {
        let table: Vec<&str> = FIELDS.iter().map(|field| field.name).collect();
        assert_eq!(table, UPSTREAM_FIELDS);
        for (idx, field) in FIELDS.iter().enumerate() {
            assert_eq!(field_index(field.name), Some(idx), "{}", field.name);
        }
        assert_eq!(field_index("not_a_field"), None);
        assert_eq!(
            FIELDS.iter().filter(|field| !field.stealth_only).count(),
            35,
            "PlaywrightConfig declares 35 fields"
        );
        assert_eq!(
            FIELDS.iter().filter(|field| field.stealth_only).count(),
            4,
            "StealthConfig adds 4 fields"
        );
    }

    #[test]
    fn every_model_field_accepts_its_upstream_value_and_refuses_the_wrong_type() {
        for (name, accepted, refused) in samples() {
            let ok = validate(&params(&[(name, accepted.clone())]), ConfigModel::Stealth);
            assert!(ok.is_ok(), "{name} must accept {accepted}: {ok:?}");
            let rejected = validate(&params(&[(name, refused.clone())]), ConfigModel::Stealth);
            let error = rejected.expect_err(&format!("{name} must refuse {refused}"));
            if name == "page_action" || name == "page_setup" || name == "proxy_rotator" {
                // A Python callable / ProxyRotator: named, and not a type error.
                assert_eq!(error.kind, "unsupported_option", "{name}: {error:?}");
            } else {
                assert_eq!(error.kind, "invalid_arguments", "{name}: {error:?}");
                assert!(
                    error.message.contains(&format!("'{name}'")),
                    "{name}: {}",
                    error.message
                );
            }
        }
    }

    #[test]
    fn the_stealth_model_only_differs_by_its_four_extra_fields() {
        // `solve_cloudflare` is not a `PlaywrightConfig` field: msgspec ignores
        // it there, so the Playwright model must not refuse a value either.
        let stealth_only = params(&[("solve_cloudflare", json!("not a bool"))]);
        assert!(validate(&stealth_only, ConfigModel::Playwright).is_ok());
        assert!(validate(&stealth_only, ConfigModel::Stealth).is_err());
        // A shared field is checked by both models.
        let shared = params(&[("timeout", json!(-1))]);
        assert!(validate(&shared, ConfigModel::Playwright).is_err());
        assert!(validate(&shared, ConfigModel::Stealth).is_err());
    }

    #[test]
    fn unknown_keys_are_ignored_like_msgspec_and_removed_options_are_refused() {
        // Upstream keeps msgspec's default `forbid_unknown_fields=False`.
        let unknown = params(&[("not_an_upstream_field", json!({"anything": true}))]);
        assert!(validate(&unknown, ConfigModel::Stealth).is_ok());
        assert!(validate_fetch(&unknown, ConfigModel::Stealth).is_ok());

        for call in [validate, validate_fetch] {
            let error = call(
                &params(&[(REMOVED_FETCH_OPTION, json!(true))]),
                ConfigModel::Stealth,
            )
            .expect_err("capture_xhr was removed upstream");
            assert_eq!(error.kind, "invalid_arguments");
            assert_eq!(error.message, REMOVED_FETCH_OPTION_MESSAGE);
        }
        // Even a falsy value is refused: upstream tests for presence.
        assert!(
            reject_removed_fetch_option(&params(&[(REMOVED_FETCH_OPTION, json!(false))])).is_err()
        );
        assert!(reject_removed_fetch_option(&params(&[("url", json!("http://x/"))])).is_ok());
    }

    #[test]
    fn optional_fields_accept_null_but_required_fields_do_not() {
        // Only `Optional[...]` fields accept JSON null in msgspec; a defaulted
        // scalar (`headless: bool = True`) is still required.
        for name in [
            "wait_selector",
            "cookies",
            "timezone_id",
            "proxy",
            "additional_args",
            "blocked_domains",
        ] {
            let result = validate(&params(&[(name, Value::Null)]), ConfigModel::Stealth);
            assert!(result.is_ok(), "{name} is optional upstream: {result:?}");
        }
        for name in [
            "headless",
            "max_pages",
            "wait",
            "timeout",
            "user_data_dir",
            "retries",
            "hide_canvas",
            "solve_cloudflare",
        ] {
            let error = validate(&params(&[(name, Value::Null)]), ConfigModel::Stealth)
                .expect_err(&format!("{name} is required upstream"));
            assert_eq!(error.kind, "invalid_arguments", "{name}: {error:?}");
            assert!(
                error.message.contains(&format!("'{name}'")),
                "{name}: {error:?}"
            );
        }
    }

    #[test]
    fn field_ranges_match_the_pinned_msgspec_annotations() {
        for (name, value, ok) in [
            ("max_pages", json!(1), true),
            ("max_pages", json!(50), true),
            ("max_pages", json!(0), false),
            ("max_pages", json!(1.5), false),
            ("max_pages", json!(true), false),
            ("retries", json!(1), true),
            ("retries", json!(10), true),
            ("retries", json!(11), false),
            ("max_recorded_requests", json!(1), true),
            ("max_recorded_requests", json!(0), false),
            ("wait", json!(0), true),
            ("wait", json!(1.5), true),
            ("wait", json!(-0.1), false),
            ("timeout", json!(0), true),
            // Only the four upstream literals are accepted.
            ("wait_selector_state", json!("attached"), true),
            ("wait_selector_state", json!("detached"), true),
            ("wait_selector_state", json!("hidden"), true),
            ("wait_selector_state", json!("visible"), true),
            ("wait_selector_state", json!("visible!"), false),
        ] {
            let result = validate(&params(&[(name, value.clone())]), ConfigModel::Stealth);
            assert_eq!(result.is_ok(), ok, "{name}={value}: {result:?}");
        }
    }

    #[test]
    fn cookies_and_proxies_keep_their_upstream_shapes() {
        // `SetCookieParam` is `total=False`, so any object passes validation;
        // Playwright rejects the ones it cannot apply later.
        for cookies in [
            json!([{"name": "a", "value": "b"}]),
            json!([{"name": "a", "value": "b", "sameSite": "Lax", "httpOnly": true}]),
            json!([{}]),
            json!([]),
        ] {
            assert!(
                validate(
                    &params(&[("cookies", cookies.clone())]),
                    ConfigModel::Stealth
                )
                .is_ok(),
                "{cookies}"
            );
        }
        for cookies in [
            json!(["a=b"]),
            json!([{"name": 1}]),
            json!([{"sameSite": "lax"}]),
            json!([{"expires": "soon"}]),
        ] {
            assert!(
                validate(
                    &params(&[("cookies", cookies.clone())]),
                    ConfigModel::Stealth
                )
                .is_err(),
                "{cookies}"
            );
        }
        // `str | Dict[str, str] | Tuple`, including the authenticated
        // dictionary upstream `construct_proxy_dict` accepts.
        for proxy in [
            json!("http://127.0.0.1:9"),
            json!({"server": "http://127.0.0.1:9"}),
            json!({"server": "http://127.0.0.1:9", "username": "u", "password": "p"}),
            json!(["http://127.0.0.1:9", "http://127.0.0.1:10"]),
        ] {
            assert!(
                validate(&params(&[("proxy", proxy.clone())]), ConfigModel::Stealth).is_ok(),
                "{proxy}"
            );
        }
        for proxy in [json!({"server": 9}), json!([9]), json!(9)] {
            assert!(
                validate(&params(&[("proxy", proxy.clone())]), ConfigModel::Stealth).is_err(),
                "{proxy}"
            );
        }
    }

    #[test]
    fn solve_cloudflare_raises_the_request_timeout_to_sixty_seconds() {
        // Upstream `StealthConfig.__post_init__`.
        assert_eq!(fetch_timeout_ms(30_000.0, true), 60_000.0);
        assert_eq!(fetch_timeout_ms(0.0, true), 60_000.0);
        assert_eq!(fetch_timeout_ms(120_000.0, true), 120_000.0);
        assert_eq!(fetch_timeout_ms(30_000.0, false), 30_000.0);
    }

    #[test]
    fn only_the_browser_fetch_tools_are_guarded() {
        for tool in ["browser_open", "browser_fetch", "browser_fetch_once"] {
            assert!(validates_fetch_options(tool), "{tool}");
        }
        for tool in ["make_request", "open_request_session", "browser_extract"] {
            assert!(!validates_fetch_options(tool), "{tool}");
        }
    }
}
