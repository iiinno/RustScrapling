//! ISO 28500 WARC/1.1 writer, reader, and deterministic provenance replay (§4.1).
//! Supports both plain `.warc` and multi-member gzip `.warc.gz` archives.

use crate::provenance::{
    extract_with_provenance, sha256_digest, ProvenanceDocument, ProvenanceMeta,
};
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarcRecord {
    pub record_id: String,
    pub target_uri: String,
    /// W3C-DTF UTC timestamp (`2026-12-03T00:00:00.000Z`), as ISO 28500 requires.
    pub warc_date: String,
    pub fetched_at_unix_ms: u64,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub block_digest: Option<String>,
    pub payload_digest: Option<String>,
}

/// `unix_ms` as a W3C-DTF UTC timestamp with millisecond precision.
pub fn warc_date_from_unix_ms(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let millis = unix_ms % 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil date from days since 1970-01-01 (Howard Hinnant, `civil_from_days`).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

impl WarcRecord {
    /// A WARC/1.1 response record. The record ID is derived from the target,
    /// the fetch time, the status and the payload digest, so the same capture
    /// always gets the same ID and different captures do not collide.
    pub fn new(
        target_uri: impl Into<String>,
        fetched_at_unix_ms: u64,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Self {
        let target_uri = target_uri.into();
        let payload_digest = sha256_digest(&body);
        let seed = format!("{target_uri}|{fetched_at_unix_ms}|{status}|{payload_digest}");
        let record_id = uuid_from_digest(&sha256_digest(seed.as_bytes()));
        Self {
            record_id,
            target_uri,
            warc_date: warc_date_from_unix_ms(fetched_at_unix_ms),
            fetched_at_unix_ms,
            status,
            headers,
            body,
            block_digest: None,
            payload_digest: Some(payload_digest),
        }
    }
}

/// An RFC 9562 version-8 (custom) UUID URN from a `sha256:<hex>` digest.
fn uuid_from_digest(digest: &str) -> String {
    let hex = &digest["sha256:".len()..];
    let variant = (u8::from_str_radix(&hex[16..17], 16).unwrap_or(0) & 0x3) | 0x8;
    format!(
        "<urn:uuid:{}-{}-8{}-{:x}{}-{}>",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        variant,
        &hex[17..20],
        &hex[20..32]
    )
}

fn is_gzip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gz"))
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        410 => "Gone",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// The stored body is already decoded (no transfer or content coding), so
/// headers describing the wire form would make a WARC reader decode it again.
/// They are kept under `X-Archive-Orig-*` and `Content-Length` is restated.
fn archived_headers(headers: &[(String, String)], body_len: usize) -> Vec<(String, String)> {
    let mut out = Vec::with_capacity(headers.len() + 1);
    for (name, value) in headers {
        if ["content-encoding", "transfer-encoding", "content-length"]
            .iter()
            .any(|wire| name.eq_ignore_ascii_case(wire))
        {
            out.push((format!("X-Archive-Orig-{name}"), value.clone()));
        } else {
            out.push((name.clone(), value.clone()));
        }
    }
    out.push(("Content-Length".to_string(), body_len.to_string()));
    out
}

/// Header names and values must stay on one line, or they would inject
/// headers or records into the archive.
fn one_line(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

fn encode_warc_record(record: &WarcRecord) -> Vec<u8> {
    let mut http_payload = Vec::with_capacity(record.body.len() + 256);
    http_payload.extend_from_slice(
        format!(
            "HTTP/1.1 {} {}\r\n",
            record.status,
            reason_phrase(record.status)
        )
        .as_bytes(),
    );
    for (k, v) in archived_headers(&record.headers, record.body.len()) {
        http_payload
            .extend_from_slice(format!("{}: {}\r\n", one_line(&k), one_line(&v)).as_bytes());
    }
    http_payload.extend_from_slice(
        format!(
            "X-RustScrapling-Fetched-At: {}\r\n\r\n",
            record.fetched_at_unix_ms
        )
        .as_bytes(),
    );
    http_payload.extend_from_slice(&record.body);

    let block_digest = record
        .block_digest
        .clone()
        .unwrap_or_else(|| sha256_digest(&http_payload));
    let payload_digest = record
        .payload_digest
        .clone()
        .unwrap_or_else(|| sha256_digest(&record.body));
    let record_id = if record.record_id.is_empty() {
        WarcRecord::new(
            record.target_uri.clone(),
            record.fetched_at_unix_ms,
            record.status,
            Vec::new(),
            record.body.clone(),
        )
        .record_id
    } else {
        record.record_id.clone()
    };
    let warc_date = if record.warc_date.is_empty() {
        warc_date_from_unix_ms(record.fetched_at_unix_ms)
    } else {
        record.warc_date.clone()
    };

    let warc_header = format!(
        "WARC/1.1\r\n\
         WARC-Type: response\r\n\
         WARC-Record-ID: {}\r\n\
         WARC-Target-URI: {}\r\n\
         WARC-Date: {}\r\n\
         WARC-Block-Digest: {block_digest}\r\n\
         WARC-Payload-Digest: {payload_digest}\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n",
        one_line(&record_id),
        one_line(&record.target_uri),
        one_line(&warc_date),
        http_payload.len()
    );

    let mut raw = Vec::with_capacity(warc_header.len() + http_payload.len() + 4);
    raw.extend_from_slice(warc_header.as_bytes());
    raw.extend_from_slice(&http_payload);
    raw.extend_from_slice(b"\r\n\r\n");
    raw
}

/// An open WARC file that records are appended to. Records are encoded (and,
/// for `.warc.gz`, compressed as one gzip member each) outside the lock, so
/// concurrent fetches only serialize on the write itself.
pub struct WarcWriter {
    path: PathBuf,
    gzip: bool,
    file: Mutex<File>,
}

impl WarcWriter {
    pub fn create(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating WARC directory: {e}"))?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("opening WARC {}: {e}", path.display()))?;
        Ok(Self {
            path: path.to_path_buf(),
            gzip: is_gzip_path(path),
            file: Mutex::new(file),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&self, record: &WarcRecord) -> Result<(), String> {
        let raw = encode_warc_record(record);
        let bytes = if self.gzip {
            let mut gz = GzEncoder::new(Vec::with_capacity(raw.len() / 3), Compression::default());
            gz.write_all(&raw)
                .map_err(|e| format!("compressing WARC record: {e}"))?;
            gz.finish()
                .map_err(|e| format!("finalizing WARC gzip member: {e}"))?
        } else {
            raw
        };
        let mut file = self
            .file
            .lock()
            .map_err(|_| "WARC writer lock poisoned".to_string())?;
        file.write_all(&bytes)
            .and_then(|()| file.flush())
            .map_err(|e| format!("writing WARC {}: {e}", self.path.display()))
    }
}

/// Append one WARC/1.1 `response` record to `path` (`.warc` or `.warc.gz`).
pub fn append_warc_response(path: &Path, record: &WarcRecord) -> Result<(), String> {
    WarcWriter::create(path)?.append(record)
}

/// Upper bound on bytes read/decompressed by [`read_warc_responses`] (256 MiB)
/// so a malicious `.warc.gz` gzip bomb cannot exhaust process memory.
const MAX_WARC_READ_BYTES: u64 = 256 * 1024 * 1024;
const MAX_WARC_PREALLOC_BYTES: usize = 1024 * 1024;

fn read_bounded<R: Read>(
    reader: R,
    max_bytes: u64,
    initial_cap: usize,
    path: &Path,
    verb: &str,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(initial_cap.min(MAX_WARC_PREALLOC_BYTES));
    reader
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| format!("{verb} WARC {}: {e}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "WARC {} exceeds maximum size of {max_bytes} bytes",
            path.display()
        ));
    }
    Ok(buf)
}

/// Read all WARC/1.1 `response` records from `path` (transparently handles `.warc.gz`).
pub fn read_warc_responses(path: &Path) -> Result<Vec<WarcRecord>, String> {
    let file = File::open(path).map_err(|e| format!("opening WARC {}: {e}", path.display()))?;
    let buf = if is_gzip_path(path) {
        let gz = MultiGzDecoder::new(BufReader::new(file));
        read_bounded(gz, MAX_WARC_READ_BYTES, 0, path, "decompressing")?
    } else {
        let meta_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if meta_len > MAX_WARC_READ_BYTES {
            return Err(format!(
                "WARC {} exceeds maximum size of {MAX_WARC_READ_BYTES} bytes",
                path.display()
            ));
        }
        read_bounded(
            BufReader::new(file),
            MAX_WARC_READ_BYTES,
            meta_len as usize,
            path,
            "reading",
        )?
    };

    let mut records = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        while pos < buf.len() && matches!(buf[pos], b'\r' | b'\n') {
            pos += 1;
        }
        if pos >= buf.len() {
            break;
        }
        let Some(hdr_end_rel) = find_crlfcrlf(&buf[pos..]) else {
            break;
        };
        let hdr_bytes = &buf[pos..pos + hdr_end_rel];
        let hdr_str = String::from_utf8_lossy(hdr_bytes);
        pos += hdr_end_rel + 4;

        let mut warc_type = String::new();
        let mut record_id = String::new();
        let mut target_uri = String::new();
        let mut warc_date = String::new();
        let mut block_digest = None;
        let mut payload_digest = None;
        let mut content_len: usize = 0;

        for line in hdr_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim();
                let val = v.trim();
                if key.eq_ignore_ascii_case("warc-type") {
                    warc_type = val.to_string();
                } else if key.eq_ignore_ascii_case("warc-record-id") {
                    record_id = val.to_string();
                } else if key.eq_ignore_ascii_case("warc-target-uri") {
                    target_uri = val.to_string();
                } else if key.eq_ignore_ascii_case("warc-date") {
                    warc_date = val.to_string();
                } else if key.eq_ignore_ascii_case("warc-block-digest") {
                    block_digest = Some(val.to_string());
                } else if key.eq_ignore_ascii_case("warc-payload-digest") {
                    payload_digest = Some(val.to_string());
                } else if key.eq_ignore_ascii_case("content-length") {
                    content_len = val
                        .parse::<usize>()
                        .map_err(|e| format!("invalid WARC Content-Length: {e}"))?;
                }
            }
        }
        if pos + content_len > buf.len() {
            return Err("truncated WARC record payload".into());
        }
        let payload = &buf[pos..pos + content_len];
        pos += content_len;

        if warc_type != "response" {
            continue;
        }

        // Verify block digest if present
        if let Some(expected) = &block_digest {
            let actual = sha256_digest(payload);
            if expected.starts_with("sha256:") && actual != *expected {
                return Err(format!(
                    "WARC block digest mismatch for {target_uri}: expected {expected}, got {actual}"
                ));
            }
        }

        let (status, headers, fetched_at_unix_ms, body) = parse_http_payload(payload);
        if let Some(expected) = &payload_digest {
            let actual = sha256_digest(&body);
            if expected.starts_with("sha256:") && actual != *expected {
                return Err(format!(
                    "WARC payload digest mismatch for {target_uri}: expected {expected}, got {actual}"
                ));
            }
        }

        records.push(WarcRecord {
            record_id,
            target_uri,
            warc_date,
            fetched_at_unix_ms,
            status,
            headers,
            body,
            block_digest,
            payload_digest,
        });
    }
    Ok(records)
}

fn find_crlfcrlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_payload(payload: &[u8]) -> (u16, Vec<(String, String)>, u64, Vec<u8>) {
    let Some(split) = find_crlfcrlf(payload) else {
        return (200, Vec::new(), 0, payload.to_vec());
    };
    let head = String::from_utf8_lossy(&payload[..split]);
    let body = payload[split + 4..].to_vec();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(200);
    let header_lines_est = payload[..split].iter().filter(|&&b| b == b'\n').count();
    let mut headers = Vec::with_capacity(header_lines_est);
    let mut fetched_at = 0u64;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if key.eq_ignore_ascii_case("x-rustscrapling-fetched-at") {
                fetched_at = val.parse::<u64>().unwrap_or(0);
            } else {
                headers.push((key.to_string(), val.to_string()));
            }
        }
    }
    (status, headers, fetched_at, body)
}

/// Deterministically replay provenance extraction over all response records
/// in a WARC archive. `decode` turns a record's body into text; pass the same
/// charset resolution the live fetch used so replay matches it.
pub fn replay_warc_provenance(
    path: &Path,
    query: Option<&str>,
    decode: impl Fn(&WarcRecord) -> Result<String, String>,
) -> Result<Vec<ProvenanceDocument>, String> {
    let records = read_warc_responses(path)?;
    let mut docs = Vec::with_capacity(records.len());
    for rec in records {
        let html = decode(&rec)?;
        let meta = ProvenanceMeta {
            source_url: rec.target_uri,
            fetched_at_unix_ms: rec.fetched_at_unix_ms,
            status: rec.status,
        };
        docs.push(extract_with_provenance(&html, &meta, query)?);
    }
    Ok(docs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lossy(rec: &WarcRecord) -> Result<String, String> {
        Ok(String::from_utf8_lossy(&rec.body).into_owned())
    }

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rustscrapling-warc-{}-{name}", std::process::id()))
    }

    #[test]
    fn deterministic_warc_and_warc_gz_roundtrip_replay() {
        let html = b"<html><head><title>WARC Replay</title></head><body><article>\
            <p>Archived ISO 28500 WARC response with verified SHA-256 block and payload digests.</p>\
            </article></body></html>"
            .to_vec();
        let rec = WarcRecord::new(
            "https://example.com/archive/1",
            1_764_720_000_000,
            200,
            vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
            html,
        );

        for ext in ["warc", "warc.gz"] {
            let path = scratch(&format!("roundtrip.{ext}"));
            let _ = std::fs::remove_file(&path);
            append_warc_response(&path, &rec).unwrap();
            let read = read_warc_responses(&path).unwrap();
            assert_eq!(read.len(), 1);
            assert_eq!(read[0].record_id, rec.record_id);
            assert_eq!(read[0].warc_date, "2025-12-03T00:00:00.000Z");
            assert!(read[0]
                .block_digest
                .as_deref()
                .unwrap()
                .starts_with("sha256:"));
            assert_eq!(read[0].payload_digest, rec.payload_digest);
            assert_eq!(read[0].body, rec.body);

            let replay1 = replay_warc_provenance(&path, Some("WARC"), lossy).unwrap();
            let replay2 = replay_warc_provenance(&path, Some("WARC"), lossy).unwrap();
            assert_eq!(replay1, replay2);
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn warc_dates_are_w3c_dtf_utc() {
        assert_eq!(warc_date_from_unix_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            warc_date_from_unix_ms(951_782_400_123),
            "2000-02-29T00:00:00.123Z"
        );
        assert_eq!(
            warc_date_from_unix_ms(1_764_806_399_999),
            "2025-12-03T23:59:59.999Z"
        );
    }

    #[test]
    fn record_ids_are_uuids_that_tell_captures_apart() {
        let a = WarcRecord::new("https://e.example/", 1, 200, vec![], b"aaaa".to_vec());
        let b = WarcRecord::new("https://e.example/", 1, 200, vec![], b"bbbb".to_vec());
        let a_again = WarcRecord::new("https://e.example/", 1, 200, vec![], b"aaaa".to_vec());
        assert_ne!(a.record_id, b.record_id, "same length, different body");
        assert_eq!(a.record_id, a_again.record_id);
        let uuid = a
            .record_id
            .trim_start_matches("<urn:uuid:")
            .trim_end_matches('>');
        let parts: Vec<_> = uuid.split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(parts[2].starts_with('8'));
        assert!(matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'));
    }

    #[test]
    fn wire_codings_are_archived_aside_and_the_status_line_is_truthful() {
        let rec = WarcRecord::new(
            "https://e.example/missing",
            1,
            404,
            vec![
                ("Content-Encoding".into(), "gzip".into()),
                ("Transfer-Encoding".into(), "chunked".into()),
                ("Content-Length".into(), "17".into()),
                ("X-Evil".into(), "a\r\nWARC/1.1".into()),
            ],
            b"not found".to_vec(),
        );
        let raw = String::from_utf8(encode_warc_record(&rec)).unwrap();
        assert!(raw.contains("HTTP/1.1 404 Not Found\r\n"), "{raw}");
        assert!(raw.contains("X-Archive-Orig-Content-Encoding: gzip\r\n"));
        assert!(raw.contains("X-Archive-Orig-Transfer-Encoding: chunked\r\n"));
        assert!(raw.contains("\r\nContent-Length: 9\r\n"));
        assert!(!raw.contains("\r\nContent-Encoding:"));
        assert_eq!(
            raw.matches("WARC/1.1").count(),
            2,
            "one record line, one header value"
        );
        assert!(raw.contains("X-Evil: a  WARC/1.1\r\n"));
    }

    #[test]
    fn a_writer_shared_between_threads_keeps_every_record_whole() {
        for ext in ["warc", "warc.gz"] {
            let path = scratch(&format!("threads.{ext}"));
            let _ = std::fs::remove_file(&path);
            let writer = std::sync::Arc::new(WarcWriter::create(&path).unwrap());
            let handles: Vec<_> = (0..8u64)
                .map(|i| {
                    let writer = std::sync::Arc::clone(&writer);
                    std::thread::spawn(move || {
                        for j in 0..10u64 {
                            let body = format!("<p>{i}-{j}</p>").repeat(200).into_bytes();
                            let rec = WarcRecord::new(
                                format!("https://e.example/{i}/{j}"),
                                i * 100 + j,
                                200,
                                vec![],
                                body,
                            );
                            writer.append(&rec).unwrap();
                        }
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            assert_eq!(read_warc_responses(&path).unwrap().len(), 80);
            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn a_tampered_payload_is_rejected() {
        let path = scratch("tamper.warc");
        let _ = std::fs::remove_file(&path);
        append_warc_response(
            &path,
            &WarcRecord::new("https://e.example/", 1, 200, vec![], b"original".to_vec()),
        )
        .unwrap();
        let raw = std::fs::read(&path).unwrap();
        let pos = raw.windows(8).position(|w| w == b"original").unwrap();
        let mut forged = raw.clone();
        forged[pos..pos + 8].copy_from_slice(b"ORIGINAL");
        std::fs::write(&path, forged).unwrap();
        let error = read_warc_responses(&path).unwrap_err();
        assert!(error.contains("digest mismatch"), "{error}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn read_bounded_rejects_oversized_gzip_stream() {
        let path = scratch("bomb.warc.gz");
        let _ = std::fs::remove_file(&path);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&vec![b'A'; 4096]).unwrap();
        let compressed = gz.finish().unwrap();
        let err = read_bounded(
            MultiGzDecoder::new(std::io::Cursor::new(compressed)),
            1024,
            0,
            &path,
            "decompressing",
        )
        .unwrap_err();
        assert!(err.contains("exceeds maximum size"), "{err}");
    }
}
