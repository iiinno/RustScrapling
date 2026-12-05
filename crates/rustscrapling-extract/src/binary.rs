//! Safe detection and metadata for non-text binary responses.
//!
//! Images, archives, media, and raw `application/octet-stream` payloads must
//! never be decoded as garbled UTF-8 text; callers receive an empty body plus
//! [`BinaryInfo`] (`content_type`, `bytes`) while raw-file saving (`--out`)
//! keeps the original bytes intact.

use serde::Serialize;

use crate::pdf::is_pdf;

/// Metadata reported when a response is a non-text binary payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BinaryInfo {
    pub content_type: String,
    pub bytes: usize,
}

fn normalized_media_type(content_type: Option<&str>) -> Option<String> {
    let raw = content_type?.split(';').next()?.trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_ascii_lowercase())
    }
}

fn is_explicit_text_media_type(media_type: &str) -> bool {
    media_type.starts_with("text/")
        || media_type == "image/svg+xml"
        || media_type == "application/json"
        || media_type.ends_with("+json")
        || media_type == "application/xml"
        || media_type.ends_with("+xml")
        || media_type == "application/javascript"
        || media_type == "application/x-javascript"
        || media_type == "application/ecmascript"
        || media_type == "application/x-www-form-urlencoded"
        || media_type == "application/yaml"
        || media_type == "application/x-yaml"
        || media_type == "application/toml"
        || media_type == "application/csv"
}

fn is_binary_media_type(media_type: &str) -> bool {
    if is_explicit_text_media_type(media_type) {
        return false;
    }
    if media_type.starts_with("image/")
        || media_type.starts_with("audio/")
        || media_type.starts_with("video/")
        || media_type.starts_with("font/")
    {
        return true;
    }
    matches!(
        media_type,
        "application/octet-stream"
            | "application/zip"
            | "application/x-zip-compressed"
            | "application/gzip"
            | "application/x-gzip"
            | "application/x-tar"
            | "application/tar"
            | "application/x-bzip2"
            | "application/x-xz"
            | "application/zstd"
            | "application/x-7z-compressed"
            | "application/x-rar-compressed"
            | "application/vnd.rar"
            | "application/wasm"
            | "application/msword"
            | "application/vnd.ms-excel"
            | "application/vnd.ms-powerpoint"
    ) || media_type.starts_with("application/vnd.openxmlformats-officedocument.")
}

/// Sniff well-known non-text binary formats from their magic bytes.
pub fn sniff_binary_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08")
    {
        return Some("application/zip");
    }
    if bytes.starts_with(&[0x1F, 0x8B]) {
        return Some("application/gzip");
    }
    if bytes.len() >= 263 && &bytes[257..262] == b"ustar" {
        return Some("application/x-tar");
    }
    if bytes.starts_with(b"BZh") && bytes.len() >= 4 && matches!(bytes[3], b'1'..=b'9') {
        return Some("application/x-bzip2");
    }
    if bytes.starts_with(&[0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00]) {
        return Some("application/x-xz");
    }
    if bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        return Some("application/zstd");
    }
    if bytes.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        return Some("application/x-7z-compressed");
    }
    if bytes.starts_with(b"\x00asm") {
        return Some("application/wasm");
    }
    if bytes.starts_with(b"\x7fELF") {
        return Some("application/octet-stream");
    }
    None
}

/// Returns `true` when the payload is a non-text binary (not a PDF, HTML, or
/// text document) that should not be decoded into text/markdown.
pub fn is_non_text_binary(content_type: Option<&str>, bytes: &[u8]) -> bool {
    detect_binary_info(content_type, bytes).is_some()
}

/// Detect whether `(content_type, bytes)` represents a non-text binary payload
/// and return its normalized `content_type` and byte length.
///
/// PDF payloads return `None` here so they are routed to the PDF extractor.
pub fn detect_binary_info(content_type: Option<&str>, bytes: &[u8]) -> Option<BinaryInfo> {
    if is_pdf(content_type, bytes) {
        return None;
    }
    let media_type = normalized_media_type(content_type);
    if let Some(ref mt) = media_type {
        if is_explicit_text_media_type(mt) {
            return None;
        }
        if is_binary_media_type(mt) {
            let effective = if mt == "application/octet-stream" {
                sniff_binary_media_type(bytes)
                    .map(str::to_owned)
                    .unwrap_or_else(|| mt.clone())
            } else {
                mt.clone()
            };
            return Some(BinaryInfo {
                content_type: effective,
                bytes: bytes.len(),
            });
        }
    }
    if let Some(sniffed) = sniff_binary_media_type(bytes) {
        return Some(BinaryInfo {
            content_type: sniffed.to_owned(),
            bytes: bytes.len(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_png_by_header_and_magic() {
        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let info = detect_binary_info(Some("image/png"), png).unwrap();
        assert_eq!(info.content_type, "image/png");
        assert_eq!(info.bytes, png.len());

        let sniffed = detect_binary_info(None, png).unwrap();
        assert_eq!(sniffed.content_type, "image/png");
    }

    #[test]
    fn detects_zip_and_octet_stream() {
        let zip = b"PK\x03\x04\x14\x00\x00\x00";
        let info = detect_binary_info(Some("application/octet-stream"), zip).unwrap();
        assert_eq!(info.content_type, "application/zip");
        assert_eq!(info.bytes, zip.len());

        let raw = b"\x01\x02\x03\x04";
        let octet = detect_binary_info(Some("application/octet-stream"), raw).unwrap();
        assert_eq!(octet.content_type, "application/octet-stream");
        assert_eq!(octet.bytes, 4);
    }

    #[test]
    fn does_not_classify_pdf_or_svg_or_html_as_binary() {
        assert!(detect_binary_info(Some("application/pdf"), b"%PDF-1.4\n").is_none());
        assert!(detect_binary_info(Some("application/octet-stream"), b"%PDF-1.4\n").is_none());
        assert!(detect_binary_info(Some("image/svg+xml"), b"<svg></svg>").is_none());
        assert!(detect_binary_info(Some("text/html; charset=utf-8"), b"<html></html>").is_none());
    }
}
