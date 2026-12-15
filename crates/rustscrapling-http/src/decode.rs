//! Response charset detection and zero-copy UTF-8 body decoding.

use encoding_rs::{CoderResult, Encoding};
use std::borrow::Cow;
use wreq::header::HeaderValue;

/// Maximum number of leading bytes scanned for an inline HTML `<meta charset>`
/// or `http-equiv` declaration without converting the body into a `String`.
pub(crate) const META_PRESCAN_LIMIT: usize = 2048;

/// Upper bound on upfront pre-allocated response / decompression buffer size (1 MiB).
pub(crate) const MAX_PRESIZED_BODY_CAP: usize = 1024 * 1024;

/// Compute a strict, bounded initial buffer capacity for streaming/decompressed
/// HTTP response bodies when `Content-Length` is known or absent.
#[inline]
pub(crate) fn pre_sized_stream_capacity(observed_bytes: usize, max_body_bytes: usize) -> usize {
    let cap_limit = max_body_bytes.min(MAX_PRESIZED_BODY_CAP);
    if cap_limit == 0 {
        return 0;
    }
    let target = if observed_bytes >= 32 * 1024 {
        512 * 1024
    } else if observed_bytes >= 8 * 1024 {
        256 * 1024
    } else {
        observed_bytes.saturating_mul(4).max(16 * 1024)
    };
    target.min(cap_limit)
}

/// Pre-size the UTF-8 output `String` for non-UTF-8 character encodings without
/// over-allocating `encoding_rs`'s worst-case 3x multiplier on HTML documents.
#[inline]
fn pre_sized_utf8_capacity(encoding: &'static Encoding, input_len: usize) -> usize {
    if encoding == encoding_rs::SHIFT_JIS
        || encoding == encoding_rs::EUC_JP
        || encoding == encoding_rs::GBK
        || encoding == encoding_rs::GB18030
        || encoding == encoding_rs::BIG5
        || encoding == encoding_rs::EUC_KR
        || encoding == encoding_rs::ISO_2022_JP
    {
        // Typical Japanese/CJK HTML is a mix of ASCII markup and 2-byte chars
        // expanding to 3-byte UTF-8 (~1.2x-1.5x input bytes).
        input_len.saturating_add(input_len / 2).saturating_add(16)
    } else {
        // Single-byte Latin/Cyrillic encodings expand by at most 1.0x-1.25x on HTML.
        input_len.saturating_add(input_len / 4).saturating_add(16)
    }
}

/// Decode a non-UTF-8 byte slice into a tightly pre-sized `String` using
/// `encoding_rs::Decoder::decode_to_string`, avoiding intermediate `Vec<u8>` or
/// `String` clones and avoiding worst-case 3x peak allocation on 256 KB–1 MB
/// Shift_JIS / EUC-JP responses.
fn decode_with_pre_sized_buffer(encoding: &'static Encoding, body: &[u8]) -> String {
    if body.is_empty() {
        return String::new();
    }
    let mut decoder = encoding.new_decoder_with_bom_removal();
    let mut out = String::with_capacity(pre_sized_utf8_capacity(encoding, body.len()));
    let mut src = body;
    loop {
        let (result, read, _) = decoder.decode_to_string(src, &mut out, true);
        src = &src[read..];
        match result {
            CoderResult::InputEmpty => break,
            CoderResult::OutputFull => {
                // Grow proportionally to remaining input bytes (at least 4 KiB).
                let extra = src.len().saturating_add(src.len() / 2).max(4096);
                out.reserve(extra);
            }
        }
    }
    out
}

pub(crate) fn header_value_to_string(value: &HeaderValue) -> String {
    match value.to_str() {
        Ok(s) => s.to_owned(),
        Err(_) => String::from_utf8_lossy(value.as_bytes()).into_owned(),
    }
}

/// Zero-allocation ASCII byte scan for `charset=...` within the leading
/// [`META_PRESCAN_LIMIT`] bytes of an HTML response.
fn sniff_meta_charset(body: &[u8]) -> Option<&'static Encoding> {
    let head = &body[..body.len().min(META_PRESCAN_LIMIT)];
    let mut i = 0;
    while i + 8 <= head.len() {
        let rel = head[i..head.len() - 7]
            .iter()
            .position(|&b| (b | 0x20) == b'c')?;
        i += rel;
        let boundary_ok = i == 0 || !(head[i - 1].is_ascii_alphanumeric() || head[i - 1] == b'_');
        if boundary_ok && head[i..i + 7].eq_ignore_ascii_case(b"charset") {
            let mut j = i + 7;
            while j < head.len() && head[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < head.len() && head[j] == b'=' {
                j += 1;
                while j < head.len() && head[j].is_ascii_whitespace() {
                    j += 1;
                }
                while j < head.len() && (head[j] == b'"' || head[j] == b'\'') {
                    j += 1;
                }
                let label_start = j;
                while j < head.len()
                    && (head[j].is_ascii_alphanumeric()
                        || matches!(head[j], b'-' | b'_' | b'.' | b':'))
                {
                    j += 1;
                }
                if j > label_start {
                    if let Some(enc) = Encoding::for_label(&head[label_start..j]) {
                        return Some(enc);
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    None
}

/// Statistical charset guesser using `chardetng` with early-stop chunked feeding.
/// Starts near the first non-UTF-8 byte (when preceded by a large ASCII head)
/// and stops once enough non-ASCII signal has been accumulated, avoiding a full
/// 64 KiB bigram scan on typical documents while still scanning up to 64 KiB on
/// mostly-ASCII pages.
fn guess_encoding(body: &[u8], valid_up_to: usize, url: &str) -> &'static Encoding {
    const CHUNK_SIZE: usize = 4096;
    const MAX_SCAN_BYTES: usize = 64 * 1024;
    const NON_ASCII_TARGET: usize = 2048;

    let mut detector = chardetng::EncodingDetector::new();
    let start = if valid_up_to > CHUNK_SIZE {
        valid_up_to - 512
    } else {
        0
    };
    let max_end = body.len().min(start + MAX_SCAN_BYTES);
    let slice = &body[start..max_end];
    let mut offset = 0;
    let mut non_ascii_seen = 0usize;
    while offset < slice.len() {
        let end = (offset + CHUNK_SIZE).min(slice.len());
        let chunk = &slice[offset..end];
        non_ascii_seen += chunk.iter().filter(|&&b| b >= 0x80).count();
        let reached_eof = start + end == body.len();
        detector.feed(chunk, reached_eof);
        if non_ascii_seen >= NON_ASCII_TARGET {
            break;
        }
        offset = end;
    }
    detector.guess(tld_hint_bytes(url), true)
}

fn resolve_explicit_encoding(
    headers: &[(String, String)],
    body: &[u8],
) -> Option<&'static Encoding> {
    charset_from_headers_ref(headers)
        .and_then(|label| Encoding::for_label(label.trim().trim_matches(['"', '\'']).as_bytes()))
        .or_else(|| sniff_meta_charset(body))
        .or_else(|| Encoding::for_bom(body).map(|(encoding, _)| encoding))
}

/// Zero-copy variant of [`decode_body`]: borrows `body` directly when the
/// resolved encoding is UTF-8 (or unspecified) and the bytes are valid UTF-8,
/// or when an ASCII-compatible encoding receives pure ASCII bytes.
pub fn decode_body_cow<'a>(
    headers: &[(String, String)],
    body: &'a [u8],
    url: &str,
) -> (Cow<'a, str>, &'static str) {
    let encoding = match resolve_explicit_encoding(headers, body) {
        Some(enc) => enc,
        None => {
            // `Encoding::for_bom` already ran and found no BOM, so we can
            // validate UTF-8 directly without stripping a prefix.
            match std::str::from_utf8(body) {
                Ok(utf8) => return (Cow::Borrowed(utf8), encoding_rs::UTF_8.name()),
                Err(err) => guess_encoding(body, err.valid_up_to(), url),
            }
        }
    };
    if encoding == encoding_rs::UTF_8 {
        let trimmed = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
        if let Ok(utf8) = std::str::from_utf8(trimmed) {
            return (Cow::Borrowed(utf8), encoding.name());
        }
        let (text, _) = encoding.decode_without_bom_handling(trimmed);
        return (text, encoding.name());
    }
    if encoding.is_ascii_compatible() && body.is_ascii() {
        if let Ok(ascii) = std::str::from_utf8(body) {
            return (Cow::Borrowed(ascii), encoding.name());
        }
    }
    (
        Cow::Owned(decode_with_pre_sized_buffer(encoding, body)),
        encoding.name(),
    )
}

/// Decode an HTTP body into text, resolving the charset from the response header,
/// an inline `<meta>` declaration in the first 2 KiB, a byte-order mark, valid
/// UTF-8, and finally a statistical guess biased by the URL's top-level domain.
///
/// Returns the decoded text and the name of the encoding that produced it, so
/// callers can report which path fired instead of silently mojibake-ing.
pub fn decode_body(headers: &[(String, String)], body: &[u8], url: &str) -> (String, &'static str) {
    let (text, encoding) = decode_body_cow(headers, body, url);
    (text.into_owned(), encoding)
}

/// Owned-buffer variant of [`decode_body`]: reuses the `Vec<u8>` allocation in
/// place without copying when the response is valid UTF-8 (including with a
/// leading UTF-8 BOM, which is stripped in place) or pure ASCII under an
/// ASCII-compatible encoding, and uses tightly pre-sized buffers for Shift_JIS
/// / EUC-JP and other legacy encodings.
pub fn decode_body_owned(
    headers: &[(String, String)],
    mut body: Vec<u8>,
    url: &str,
) -> (String, &'static str) {
    let explicit = resolve_explicit_encoding(headers, &body);
    match explicit {
        None => match String::from_utf8(body) {
            Ok(utf8) => (utf8, encoding_rs::UTF_8.name()),
            Err(err) => {
                let valid_up_to = err.utf8_error().valid_up_to();
                let bytes = err.into_bytes();
                let encoding = guess_encoding(&bytes, valid_up_to, url);
                let text = decode_with_pre_sized_buffer(encoding, &bytes);
                (text, encoding.name())
            }
        },
        Some(encoding) if encoding == encoding_rs::UTF_8 => {
            let had_bom = body.starts_with(b"\xEF\xBB\xBF");
            if had_bom {
                body.copy_within(3.., 0);
                body.truncate(body.len() - 3);
            }
            match String::from_utf8(body) {
                Ok(utf8) => (utf8, encoding.name()),
                Err(err) => {
                    let bytes = err.into_bytes();
                    let (text, _) = encoding.decode_without_bom_handling(&bytes);
                    (text.into_owned(), encoding.name())
                }
            }
        }
        Some(encoding) => {
            if encoding.is_ascii_compatible() && body.is_ascii() {
                if let Ok(utf8) = String::from_utf8(body) {
                    return (utf8, encoding.name());
                }
                unreachable!("ASCII bytes are always valid UTF-8");
            }
            let text = decode_with_pre_sized_buffer(encoding, &body);
            (text, encoding.name())
        }
    }
}

fn charset_from_headers_ref(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .and_then(|(_, value)| {
            value.split(';').find_map(|part| {
                let (key, val) = part.split_once('=')?;
                key.trim()
                    .eq_ignore_ascii_case("charset")
                    .then(|| val.trim())
            })
        })
}

/// The `charset` parameter of the `Content-Type` header, if any. Upstream
/// `ResponseFactory._extract_encoding` reads the same parameter.
pub fn charset_from_headers(headers: &[(String, String)]) -> Option<String> {
    charset_from_headers_ref(headers).map(str::to_owned)
}

/// Zero-copy variant of [`decode_with_label`]: borrows `body` directly when
/// `label` resolves to UTF-8 and the bytes are valid UTF-8, or when an
/// ASCII-compatible encoding receives pure ASCII bytes.
pub fn decode_with_label_cow<'a>(label: &str, body: &'a [u8]) -> Option<Cow<'a, str>> {
    let encoding = Encoding::for_label(label.trim().trim_matches(['"', '\'']).as_bytes())?;
    if encoding == encoding_rs::UTF_8 {
        let trimmed = body.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(body);
        if let Ok(utf8) = std::str::from_utf8(trimmed) {
            return Some(Cow::Borrowed(utf8));
        }
        return Some(encoding.decode_without_bom_handling(trimmed).0);
    }
    if encoding.is_ascii_compatible() && body.is_ascii() {
        if let Ok(ascii) = std::str::from_utf8(body) {
            return Some(Cow::Borrowed(ascii));
        }
    }
    Some(Cow::Owned(decode_with_pre_sized_buffer(encoding, body)))
}

/// Decode `body` with an explicit encoding label, which is how upstream
/// `Response(encoding=...)` hands its charset to the parser. Returns `None` for
/// an unknown label so the caller can fall back to charset detection.
pub fn decode_with_label(label: &str, body: &[u8]) -> Option<String> {
    decode_with_label_cow(label, body).map(Cow::into_owned)
}

/// The top-level-domain label of the URL's host, used as a chardetng hint.
fn tld_hint_bytes(url: &str) -> Option<&[u8]> {
    let after_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next()?;
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next()?
    } else {
        host_port.split(':').next()?
    };
    let label = host.rsplit('.').next()?;
    (!label.is_empty() && label.len() >= 2).then_some(label.as_bytes())
}
