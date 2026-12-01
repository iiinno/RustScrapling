//! Upstream `scrapling.engines.toolbelt.navigation.construct_proxy_dict`.
//!
//! Upstream validates a proxy in `PlaywrightConfig.__post_init__` before a
//! browser starts, and returns the Playwright dictionary
//! `{server, username, password}`. A string is parsed with `urlparse`:
//! the scheme must be one of `http`, `https`, `socks4`, `socks5` and the
//! hostname must be present (`ValueError("Invalid proxy string!")`); the
//! userinfo becomes `username`/`password` and the port is appended to
//! `server`. A dictionary is converted to the `ProxyDict` struct: `server` is
//! required, `username`/`password` default to `""`, and a value of the wrong
//! type is a `TypeError`.
//!
//! Credentials never reach `--proxy-server`: Chrome cannot carry them there,
//! and a command line is readable by every process of the same user. They are
//! supplied through the CDP `Fetch.authRequired` interception instead
//! ([`ProxyAuth`]), which keeps them in this process's memory until Chrome
//! asks for them.
//!
//! Two rules are stricter than upstream, both to keep a secret out of a place
//! it cannot be recalled from:
//!
//! - a dictionary `server` that carries userinfo is refused instead of being
//!   put on the command line (upstream hands it to Playwright verbatim, and
//!   Chrome ignores the credentials in `--proxy-server` anyway);
//! - a dictionary `server` with a scheme outside the upstream allow-list is
//!   refused (`ftp://…` reaches Chrome and fails there instead).

use std::fmt;

use serde_json::{Map, Value};

/// Schemes upstream accepts in `construct_proxy_dict`.
const SCHEMES: [&str; 4] = ["http", "https", "socks4", "socks5"];
/// Upstream `ValueError("Invalid proxy string!")`.
const INVALID_STRING: &str = "Invalid proxy string!";
/// Upstream `ValueError` when `urlparse` cannot cast the port.
const INVALID_PORT: &str = "The proxy argument's string is in invalid format!";

/// A proxy value upstream would have rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProxyError {
    /// Upstream `ValueError` (a string that is not a usable proxy URL).
    InvalidString(&'static str),
    /// Upstream `TypeError` (a dictionary or value that is not a proxy).
    InvalidDictionary(String),
    /// A value that is neither a string nor a dictionary.
    InvalidType,
}

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // Exact upstream wording; nothing about the rejected value is
            // echoed, because a proxy string may carry credentials.
            Self::InvalidString(message) => f.write_str(message),
            Self::InvalidDictionary(reason) => {
                write!(f, "Invalid proxy dictionary: {reason}")
            }
            Self::InvalidType => {
                f.write_str("Invalid proxy string: expected a URL or a dictionary")
            }
        }
    }
}

impl std::error::Error for ProxyError {}

/// A secret that cannot be printed by accident.
///
/// `Debug` (and therefore `#[derive(Debug)]` on everything that holds one,
/// error messages built with `{:?}`, panic payloads and log lines) shows a
/// placeholder, never the value. There is deliberately no `Display`, no
/// `Serialize` and no `AsRef<str>`: reading the value needs [`Self::expose`],
/// which is easy to grep for in review.
#[derive(Clone, Default)]
pub struct ProxySecret(String);

impl ProxySecret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret itself. Call sites are limited to the CDP auth response.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for ProxySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProxySecret(<redacted>)")
    }
}

impl PartialEq for ProxySecret {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for ProxySecret {}

/// Upstream `ProxyDict`: the validated Playwright proxy dictionary.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    server: String,
    username: String,
    password: ProxySecret,
}

impl ProxyConfig {
    /// The `--proxy-server` value (`scheme://host[:port]`, never userinfo).
    pub fn server(&self) -> &str {
        &self.server
    }

    /// A non-empty proxy user name. Upstream defaults it to `""`.
    pub fn username(&self) -> &str {
        &self.username
    }

    /// Upstream defaults the password to `""`.
    pub fn password(&self) -> &ProxySecret {
        &self.password
    }

    /// Whether upstream would pass credentials to Playwright. Either half
    /// being set is enough: Playwright sends `Basic base64(user:pass)`.
    pub fn has_credentials(&self) -> bool {
        !self.username.is_empty() || !self.password.is_empty()
    }

    /// The credentials in the form the CDP auth response needs, when there
    /// are any.
    pub fn auth(&self) -> Option<ProxyAuth> {
        self.has_credentials().then(|| ProxyAuth {
            username: self.username.clone(),
            password: self.password.clone(),
        })
    }
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The server is credential-free by construction (see the module
        // docs). A proxy user name is a credential too — a provider may issue
        // it as a token — so only its presence is printed.
        let username = if self.username.is_empty() {
            "none"
        } else {
            "<set>"
        };
        f.debug_struct("ProxyConfig")
            .field("server", &self.server)
            .field("username", &username)
            .field("password", &self.password)
            .finish()
    }
}

/// Proxy credentials for the CDP `Fetch.authRequired` response.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyAuth {
    username: String,
    password: ProxySecret,
}

impl ProxyAuth {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: ProxySecret::new(password),
        }
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    /// The password itself; only the CDP auth response reads it.
    pub fn password(&self) -> &str {
        self.password.expose()
    }
}

impl fmt::Debug for ProxyAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProxyAuth(<redacted>)")
    }
}

/// Upstream `construct_proxy_dict`: validate a proxy and return the Playwright
/// dictionary form.
///
/// The port is kept as written, like `urlparse`: `http://host:80` keeps `:80`
/// even though it is the scheme default.
pub fn construct_proxy_dict(value: &Value) -> Result<ProxyConfig, ProxyError> {
    match value {
        Value::String(raw) => from_string(raw),
        Value::Object(map) => from_dictionary(map),
        _ => Err(ProxyError::InvalidType),
    }
}

fn from_string(raw: &str) -> Result<ProxyConfig, ProxyError> {
    // `urlparse` splits the scheme at the first ':' and lowercases it.
    let (scheme, rest) = raw
        .split_once(':')
        .ok_or(ProxyError::InvalidString(INVALID_STRING))?;
    let scheme = scheme.to_ascii_lowercase();
    if !SCHEMES.contains(&scheme.as_str()) {
        return Err(ProxyError::InvalidString(INVALID_STRING));
    }
    // `urlparse` leaves `netloc` empty without "//", and an empty netloc has
    // no hostname.
    let rest = match rest.strip_prefix("//") {
        Some(rest) => rest,
        None => return Err(ProxyError::InvalidString(INVALID_STRING)),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // `urlparse` splits the userinfo at the last '@', and the first ':' in it
    // separates the user name from the password.
    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((userinfo, host_port)) => (Some(userinfo), host_port),
        None => (None, authority),
    };
    let (username, password) = match userinfo {
        None => (String::new(), String::new()),
        Some(userinfo) => match userinfo.split_once(':') {
            Some((username, password)) => (username.to_owned(), password.to_owned()),
            None => (userinfo.to_owned(), String::new()),
        },
    };
    let (host, port) = split_host_port(host_port)?;
    if host.is_empty() {
        return Err(ProxyError::InvalidString(INVALID_STRING));
    }
    // The value reaches a command line, so a whitespace or control character
    // is refused here rather than becoming a second argument.
    if host.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(ProxyError::InvalidString(INVALID_STRING));
    }
    // Upstream keeps the port as written, including a scheme's default port.
    // A zero port is falsy in the upstream `if proxy.port:` and is dropped.
    let mut server = format!("{scheme}://{host}");
    if let Some(port) = port.filter(|port| *port != 0) {
        server.push(':');
        server.push_str(&port.to_string());
    }
    Ok(ProxyConfig {
        server,
        // Upstream keeps userinfo percent-encoded (`urlparse` does not
        // unquote).
        username,
        password: ProxySecret::new(password),
    })
}

/// `host[:port]` as `urlparse` divides it, with IPv6 kept in brackets.
///
/// `urlparse(...).port` raises `ValueError` for a port that is not an integer
/// in range, which upstream reports as `"…invalid format!"`, so a malformed
/// port is an error rather than "no port".
fn split_host_port(host_port: &str) -> Result<(String, Option<u16>), ProxyError> {
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        match rest.split_once(']') {
            Some((address, tail)) => match tail.strip_prefix(':') {
                // `[::1]:8080`
                Some(port) => (format!("[{address}]"), Some(port)),
                None if tail.is_empty() => (format!("[{address}]"), None),
                // `[::1]x` is not a host `urlparse` can use either.
                None => return Err(ProxyError::InvalidString(INVALID_STRING)),
            },
            None => return Err(ProxyError::InvalidString(INVALID_STRING)),
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port)) => (host.to_owned(), Some(port)),
            None => (host_port.to_owned(), None),
        }
    };
    let port = match port {
        // `urlparse("http://host:").port` is `None`, not an error.
        None | Some("") => None,
        Some(text) => Some(
            text.parse::<u16>()
                .map_err(|_| ProxyError::InvalidString(INVALID_PORT))?,
        ),
    };
    // `urlparse` lowercases `hostname`.
    Ok((host.to_ascii_lowercase(), port))
}

fn from_dictionary(map: &Map<String, Value>) -> Result<ProxyConfig, ProxyError> {
    let server = match map.get("server") {
        Some(Value::String(server)) => server.clone(),
        Some(_) => return Err(dictionary("`server` must be a string")),
        None => return Err(dictionary("Object missing required field `server`")),
    };
    let username = dictionary_string(map, "username")?;
    let password = dictionary_string(map, "password")?;
    if server.is_empty() {
        return Err(dictionary("`server` must not be empty"));
    }
    // A command line is readable by every process of this user, so a
    // credential is never allowed to travel there. Upstream would hand the
    // value to Playwright, which puts it in `--proxy-server`, where Chrome
    // drops it — the credential would silently not be used.
    if server.contains('@') {
        return Err(dictionary(
            "`server` must not carry credentials; pass `username` and `password` instead",
        ));
    }
    if server
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(dictionary(
            "`server` must not contain whitespace or control characters",
        ));
    }
    let scheme = server
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    if scheme.is_some_and(|scheme| !SCHEMES.contains(&scheme.as_str())) {
        return Err(dictionary(
            "`server` scheme must be one of http, https, socks4, socks5",
        ));
    }
    Ok(ProxyConfig {
        server,
        username,
        password: ProxySecret::new(password),
    })
}

fn dictionary(reason: &str) -> ProxyError {
    ProxyError::InvalidDictionary(reason.to_owned())
}

/// One optional string field; upstream `ProxyDict` defaults it to `""` and
/// rejects another type.
fn dictionary_string(map: &Map<String, Value>, key: &str) -> Result<String, ProxyError> {
    match map.get(key) {
        None => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ProxyError::InvalidDictionary(format!(
            "`{key}` must be a string"
        ))),
    }
}

/// Standard padded base64 (only used for the proxy credential).
pub fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (first << 16) | (second << 8) | third;
        out.push(ALPHABET[(triple >> 18) as usize & 0x3f] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 0x3f] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::base64;

    /// The three tail lengths pad differently; RFC 4648 section 10 pins them.
    #[test]
    fn base64_pads_the_one_two_and_three_byte_tails() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foob"), "Zm9vYg==");
        assert_eq!(base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }
}
