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
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarcRecord {
    pub record_id: String,
    pub target_uri: String,
    pub warc_date: String,
    pub fetched_at_unix_ms: u64,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub block_digest: Option<String>,
    pub payload_digest: Option<String>,
}

impl WarcRecord {
    /// Construct a WARC/1.1 response record with deterministic UUIDv5-style record ID
    /// and ISO 28500 SHA-256 block/payload digests.
    pub fn new(
        target_uri: impl Into<String>,
        warc_date: impl Into<String>,
        fetched_at_unix_ms: u64,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> Self {
        let target_uri = target_uri.into();
        let warc_date = warc_date.into();
        let seed = format!("{target_uri}|{fetched_at_unix_ms}|{status}|{}", body.len());
        let h = sha256_digest(seed.as_bytes());
        let hex = &h[7..];
        let record_id = format!(
            "<urn:uuid:{}-{}-{}-{}-{}>",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        );
        let payload_digest = Some(sha256_digest(&body));
        Self {
            record_id,
            target_uri,
            warc_date,
            fetched_at_unix_ms,
            status,
            headers,
            body,
            block_digest: None,
            payload_digest,
        }
    }
}

fn is_gzip_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gz"))
}

fn encode_warc_record(record: &WarcRecord) -> Vec<u8> {
    let mut http_payload = Vec::with_capacity(record.body.len() + 256);
    http_payload.extend_from_slice(format!("HTTP/1.1 {} OK\r\n", record.status).as_bytes());
    for (k, v) in &record.headers {
        http_payload.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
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
            &record.target_uri,
            &record.warc_date,
            record.fetched_at_unix_ms,
            record.status,
            vec![],
            record.body.clone(),
        )
        .record_id
    } else {
        record.record_id.clone()
    };

    let warc_header = format!(
        "WARC/1.1\r\n\
         WARC-Type: response\r\n\
         WARC-Record-ID: {record_id}\r\n\
         WARC-Target-URI: {}\r\n\
         WARC-Date: {}\r\n\
         WARC-Block-Digest: {block_digest}\r\n\
         WARC-Payload-Digest: {payload_digest}\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n",
        record.target_uri,
        record.warc_date,
        http_payload.len()
    );

    let mut raw = Vec::with_capacity(warc_header.len() + http_payload.len() + 4);
    raw.extend_from_slice(warc_header.as_bytes());
    raw.extend_from_slice(&http_payload);
    raw.extend_from_slice(b"\r\n\r\n");
    raw
}

/// Append a WARC/1.1 `response` record to `path` (supports `.warc` and `.warc.gz`).
pub fn append_warc_response(path: &Path, record: &WarcRecord) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("creating WARC directory: {e}"))?;
        }
    }
    let raw = encode_warc_record(record);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("opening WARC {}: {e}", path.display()))?;

    if is_gzip_path(path) {
        let mut gz = GzEncoder::new(&mut file, Compression::default());
        gz.write_all(&raw)
            .map_err(|e| format!("compressing WARC record: {e}"))?;
        gz.finish()
            .map_err(|e| format!("finalizing WARC gzip member: {e}"))?;
    } else {
        file.write_all(&raw)
            .map_err(|e| format!("writing WARC record: {e}"))?;
    }
    Ok(())
}

/// Read all WARC/1.1 `response` records from `path` (transparently handles `.warc.gz`).
pub fn read_warc_responses(path: &Path) -> Result<Vec<WarcRecord>, String> {
    let file = File::open(path).map_err(|e| format!("opening WARC {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    if is_gzip_path(path) {
        let mut gz = MultiGzDecoder::new(BufReader::new(file));
        gz.read_to_end(&mut buf)
            .map_err(|e| format!("decompressing WARC {}: {e}", path.display()))?;
    } else {
        BufReader::new(file)
            .read_to_end(&mut buf)
            .map_err(|e| format!("reading WARC {}: {e}", path.display()))?;
    }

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
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "warc-type" => warc_type = val.to_string(),
                    "warc-record-id" => record_id = val.to_string(),
                    "warc-target-uri" => target_uri = val.to_string(),
                    "warc-date" => warc_date = val.to_string(),
                    "warc-block-digest" => block_digest = Some(val.to_string()),
                    "warc-payload-digest" => payload_digest = Some(val.to_string()),
                    "content-length" => {
                        content_len = val
                            .parse::<usize>()
                            .map_err(|e| format!("invalid WARC Content-Length: {e}"))?;
                    }
                    _ => {}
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
    let mut headers = Vec::new();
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

/// Deterministically replay provenance extraction over all response records in a WARC archive.
pub fn replay_warc_provenance(
    path: &Path,
    query: Option<&str>,
) -> Result<Vec<ProvenanceDocument>, String> {
    let records = read_warc_responses(path)?;
    let mut docs = Vec::with_capacity(records.len());
    for rec in records {
        let html = String::from_utf8_lossy(&rec.body);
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

    #[test]
    fn deterministic_warc_and_warc_gz_roundtrip_replay() {
        let html = b"<html><head><title>WARC Replay</title></head><body><article>\
            <p>Archived ISO 28500 WARC response with verified SHA-256 block and payload digests.</p>\
            </article></body></html>"
            .to_vec();
        let rec = WarcRecord::new(
            "https://example.com/archive/1",
            "2026-12-03T00:00:00Z",
            1_764_720_000_000,
            200,
            vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
            html,
        );

        for ext in ["warc", "warc.gz"] {
            let path = std::env::temp_dir().join(format!("rustscrapling_test_replay.{ext}"));
            let _ = std::fs::remove_file(&path);
            append_warc_response(&path, &rec).unwrap();
            let read = read_warc_responses(&path).unwrap();
            assert_eq!(read.len(), 1);
            assert!(read[0].record_id.starts_with("<urn:uuid:"));
            assert!(read[0]
                .block_digest
                .as_deref()
                .unwrap()
                .starts_with("sha256:"));
            assert!(read[0]
                .payload_digest
                .as_deref()
                .unwrap()
                .starts_with("sha256:"));

            let replay1 = replay_warc_provenance(&path, Some("WARC")).unwrap();
            let replay2 = replay_warc_provenance(&path, Some("WARC")).unwrap();
            assert_eq!(replay1, replay2);
            assert_eq!(
                replay1[0].to_footnote_markdown(),
                replay2[0].to_footnote_markdown()
            );
            let _ = std::fs::remove_file(&path);
        }
    }
}
