//! RFC 9421 HTTP Message Signatures & Web Bot Auth Foundations
//! (`draft-meunier-web-bot-auth-architecture`).
//!
//! Zero-new-dependency implementation providing:
//! - Zero-allocation RFC 8941 Structured String validation for `Signature-Agent`
//!   (`"https://..."`).
//! - Canonical `Signature-Input` builder:
//!   `("@authority" "signature-agent");alg="ed25519";keyid="...";created=...;expires=...;tag="web-bot-auth"`
//! - Canonical RFC 9421 §2.5 Signature Base construction ready for any pluggable
//!   Ed25519 signer callback.
//! - RFC 8941 Byte Sequence (`:<base64>:`) encoding for the `Signature` header.

use std::fmt;

use crate::HttpRequest;

/// Canonical Web Bot Auth signature algorithm identifier (RFC 9421 §3.3.6).
pub const WEB_BOT_AUTH_ALG: &str = "ed25519";

/// Canonical Web Bot Auth application tag (`tag="web-bot-auth"`).
pub const WEB_BOT_AUTH_TAG: &str = "web-bot-auth";

/// Default RFC 9421 signature dictionary label.
pub const DEFAULT_SIGNATURE_LABEL: &str = "sig1";

/// Validation or signing error for RFC 9421 Web Bot Auth.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WebBotAuthError {
    InvalidSignatureAgent(&'static str),
    InvalidAuthority(&'static str),
    InvalidKeyId(&'static str),
    InvalidLabel(&'static str),
    InvalidTimestamps(&'static str),
    InvalidNonce(&'static str),
    SignerFailed(String),
}

impl fmt::Display for WebBotAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignatureAgent(msg) => write!(f, "invalid Signature-Agent: {msg}"),
            Self::InvalidAuthority(msg) => write!(f, "invalid @authority: {msg}"),
            Self::InvalidKeyId(msg) => write!(f, "invalid keyid: {msg}"),
            Self::InvalidLabel(msg) => write!(f, "invalid signature label: {msg}"),
            Self::InvalidTimestamps(msg) => write!(f, "invalid created/expires timestamps: {msg}"),
            Self::InvalidNonce(msg) => write!(f, "invalid nonce: {msg}"),
            Self::SignerFailed(msg) => write!(f, "web-bot-auth signer failed: {msg}"),
        }
    }
}

impl std::error::Error for WebBotAuthError {}

/// Validate an RFC 8941 Structured String `Signature-Agent` header value
/// (`"https://..."`) with zero heap allocations.
///
/// Returns the unquoted `https://...` agent directory URL slice on success.
pub fn validate_signature_agent(raw: &str) -> Result<&str, WebBotAuthError> {
    let trimmed = raw.trim();
    if trimmed.len() < 2 || !trimmed.starts_with('"') || !trimmed.ends_with('"') {
        return Err(WebBotAuthError::InvalidSignatureAgent(
            "must be an RFC 8941 quoted string (\"https://...\")",
        ));
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    validate_signature_agent_url(inner)?;
    Ok(inner)
}

/// Validate a raw `https://` URL intended for `Signature-Agent` (zero heap
/// allocations).
pub fn validate_signature_agent_url(url: &str) -> Result<&str, WebBotAuthError> {
    let Some(after_scheme) = url.strip_prefix("https://") else {
        return Err(WebBotAuthError::InvalidSignatureAgent(
            "URL must use the https:// scheme",
        ));
    };
    if after_scheme.is_empty() {
        return Err(WebBotAuthError::InvalidSignatureAgent("missing host"));
    }
    for &b in url.as_bytes() {
        if !(0x21..=0x7E).contains(&b) || b == b'"' || b == b'\\' {
            return Err(WebBotAuthError::InvalidSignatureAgent(
                "contains whitespace, control characters, quotes, or backslashes",
            ));
        }
        if b == b'#' {
            return Err(WebBotAuthError::InvalidSignatureAgent(
                "URL must not contain a fragment",
            ));
        }
    }
    let authority = after_scheme.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(WebBotAuthError::InvalidSignatureAgent("empty host"));
    }
    if authority.contains('@') {
        return Err(WebBotAuthError::InvalidSignatureAgent(
            "URL must not contain userinfo",
        ));
    }
    let host = strip_port(authority)?;
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err(WebBotAuthError::InvalidSignatureAgent("malformed host"));
    }
    Ok(url)
}

/// Format a validated `https://` agent URL as an RFC 8941 Structured String
/// (`"https://..."`).
pub fn format_signature_agent(agent_url: &str) -> Result<String, WebBotAuthError> {
    let valid = validate_signature_agent_url(agent_url)?;
    let mut out = String::with_capacity(valid.len() + 2);
    out.push('"');
    out.push_str(valid);
    out.push('"');
    Ok(out)
}

fn strip_port(authority: &str) -> Result<&str, WebBotAuthError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some(end) = rest.find(']') else {
            return Err(WebBotAuthError::InvalidSignatureAgent(
                "unclosed IPv6 bracket",
            ));
        };
        let host = &authority[..end + 2];
        let after = &authority[end + 2..];
        if let Some(port) = after.strip_prefix(':') {
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err(WebBotAuthError::InvalidSignatureAgent("invalid port"));
            }
        } else if !after.is_empty() {
            return Err(WebBotAuthError::InvalidSignatureAgent(
                "unexpected trailing characters in authority",
            ));
        }
        return Ok(host);
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(WebBotAuthError::InvalidSignatureAgent("invalid port"));
        }
        Ok(host)
    } else {
        Ok(authority)
    }
}

#[inline]
fn validate_sf_key(label: &str) -> Result<(), WebBotAuthError> {
    let bytes = label.as_bytes();
    let Some(&first) = bytes.first() else {
        return Err(WebBotAuthError::InvalidLabel("label must not be empty"));
    };
    if !(first.is_ascii_lowercase() || first == b'*') {
        return Err(WebBotAuthError::InvalidLabel(
            "label must start with a lowercase ASCII letter or '*'",
        ));
    }
    if !bytes.iter().all(|&b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.' | b'*')
    }) {
        return Err(WebBotAuthError::InvalidLabel(
            "label contains invalid RFC 8941 key characters",
        ));
    }
    Ok(())
}

#[inline]
fn validate_sf_string_content(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| (0x20..=0x7E).contains(&b) && b != b'"' && b != b'\\')
}

#[inline]
fn validate_authority(authority: &str) -> Result<(), WebBotAuthError> {
    if authority.is_empty() {
        return Err(WebBotAuthError::InvalidAuthority(
            "authority must not be empty",
        ));
    }
    if authority.bytes().any(|b| {
        !(0x21..=0x7E).contains(&b) || matches!(b, b'/' | b'?' | b'#' | b'@' | b'"' | b'\\')
    }) {
        return Err(WebBotAuthError::InvalidAuthority(
            "authority contains invalid characters",
        ));
    }
    Ok(())
}

/// Parameters for constructing RFC 9421 Web Bot Auth `Signature-Input`,
/// `Signature-Agent`, and canonical Signature Base.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebBotAuthParams {
    /// RFC 8941 dictionary label (default: `"sig1"`).
    pub label: String,
    /// Public key identifier (`keyid`, typically JWK thumbprint).
    pub keyid: String,
    /// Agent directory URL (`https://...`, unquoted).
    pub signature_agent_url: String,
    /// Target origin `@authority` (`host` or `host:port`).
    pub authority: String,
    /// Unix timestamp in seconds when the signature was created.
    pub created: u64,
    /// Unix timestamp in seconds when the signature expires (`expires > created`).
    pub expires: u64,
    /// Optional replay-protection nonce.
    pub nonce: Option<String>,
}

impl WebBotAuthParams {
    /// Create new Web Bot Auth parameters with default label `"sig1"`.
    pub fn new(
        keyid: impl Into<String>,
        signature_agent_url: impl Into<String>,
        authority: impl Into<String>,
        created: u64,
        expires: u64,
    ) -> Self {
        Self {
            label: DEFAULT_SIGNATURE_LABEL.to_owned(),
            keyid: keyid.into(),
            signature_agent_url: signature_agent_url.into(),
            authority: authority.into(),
            created,
            expires,
            nonce: None,
        }
    }

    /// Override the RFC 9421 signature label (default: `"sig1"`).
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// Attach an optional replay-protection `nonce` parameter.
    pub fn with_nonce(mut self, nonce: impl Into<String>) -> Self {
        self.nonce = Some(nonce.into());
        self
    }

    /// Validate all fields against RFC 9421 / RFC 8941 / Web Bot Auth rules.
    pub fn validate(&self) -> Result<(), WebBotAuthError> {
        validate_sf_key(&self.label)?;
        if !validate_sf_string_content(&self.keyid) {
            return Err(WebBotAuthError::InvalidKeyId(
                "keyid must be non-empty printable ASCII without quotes or backslashes",
            ));
        }
        validate_signature_agent_url(&self.signature_agent_url)?;
        validate_authority(&self.authority)?;
        if self.expires <= self.created {
            return Err(WebBotAuthError::InvalidTimestamps(
                "expires must be strictly greater than created",
            ));
        }
        if let Some(ref nonce) = self.nonce {
            if !validate_sf_string_content(nonce) {
                return Err(WebBotAuthError::InvalidNonce(
                    "nonce must be non-empty printable ASCII without quotes or backslashes",
                ));
            }
        }
        Ok(())
    }

    /// Build the `@signature-params` value:
    /// `("@authority" "signature-agent");alg="ed25519";keyid="...";created=...;expires=...;tag="web-bot-auth"`
    pub fn build_signature_params(&self) -> Result<String, WebBotAuthError> {
        self.validate()?;
        let mut out = String::with_capacity(128 + self.keyid.len());
        out.push_str("(\"@authority\" \"signature-agent\");alg=\"");
        out.push_str(WEB_BOT_AUTH_ALG);
        out.push_str("\";keyid=\"");
        out.push_str(&self.keyid);
        out.push_str("\";created=");
        out.push_str(&self.created.to_string());
        out.push_str(";expires=");
        out.push_str(&self.expires.to_string());
        if let Some(ref nonce) = self.nonce {
            out.push_str(";nonce=\"");
            out.push_str(nonce);
            out.push('"');
        }
        out.push_str(";tag=\"");
        out.push_str(WEB_BOT_AUTH_TAG);
        out.push('"');
        Ok(out)
    }

    /// Build the full `Signature-Input` header value:
    /// `<label>=("@authority" "signature-agent");alg="ed25519";keyid="...";created=...;expires=...;tag="web-bot-auth"`
    pub fn build_signature_input_header(&self) -> Result<String, WebBotAuthError> {
        let params = self.build_signature_params()?;
        let mut out = String::with_capacity(self.label.len() + 1 + params.len());
        out.push_str(&self.label);
        out.push('=');
        out.push_str(&params);
        Ok(out)
    }

    /// Build the canonical RFC 9421 §2.5 Signature Base to be signed by an
    /// Ed25519 private key.
    ///
    /// Format (no trailing newline):
    /// ```text
    /// "@authority": <lowercase-authority>
    /// "signature-agent": "<https-url>"
    /// "@signature-params": ("@authority" "signature-agent");alg="ed25519";keyid="...";created=...;expires=...;tag="web-bot-auth"
    /// ```
    pub fn build_signature_base(&self) -> Result<String, WebBotAuthError> {
        let params = self.build_signature_params()?;
        let authority_lower = self.authority.to_ascii_lowercase();
        let mut base = String::with_capacity(
            64 + authority_lower.len() + self.signature_agent_url.len() + params.len(),
        );
        base.push_str("\"@authority\": ");
        base.push_str(&authority_lower);
        base.push('\n');
        base.push_str("\"signature-agent\": \"");
        base.push_str(&self.signature_agent_url);
        base.push_str("\"\n");
        base.push_str("\"@signature-params\": ");
        base.push_str(&params);
        Ok(base)
    }

    /// Construct canonical signature base and invoke a pluggable Ed25519 signer
    /// callback returning the 64-byte signature, producing ready-to-send
    /// `Signature-Agent`, `Signature-Input`, and `Signature` headers.
    pub fn sign_with_ed25519<F>(
        &self,
        signer: F,
    ) -> Result<SignedWebBotAuthHeaders, WebBotAuthError>
    where
        F: FnOnce(&[u8]) -> Result<[u8; 64], String>,
    {
        let params = self.build_signature_params()?;
        let base = self.build_signature_base()?;
        let raw_sig = signer(base.as_bytes()).map_err(WebBotAuthError::SignerFailed)?;

        let signature_agent = format_signature_agent(&self.signature_agent_url)?;
        let signature_input = format!("{}={}", self.label, params);
        let signature = format!("{}=:{}:", self.label, encode_base64_standard(&raw_sig));

        Ok(SignedWebBotAuthHeaders {
            signature_agent,
            signature_input,
            signature,
            signature_base: base,
        })
    }
}

/// Ready-to-send RFC 9421 Web Bot Auth HTTP headers produced by
/// [`WebBotAuthParams::sign_with_ed25519`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignedWebBotAuthHeaders {
    pub signature_agent: String,
    pub signature_input: String,
    pub signature: String,
    pub signature_base: String,
}

impl SignedWebBotAuthHeaders {
    /// Attach `Signature-Agent`, `Signature-Input`, and `Signature` headers
    /// onto `request`.
    pub fn apply_to_request(&self, request: &mut HttpRequest) {
        request
            .headers
            .insert("Signature-Agent".to_owned(), self.signature_agent.clone());
        request
            .headers
            .insert("Signature-Input".to_owned(), self.signature_input.clone());
        request
            .headers
            .insert("Signature".to_owned(), self.signature.clone());
    }
}

/// Zero-dependency RFC 4648 standard Base64 encoder (used for RFC 8941 byte
/// sequence `:<base64>:` encoding of 64-byte Ed25519 signatures).
pub fn encode_base64_standard(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let (chunks, remainder) = input.as_chunks::<3>();
    for chunk in chunks {
        let n = (u32::from(chunk[0]) << 16) | (u32::from(chunk[1]) << 8) | u32::from(chunk[2]);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    match remainder {
        [a] => {
            let n = u32::from(*a) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_signature_agent_structured_string() {
        assert_eq!(
            validate_signature_agent("\"https://bot.rustscrapling.dev\""),
            Ok("https://bot.rustscrapling.dev")
        );
        assert_eq!(
            validate_signature_agent(
                "  \"https://example.org/.well-known/http-message-signatures-directory\"  "
            ),
            Ok("https://example.org/.well-known/http-message-signatures-directory")
        );
        assert!(validate_signature_agent("https://bot.rustscrapling.dev").is_err());
        assert!(validate_signature_agent("\"http://insecure.example.com\"").is_err());
        assert!(validate_signature_agent("\"https://user:pass@example.com\"").is_err());
        assert!(validate_signature_agent("\"https://example.com/#frag\"").is_err());
        assert!(validate_signature_agent("\"https://example.com/has space\"").is_err());
        assert_eq!(
            format_signature_agent("https://bot.rustscrapling.dev").unwrap(),
            "\"https://bot.rustscrapling.dev\""
        );
    }

    #[test]
    fn builds_canonical_signature_input_and_signature_base() {
        let params = WebBotAuthParams::new(
            "poqkLGiymh_W0uP6PZFw-dSqlMDLovES6_2lk7b5s2E",
            "https://bot.rustscrapling.dev",
            "Example.COM:443",
            1_765_800_000,
            1_765_800_300,
        );

        let sig_input = params.build_signature_input_header().unwrap();
        assert_eq!(
            sig_input,
            "sig1=(\"@authority\" \"signature-agent\");alg=\"ed25519\";keyid=\"poqkLGiymh_W0uP6PZFw-dSqlMDLovES6_2lk7b5s2E\";created=1765800000;expires=1765800300;tag=\"web-bot-auth\""
        );

        let base = params.build_signature_base().unwrap();
        let expected_base = concat!(
            "\"@authority\": example.com:443\n",
            "\"signature-agent\": \"https://bot.rustscrapling.dev\"\n",
            "\"@signature-params\": (\"@authority\" \"signature-agent\");alg=\"ed25519\";keyid=\"poqkLGiymh_W0uP6PZFw-dSqlMDLovES6_2lk7b5s2E\";created=1765800000;expires=1765800300;tag=\"web-bot-auth\""
        );
        assert_eq!(base, expected_base);
        assert!(!base.ends_with('\n'));
    }

    #[test]
    fn pluggable_ed25519_signer_produces_rfc9421_headers() {
        let params = WebBotAuthParams::new(
            "test-key-1",
            "https://bot.rustscrapling.dev",
            "api.example.org",
            1_765_800_000,
            1_765_800_120,
        )
        .with_nonce("abc123");

        let mut observed_base = Vec::new();
        let signed = params
            .sign_with_ed25519(|base| {
                observed_base.extend_from_slice(base);
                Ok([0xABu8; 64])
            })
            .unwrap();

        assert_eq!(observed_base, signed.signature_base.as_bytes());
        assert_eq!(signed.signature_agent, "\"https://bot.rustscrapling.dev\"");
        assert!(signed
            .signature_input
            .contains(";nonce=\"abc123\";tag=\"web-bot-auth\""));
        assert!(signed.signature.starts_with("sig1=:"));
        assert!(signed.signature.ends_with(':'));
        assert_eq!(
            signed.signature,
            format!("sig1=:{}:", encode_base64_standard(&[0xABu8; 64]))
        );

        let mut req = HttpRequest::get("https://api.example.org/data");
        signed.apply_to_request(&mut req);
        assert_eq!(
            req.headers.get("Signature-Agent").map(String::as_str),
            Some("\"https://bot.rustscrapling.dev\"")
        );
        assert_eq!(
            req.headers.get("Signature-Input").map(String::as_str),
            Some(signed.signature_input.as_str())
        );
        assert_eq!(
            req.headers.get("Signature").map(String::as_str),
            Some(signed.signature.as_str())
        );
    }

    #[test]
    fn rejects_invalid_timestamps_and_labels() {
        let bad_ts =
            WebBotAuthParams::new("k1", "https://bot.example.com", "example.com", 1000, 1000);
        assert!(matches!(
            bad_ts.build_signature_base(),
            Err(WebBotAuthError::InvalidTimestamps(_))
        ));

        let bad_label =
            WebBotAuthParams::new("k1", "https://bot.example.com", "example.com", 1000, 1060)
                .with_label("UPPER");
        assert!(matches!(
            bad_label.build_signature_base(),
            Err(WebBotAuthError::InvalidLabel(_))
        ));
    }

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64_standard(b""), "");
        assert_eq!(encode_base64_standard(b"f"), "Zg==");
        assert_eq!(encode_base64_standard(b"fo"), "Zm8=");
        assert_eq!(encode_base64_standard(b"foo"), "Zm9v");
        assert_eq!(encode_base64_standard(b"foobar"), "Zm9vYmFy");
    }
}
