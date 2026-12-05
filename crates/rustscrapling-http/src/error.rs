//! Typed HTTP transport and policy errors plus `wreq::Error` classification.

use serde::{Deserialize, Serialize};
use std::error::Error as StdError;
use std::fmt;
use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidRequest,
    Timeout,
    Dns,
    Tls,
    TlsHandshake,
    ConnectionRefused,
    ConnectionReset,
    UnexpectedEof,
    Proxy,
    HttpStatus,
    Blocked,
    BodyTooLarge,
    UnsupportedProtocol,
    Transport,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::Timeout => "timeout",
            Self::Dns => "dns",
            Self::Tls => "tls",
            Self::TlsHandshake => "tls_handshake",
            Self::ConnectionRefused => "connection_refused",
            Self::ConnectionReset => "connection_reset",
            Self::UnexpectedEof => "unexpected_eof",
            Self::Proxy => "proxy",
            Self::HttpStatus => "http_status",
            Self::Blocked => "blocked",
            Self::BodyTooLarge => "body_too_large",
            Self::UnsupportedProtocol => "unsupported_protocol",
            Self::Transport => "transport",
        }
    }

    /// Whether this error is a transport-layer failure (generic or classified).
    pub fn is_transport(self) -> bool {
        matches!(
            self,
            Self::Transport | Self::ConnectionRefused | Self::ConnectionReset | Self::UnexpectedEof
        )
    }
}

#[derive(Debug)]
pub struct HttpError {
    pub kind: ErrorKind,
    pub message: String,
    pub status: Option<u16>,
}

impl HttpError {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
        }
    }

    pub(crate) fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub(crate) fn from_wreq(error: wreq::Error) -> Self {
        let (kind, is_tls_cert) = classify_wreq_error(&error);
        // Avoid accidentally exposing credentials in proxy/request URLs from library errors.
        let message = if kind == ErrorKind::ConnectionRefused {
            "HTTP transport failed (connection refused)".to_owned()
        } else if matches!(kind, ErrorKind::Tls | ErrorKind::TlsHandshake) && is_tls_cert {
            "HTTP transport failed (tls certificate verification)".to_owned()
        } else {
            format!("HTTP transport failed ({})", error_class_name(kind))
        };
        Self::new(kind, message)
    }

    /// Whether this error represents a TLS certificate verification or CA trust
    /// failure (expired, hostname/SAN mismatch, unknown issuer/CA, self-signed)
    /// rather than a TLS handshake alert/EOF/reset.
    pub fn is_tls_certificate_error(&self) -> bool {
        matches!(self.kind, ErrorKind::Tls | ErrorKind::TlsHandshake)
            && is_tls_cert_verification_error(&self.message.to_ascii_lowercase())
    }

    /// The upstream `is_proxy_error(str(error))` verdict for this client's own
    /// errors.
    ///
    /// The transport message is deliberately redacted (it never echoes the
    /// proxy URL or its credentials), so the type separates a proxy failure
    /// from a timeout or a TLS error instead of the message text. Raw library
    /// and browser messages still go through
    /// [`crate::proxy_rotation::is_proxy_error`].
    pub fn is_proxy_error(&self) -> bool {
        self.kind == ErrorKind::Proxy
    }

    /// Whether this error represents a direct TCP connection refusal.
    pub fn is_connection_refused(&self) -> bool {
        self.kind == ErrorKind::ConnectionRefused
            || (self.kind == ErrorKind::Transport
                && self
                    .message
                    .to_ascii_lowercase()
                    .contains("connection refused"))
    }

    /// Recovery guidance for machine-readable `error.hint` output.
    pub fn hint(&self) -> &'static str {
        match self.kind {
            ErrorKind::InvalidRequest => "Fix the URL, method, headers, or request options",
            ErrorKind::Timeout => "Increase timeout or retry later",
            ErrorKind::Dns => "Check DNS resolution and hostname",
            ErrorKind::Tls => "Check the server certificate and trusted CA bundle",
            ErrorKind::TlsHandshake => {
                "TLS handshake failed; check CA trust, TLS/ALPN compatibility, or try another impersonate profile or browser tier"
            }
            ErrorKind::ConnectionRefused => {
                "Target refused the TCP connection; check that the target host, port, and firewall are reachable and accepting connections"
            }
            ErrorKind::ConnectionReset => {
                "Server reset the connection after handshake (TCP RST or HTTP/2 reset); retry with another impersonate profile, HTTP/1.1, proxy, or browser tier"
            }
            ErrorKind::UnexpectedEof => {
                "Server closed the connection unexpectedly before completing the response; retry with another impersonate profile, HTTP/1.1, proxy, or browser tier"
            }
            ErrorKind::Proxy => "Verify proxy URL, credentials, and connectivity",
            ErrorKind::HttpStatus => "Inspect the HTTP status and response body",
            ErrorKind::Blocked => "Respect the source access restrictions",
            ErrorKind::BodyTooLarge => "Increase max_body_bytes or select a smaller resource",
            ErrorKind::UnsupportedProtocol => "Try HTTP/2 or HTTP/1.1",
            ErrorKind::Transport if self.is_connection_refused() => {
                "Check that the target host and port are reachable and accepting connections"
            }
            ErrorKind::Transport => "Check connectivity or retry with another proxy",
        }
    }
}

/// Whether a lowercased error message describes a direct TCP connection refusal.
pub fn is_connection_refused_message(lower: &str) -> bool {
    lower.contains("connection refused")
        || lower.contains("econnrefused")
        || lower.contains("os error 111")
        || lower.contains("os error 61")
}

/// Whether a lowercased error message describes a TLS certificate verification
/// or CA trust failure rather than a handshake alert, EOF, or reset.
pub fn is_tls_cert_verification_error(lower: &str) -> bool {
    lower.contains("tls certificate")
        || lower.contains("certificate_verify_failed")
        || lower.contains("certificate verify failed")
        || lower.contains("self signed")
        || lower.contains("self-signed")
        || lower.contains("unable to get local issuer")
        || lower.contains("unable to verify the first certificate")
        || lower.contains("unknown issuer")
        || lower.contains("certificate has expired")
        || lower.contains("certificate is not yet valid")
        || lower.contains("expired certificate")
        || lower.contains("hostname mismatch")
        || lower.contains("ip address mismatch")
        || lower.contains("not valid for")
        || lower.contains("invalid peer certificate")
        || lower.contains("invalid certificate")
        || lower.contains("untrusted certificate")
        || lower.contains("cert_verify")
        || lower.contains("x509")
        || lower.contains("ca bundle")
        || lower.contains("ca certificate")
        || lower.contains("trusted root certificates")
}

#[cfg(test)]
pub(crate) fn classify_wreq_error_chain(
    lower: &str,
    is_timeout: bool,
    is_proxy_connect: bool,
) -> (ErrorKind, String) {
    let is_conn_refused = lower.contains("connection refused")
        || lower.contains("econnrefused")
        || lower.contains("os error 111")
        || lower.contains("os error 61");
    let is_tls_cert = is_tls_cert_verification_error(lower);
    let is_tls = is_tls_cert
        || lower.contains("certificate")
        || lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("handshake");
    let kind = if is_timeout {
        ErrorKind::Timeout
    } else if is_proxy_connect || lower.contains("proxy") {
        ErrorKind::Proxy
    } else if is_tls {
        ErrorKind::Tls
    } else if lower.contains("dns")
        || lower.contains("lookup")
        || lower.contains("resolve")
        || lower.contains("name or service not known")
        || lower.contains("nodename nor servname")
        || lower.contains("no such host")
    {
        ErrorKind::Dns
    } else {
        ErrorKind::Transport
    };
    let message = if is_conn_refused && kind == ErrorKind::Transport {
        "HTTP transport failed (connection refused)".to_owned()
    } else if kind == ErrorKind::Tls {
        if is_tls_cert {
            "HTTP transport failed (tls certificate verification)".to_owned()
        } else {
            "HTTP transport failed (tls handshake)".to_owned()
        }
    } else {
        format!("HTTP transport failed ({})", error_class_name(kind))
    };
    (kind, message)
}

fn classify_wreq_error(error: &wreq::Error) -> (ErrorKind, bool) {
    if error.is_timeout() {
        return (ErrorKind::Timeout, false);
    }
    if error.is_proxy_connect() {
        return (ErrorKind::Proxy, false);
    }
    if error.is_dns() {
        return (ErrorKind::Dns, false);
    }

    let is_connect = error.is_connect();
    let is_https = error.uri().and_then(|u| u.scheme_str()) == Some("https");
    let mut has_io_refused = false;
    let mut has_io_reset = error.is_connection_reset();
    let mut has_io_eof = false;
    let mut has_other_io_error = false;
    let mut has_proxy_text = false;
    let mut has_dns_text = false;
    let mut has_tls_text = error.is_tls();
    let mut has_tls_cert_text = false;
    let mut has_refused_text = false;
    let mut has_reset_text = false;
    let mut has_eof_text = false;

    // Walk only `error.source()` (skipping the top-level `wreq::Error` Display
    // which includes the request URI) so URL path segments never misclassify errors.
    let mut current: Option<&(dyn StdError + 'static)> = error.source();
    while let Some(err) = current {
        if let Some(io_err) = err.downcast_ref::<io::Error>() {
            match io_err.kind() {
                io::ErrorKind::ConnectionRefused => has_io_refused = true,
                io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe => has_io_reset = true,
                io::ErrorKind::UnexpectedEof => has_io_eof = true,
                io::ErrorKind::TimedOut => {}
                _ => has_other_io_error = true,
            }
        }
        let lower = err.to_string().to_ascii_lowercase();
        if lower.contains("proxy") {
            has_proxy_text = true;
        }
        if lower.contains("dns")
            || lower.contains("failed to lookup address")
            || lower.contains("name or service not known")
            || lower.contains("nodename nor servname")
            || lower.contains("no such host")
        {
            has_dns_text = true;
        }
        if lower.contains("connection refused") {
            has_refused_text = true;
        }
        if is_tls_cert_verification_error(&lower) {
            has_tls_cert_text = true;
            has_tls_text = true;
        }
        if lower.contains("certificate")
            || lower.contains("handshake")
            || lower.contains("tls")
            || lower.contains("ssl")
            || lower.contains("openssl")
            || lower.contains("boring")
            || lower.contains("alpn")
            || lower.contains("wrong version number")
            || lower.contains("wrong_version_number")
            || lower.contains("http_request")
            || lower.contains("protocol_version")
            || lower.contains("bad_record_mac")
            || lower.contains("no_application_protocol")
            || lower.contains("unrecognized_name")
            || lower.contains("decrypt_error")
            || lower.contains("tlsv1")
            || lower.contains("sslv3")
            || lower.contains("unknown protocol")
            || lower.contains("close_notify")
        {
            has_tls_text = true;
        }
        if lower.contains("connection reset")
            || lower.contains("reset by peer")
            || lower.contains("connection aborted")
            || lower.contains("broken pipe")
            || lower.contains("stream reset")
            || lower.contains("http2 error")
            || lower.contains("goaway")
            || lower.contains("refused_stream")
            || lower.contains("protocol_error")
            || lower.contains("enhance_your_calm")
            || lower.contains("received a rst")
        {
            has_reset_text = true;
        }
        if lower.contains("unexpected eof")
            || lower.contains("unexpected_eof")
            || lower.contains("early eof")
            || lower.contains("incomplete message")
            || lower.contains("connection closed before message completed")
            || lower.contains("channel closed")
            || lower.contains("body write aborted")
            || lower.contains("eof while reading")
        {
            has_eof_text = true;
        }
        current = err.source();
    }

    if has_proxy_text {
        return (ErrorKind::Proxy, false);
    }
    if has_dns_text {
        return (ErrorKind::Dns, false);
    }
    if has_io_refused || has_refused_text {
        return (ErrorKind::ConnectionRefused, false);
    }
    // Errors during the connect/TLS-handshake phase (before an HTTP stream is
    // established) are TLS handshake failures rather than post-handshake drops.
    if is_connect
        && (has_tls_text
            || has_io_eof
            || has_eof_text
            || has_io_reset
            || has_reset_text
            || (is_https && !has_other_io_error))
    {
        return (ErrorKind::TlsHandshake, has_tls_cert_text);
    }
    // Post-handshake disconnects: prioritize reset / EOF before generic TLS/SSL
    // mentions because BoringSSL wraps post-handshake unclean closes (e.g.
    // UNEXPECTED_EOF_WHILE_READING or TCP RST on an established TLS stream).
    if has_io_reset || has_reset_text {
        return (ErrorKind::ConnectionReset, false);
    }
    if has_io_eof || has_eof_text {
        return (ErrorKind::UnexpectedEof, false);
    }
    if has_tls_text {
        return (ErrorKind::TlsHandshake, has_tls_cert_text);
    }
    (ErrorKind::Transport, false)
}

fn error_class_name(kind: ErrorKind) -> &'static str {
    kind.as_str()
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind.as_str(), self.message)
    }
}

impl std::error::Error for HttpError {}
