//! Port of `scrapling/engines/toolbelt/proxy_rotation.py` at 95cf9019.
//!
//! Upstream keeps two helpers outside the `ProxyRotator` class:
//!
//! * `is_proxy_error(error)` lowercases `str(error)` and reports whether one of
//!   [`PROXY_ERROR_INDICATORS`] appears in it. The engine uses it to decide
//!   whether a failed attempt should be retried with the next proxy, for both
//!   HTTP and browser errors.
//! * `cyclic_rotation(proxies, current_index)` is the default rotation
//!   strategy: it wraps the index modulo the list length and returns the proxy
//!   with the next index.
//!
//! This crate's own transport errors are redacted, so
//! [`crate::HttpError::is_proxy_error`] answers the same question from the typed
//! [`crate::ErrorKind::Proxy`] instead of the message text.
//!
//! Python's `ProxyType` is `str | Dict[str, str]`; the Rust helper is generic
//! over the element type so both a proxy URL string and a Playwright-style
//! profile value can be rotated. An empty list raises `ZeroDivisionError`
//! upstream (`current_index % 0`); here it is a typed [`crate::ErrorKind::InvalidRequest`]
//! error instead of a panic.

use crate::{ErrorKind, HttpError};

/// The indicators upstream searches for in a lowercased error message.
pub const PROXY_ERROR_INDICATORS: [&str; 7] = [
    "net::err_proxy",
    "net::err_tunnel",
    "connection refused",
    "connection reset",
    "connection timed out",
    "failed to connect",
    "could not resolve proxy",
];

/// `is_proxy_error`: whether an error message names a proxy failure.
///
/// The comparison is a plain substring test on the lowercased message, exactly
/// as upstream does it, so messages such as `"DNS resolution failed"` are not
/// proxy errors while `"CONNECTION REFUSED"` is.
pub fn is_proxy_error(error: impl std::fmt::Display) -> bool {
    let message = error.to_string().to_lowercase();
    PROXY_ERROR_INDICATORS
        .iter()
        .any(|indicator| message.contains(indicator))
}

/// `cyclic_rotation`: the next proxy and the index after it.
///
/// `current_index` wraps modulo the list length, and the returned index wraps
/// back to zero after the last proxy.
pub fn cyclic_rotation<T: Clone>(
    proxies: &[T],
    current_index: usize,
) -> Result<(T, usize), HttpError> {
    if proxies.is_empty() {
        return Err(HttpError::new(
            ErrorKind::InvalidRequest,
            "proxy list is empty",
        ));
    }
    let index = current_index % proxies.len();
    Ok((proxies[index].clone(), (index + 1) % proxies.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indicators_match_the_upstream_table() {
        for message in [
            "net::err_proxy_connection_failed",
            "NET::ERR_PROXY_AUTH_FAILED",
            "net::err_tunnel_connection_failed",
            "Connection refused by proxy",
            "Connection reset by peer",
            "Connection timed out while connecting to proxy",
            "Failed to connect to proxy server",
            "Could not resolve proxy host",
        ] {
            assert!(is_proxy_error(message), "{message}");
        }
        for message in [
            "Page not found",
            "404 Not Found",
            "Internal server error",
            "DNS resolution failed",
            "SSL certificate error",
            "Timeout waiting for response",
            "Invalid JSON response",
            "",
        ] {
            assert!(!is_proxy_error(message), "{message}");
        }
    }

    #[test]
    fn rotation_wraps_like_the_upstream_strategy() {
        let proxies = vec!["http://p1:8080".to_string(), "http://p2:8080".to_string()];
        assert_eq!(
            cyclic_rotation(&proxies, 0).unwrap(),
            (proxies[0].clone(), 1)
        );
        assert_eq!(
            cyclic_rotation(&proxies, 1).unwrap(),
            (proxies[1].clone(), 0)
        );
        // An index past the end wraps, as upstream's `current_index % len`.
        assert_eq!(
            cyclic_rotation(&proxies, 5).unwrap(),
            (proxies[1].clone(), 0)
        );
        // Upstream divides by the length; here it is a typed error.
        let empty: Vec<String> = Vec::new();
        assert_eq!(
            cyclic_rotation(&empty, 0).unwrap_err().kind,
            ErrorKind::InvalidRequest
        );
    }
}
