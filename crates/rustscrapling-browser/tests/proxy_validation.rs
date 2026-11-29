//! Upstream `construct_proxy_dict` parity (`tests/fetchers/test_utils.py`,
//! `class TestConstructProxyDict`) and the secret-handling rules around it.
//!
//! Every credential in this file is a marker, never a real one.

use rustscrapling_browser::{
    construct_proxy_dict, LaunchOptions, ProxyAuth, ProxyConfig, ProxyError, ProxySecret,
};
use serde_json::{json, Value};

/// A value a leak test looks for in `Debug`, `Display` and error text.
const MARKER: &str = "fixture-marker-9c1d";

fn config(value: Value) -> ProxyConfig {
    construct_proxy_dict(&value).expect("the value is a valid proxy")
}

/// `test_proxy_string_basic`: a URL without userinfo.
#[test]
fn a_plain_proxy_string_becomes_the_playwright_dictionary() {
    let config = config(json!("http://proxy.example.com:8080"));
    assert_eq!(config.server(), "http://proxy.example.com:8080");
    assert_eq!(config.username(), "");
    assert_eq!(config.password().expose(), "");
    assert!(!config.has_credentials());
    assert!(config.auth().is_none());
}

/// `test_proxy_string_with_auth`: userinfo is split into the two fields, and
/// the server keeps no credential.
#[test]
fn proxy_string_userinfo_becomes_username_and_password() {
    let user = "fixture-user";
    let fixture_pw = "fixture-pw-7a2f";
    let url = format!("http://{user}:{fixture_pw}@proxy.example.com:8080");
    let config = config(json!(url));
    assert_eq!(config.server(), "http://proxy.example.com:8080");
    assert_eq!(config.username(), user);
    assert_eq!(config.password().expose(), fixture_pw);
    assert!(config.has_credentials());
    let auth = config.auth().expect("credentials are present");
    assert_eq!(auth.username(), user);
    assert_eq!(auth.password(), fixture_pw);
}

/// `test_proxy_dict_input`: a dictionary is returned as it was given.
#[test]
fn a_proxy_dictionary_round_trips() {
    let fixture_pw = "fixture-pw-7a2f";
    let config = config(json!({
        "server": "http://proxy.example.com:8080",
        "username": "fixture-user",
        "password": fixture_pw,
    }));
    assert_eq!(config.server(), "http://proxy.example.com:8080");
    assert_eq!(config.username(), "fixture-user");
    assert_eq!(config.password().expose(), fixture_pw);
}

/// `test_proxy_dict_minimal`: upstream `ProxyDict` defaults both fields.
#[test]
fn a_minimal_proxy_dictionary_defaults_the_credential_fields() {
    let config = config(json!({"server": "http://proxy.example.com:8080"}));
    assert_eq!(config.server(), "http://proxy.example.com:8080");
    assert_eq!(config.username(), "");
    assert_eq!(config.password().expose(), "");
}

/// `test_invalid_proxy_string`: no scheme, an unsupported scheme, and no host
/// are the same `ValueError` upstream.
#[test]
fn an_unusable_proxy_string_is_rejected() {
    for value in [
        "invalid-proxy-format",
        "ftp://proxy.example.com:8080",
        "http://",
        "http:proxy.example.com",
        "socks5h://proxy.example.com:1080",
        "://proxy.example.com",
    ] {
        let error = construct_proxy_dict(&json!(value)).expect_err(value);
        assert_eq!(
            error,
            ProxyError::InvalidString("Invalid proxy string!"),
            "{value}"
        );
        assert_eq!(error.to_string(), "Invalid proxy string!");
    }
}

/// `test_invalid_proxy_dict`: a dictionary without `server` is a `TypeError`
/// upstream, and so is a field of the wrong type.
#[test]
fn an_unusable_proxy_dictionary_is_rejected() {
    for value in [
        json!({"invalid": "structure"}),
        json!({"server": 9}),
        json!({"server": "http://h:1", "username": 5}),
        json!({"server": "http://h:1", "password": null}),
        json!({"server": ""}),
    ] {
        let error = construct_proxy_dict(&value).expect_err(&value.to_string());
        assert!(
            matches!(error, ProxyError::InvalidDictionary(_)),
            "{value}: {error:?}"
        );
        assert!(
            error.to_string().starts_with("Invalid proxy dictionary: "),
            "{value}: {error}"
        );
    }
    // A value that is neither a string nor a dictionary (upstream raises
    // `TypeError("Invalid proxy string: …")`, without echoing it here).
    for value in [json!(["http://h:1"]), json!(9), json!(null)] {
        assert_eq!(
            construct_proxy_dict(&value),
            Err(ProxyError::InvalidType),
            "{value}"
        );
    }
}

/// Upstream allows `socks4`/`socks5` in the scheme list and keeps the scheme
/// in `server`; every other scheme is refused.
#[test]
fn socks_schemes_are_accepted_and_others_are_not() {
    for (value, server) in [
        (
            "socks4://proxy.example.com:1080",
            "socks4://proxy.example.com:1080",
        ),
        (
            "socks5://proxy.example.com:1080",
            "socks5://proxy.example.com:1080",
        ),
        ("SOCKS5://proxy.example.com", "socks5://proxy.example.com"),
        ("https://proxy.example.com", "https://proxy.example.com"),
        ("http://proxy.example.com", "http://proxy.example.com"),
    ] {
        assert_eq!(config(json!(value)).server(), server, "{value}");
    }
    for value in [
        "socks://proxy.example.com:1080",
        "socks5h://proxy.example.com",
    ] {
        assert!(construct_proxy_dict(&json!(value)).is_err(), "{value}");
    }
}

/// `urlparse` keeps the port as written, including a scheme's default port,
/// and `if proxy.port:` drops a zero.
#[test]
fn the_port_is_kept_as_written() {
    assert_eq!(config(json!("http://h:80")).server(), "http://h:80");
    assert_eq!(config(json!("https://h:443")).server(), "https://h:443");
    assert_eq!(config(json!("http://h:0")).server(), "http://h");
    assert_eq!(config(json!("http://h")).server(), "http://h");
    // `urlparse("http://h:").port` is `None`, not an error.
    assert_eq!(config(json!("http://h:")).server(), "http://h");
    // Upstream reports a port it cannot cast as "invalid format".
    for value in ["http://h:abc", "http://h:99999", "http://h:-1"] {
        assert_eq!(
            construct_proxy_dict(&json!(value)),
            Err(ProxyError::InvalidString(
                "The proxy argument's string is in invalid format!"
            )),
            "{value}"
        );
    }
}

/// `urlparse` splits the userinfo at the last `@` and the first `:`, and does
/// not unquote.
#[test]
fn userinfo_is_split_like_urlparse() {
    let encoded_user = "a%40b";
    let encoded_pass = "p%3Ass-9c1d";
    let url = format!("http://{encoded_user}:{encoded_pass}@h:8080/path?q=1");
    let encoded = config(json!(url));
    assert_eq!(encoded.username(), encoded_user);
    assert_eq!(encoded.password().expose(), encoded_pass);
    assert_eq!(encoded.server(), "http://h:8080");

    // A user name without a password: `urlparse` leaves the password `None`.
    let user_only = config(json!("http://fixture-user@h"));
    assert_eq!(user_only.username(), "fixture-user");
    assert_eq!(user_only.password().expose(), "");

    // A password with no user name.
    let only_pass = "pw-only-4b7e";
    let url = format!("http://:{only_pass}@h");
    let pass_only = config(json!(url));
    assert_eq!(pass_only.username(), "");
    assert_eq!(pass_only.password().expose(), only_pass);

    // The host is lowercased, as `urlparse().hostname` does.
    assert_eq!(
        config(json!("http://Proxy.Example.COM")).server(),
        "http://proxy.example.com"
    );
    // An IPv6 literal keeps the brackets Chrome needs (upstream drops them and
    // produces a `server` no browser can parse).
    assert_eq!(
        config(json!("http://[::1]:8080")).server(),
        "http://[::1]:8080"
    );
    assert_eq!(config(json!("http://[::1]")).server(), "http://[::1]");
}

/// msgspec ignores a field `ProxyDict` does not declare, so an unknown key is
/// not a reason to refuse the proxy.
#[test]
fn an_unknown_dictionary_key_is_ignored_like_msgspec() {
    let config = config(json!({"server": "http://h:1", "bypass": "example.com"}));
    assert_eq!(config.server(), "http://h:1");
}

/// Upstream hands `server` to Playwright verbatim, which puts it on the
/// `--proxy-server` command line. A credential there is readable by every
/// process of this user, so it is refused instead.
#[test]
fn a_dictionary_server_may_not_carry_credentials() {
    let server = format!("http://fixture-user:{MARKER}@h:8080");
    let error = construct_proxy_dict(&json!({"server": server})).expect_err("userinfo in server");
    assert!(
        matches!(error, ProxyError::InvalidDictionary(_)),
        "{error:?}"
    );
    assert!(error.to_string().contains("username"), "{error}");
    assert!(!error.to_string().contains(MARKER), "{error}");
    // A command line splits on whitespace and a control character would end
    // the argument: both are refused rather than passed on.
    for server in ["http://h:8080 x", "http://h:8080\n", "http://h\t:8080"] {
        assert!(
            construct_proxy_dict(&json!({"server": server})).is_err(),
            "{server:?}"
        );
    }
    // A scheme outside the upstream list fails at Chrome; name it here.
    assert!(construct_proxy_dict(&json!({"server": "ftp://h:8080"})).is_err());
    // A scheme-less `host:port` is what Playwright also accepts.
    assert_eq!(config(json!({"server": "h:8080"})).server(), "h:8080");
}

/// No `Debug` path may print a credential: `Debug` output ends up in logs,
/// panic payloads and error reports.
#[test]
fn credentials_never_appear_in_debug_or_error_text() {
    let user = "fixture-user-5e2a";
    let value = json!({
        "server": "http://proxy.example.com:8080",
        "username": user,
        "password": MARKER,
    });
    let config = config(value);
    let rendered = format!("{config:?}");
    assert!(!rendered.contains(MARKER), "{rendered}");
    assert!(!rendered.contains(user), "{rendered}");
    assert!(
        rendered.contains("http://proxy.example.com:8080"),
        "{rendered}"
    );

    let auth = config.auth().expect("credentials");
    let rendered = format!("{auth:?}");
    assert!(!rendered.contains(MARKER), "{rendered}");
    assert!(!rendered.contains(user), "{rendered}");

    let secret = ProxySecret::new(MARKER);
    assert_eq!(format!("{secret:?}"), "ProxySecret(<redacted>)");
    assert_eq!(secret.expose(), MARKER);

    // The whole launch options, which is what a caller logs.
    let mut launch = LaunchOptions::new("/chrome");
    launch.proxy = Some(config.server().to_owned());
    launch.proxy_auth = config.auth();
    let rendered = format!("{launch:?}");
    assert!(!rendered.contains(MARKER), "{rendered}");
    assert!(!rendered.contains(user), "{rendered}");

    // A rejected proxy is paraphrased, never echoed: the value may contain a
    // credential even when the shape is wrong.
    let error = construct_proxy_dict(&json!({"server": 9, "password": MARKER}))
        .expect_err("server must be a string");
    assert!(!error.to_string().contains(MARKER), "{error}");
    let error = construct_proxy_dict(&json!([MARKER])).expect_err("a list is not a proxy");
    assert!(!error.to_string().contains(MARKER), "{error}");
}

/// The CDP response needs both halves verbatim, including an empty user name.
#[test]
fn proxy_auth_carries_the_configured_values() {
    let auth = ProxyAuth::new("fixture-user", MARKER);
    assert_eq!(auth.username(), "fixture-user");
    assert_eq!(auth.password(), MARKER);
    let only_pass = "pw-only-4b7e";
    let config = config(json!(format!("http://:{only_pass}@h:8080")));
    let auth = config.auth().expect("a password alone is a credential");
    assert_eq!(auth.username(), "");
    assert_eq!(auth.password(), only_pass);
}
