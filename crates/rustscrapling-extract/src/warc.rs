use crate::provenance::{extract_with_provenance, ProvenanceDocument, ProvenanceMeta};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarcRecord {
    pub target_uri: String,
    pub warc_date: String,
    pub fetched_at_unix_ms: u64,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Append a WARC/1.1 `response` record to `path`.
pub fn append_warc_response(path: &Path, record: &WarcRecord) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating WARC directory: {e}"))?;
        }
    }
    let mut http_payload = Vec::new();
    http_payload.extend_from_slice(format!("HTTP/1.1 {} OK\r\n", record.status).as_bytes());
    for (k, v) in &record.headers {
        http_payload.extend_from_slice(format!("{k}: {v}\r\n").as_bytes());
    }
    http_payload.extend_from_slice(
        format!("X-RustScrapling-Fetched-At: {}\r\n\r\n", record.fetched_at_unix_ms).as_bytes(),
    );
    http_payload.extend_from_slice(&record.body);

    let warc_header = format!(
        "WARC/1.1\r\n\
         WARC-Type: response\r\n\
         WARC-Target-URI: {}\r\n\
         WARC-Date: {}\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n",
        record.target_uri,
        record.warc_date,
        http_payload.len()
    );

    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("opening WARC file: {e}"))?;
    file.write_all(warc_header.as_bytes())
        .and_then(|_| file.write_all(&http_payload))
        .and_then(|_| file.write_all(b"\r\n\r\n"))
        .map_err(|e| format!("writing WARC record: {e}"))
}

/// Read all WARC/1.1 `response` records from `path`.
pub fn read_warc_responses(path: &Path) -> Result<Vec<WarcRecord>, String> {
    let file = File::open(path).map_err(|e| format!("opening WARC file: {e}"))?;
    let mut buf = Vec::new();
    BufReader::new(file)
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading WARC file: {e}"))?;

    let mut records = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        while pos < buf.len() && (buf[pos] == b'\r' || buf[pos] == b'\n') {
            pos += 1;
        }
        if pos >= buf.len() {
            break;
        }
        let Some(hdr_rel) = find_crlfcrlf(&buf[pos..]) else {
            break;
        };
        let hdr_bytes = &buf[pos..pos + hdr_rel];
        let hdr_str = std::str::from_utf8(hdr_bytes)
            .map_err(|e| format!("invalid UTF-8 in WARC header: {e}"))?;
        pos += hdr_rel + 4;

        let mut warc_type = String::new();
        let mut target_uri = String::new();
        let mut warc_date = String::new();
        let mut content_len = 0usize;
        for line in hdr_str.split("\r\n") {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                let vt = v.trim();
                match kl.as_str() {
                    "warc-type" => warc_type = vt.to_ascii_lowercase(),
                    "warc-target-uri" => target_uri = vt.to_string(),
                    "warc-date" => warc_date = vt.to_string(),
                    "content-length" => content_len = vt.parse::<usize>().unwrap_or(0),
                    _ => {}
                }
            }
        }
        if pos + content_len > buf.len() {
            return Err("truncated WARC payload".to_string());
        }
        let payload = &buf[pos..pos + content_len];
        pos += content_len;

        if warc_type == "response" {
            let (status, headers, body) = parse_http_payload(payload);
            let fetched_at_unix_ms = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("x-rustscrapling-fetched-at"))
                .and_then(|(_, v)| v.parse::<u64>().ok())
                .unwrap_or(0);
            records.push(WarcRecord {
                target_uri,
                warc_date,
                fetched_at_unix_ms,
                status,
                headers,
                body,
            });
        }
    }
    Ok(records)
}

fn find_crlfcrlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_http_payload(payload: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let Some(split) = find_crlfcrlf(payload) else {
        return (200, Vec::new(), payload.to_vec());
    };
    let head = String::from_utf8_lossy(&payload[..split]);
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|s| s.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(200);
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    (status, headers, payload[split + 4..].to_vec())
}

/// Deterministic extraction replay from a saved WARC archive.
pub fn replay_warc_provenance(
    path: &Path,
    query: Option<&str>,
) -> Result<Vec<ProvenanceDocument>, String> {
    let records = read_warc_responses(path)?;
    let mut docs = Vec::with_capacity(records.len());
    for rec in records {
        let html = String::from_utf8_lossy(&rec.body);
        let doc = extract_with_provenance(
            &html,
            &ProvenanceMeta {
                source_url: rec.target_uri,
                fetched_at_unix_ms: rec.fetched_at_unix_ms,
                status: rec.status,
            },
            query,
        )?;
        docs.push(doc);
    }
    Ok(docs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warc_roundtrip_and_deterministic_replay() {
        let tmp = std::env::temp_dir().join("rustscrapling_phase1_replay_test.warc");
        let _ = std::fs::remove_file(&tmp);

        let html = "<html><head><title>Replay Test</title></head><body><article>\
                    <p>First deterministic paragraph for provenance replay verification.</p>\
                    <p>Second paragraph with enough content to pass extraction.</p>\
                    </article></body></html>";
        let rec = WarcRecord {
            target_uri: "https://example.com/article".into(),
            warc_date: "2026-12-02T14:00:00Z".into(),
            fetched_at_unix_ms: 1764684000000,
            status: 200,
            headers: vec![("Content-Type".into(), "text/html; charset=utf-8".into())],
            body: html.as_bytes().to_vec(),
        };
        append_warc_response(&tmp, &rec).unwrap();

        let replay1 = replay_warc_provenance(&tmp, None).unwrap();
        let replay2 = replay_warc_provenance(&tmp, None).unwrap();
        assert_eq!(replay1, replay2);
        assert_eq!(replay1.len(), 1);
        assert!(!replay1[0].blocks.is_empty());
        assert_eq!(replay1[0].blocks[0].source_url, "https://example.com/article");
        assert_eq!(replay1[0].blocks[0].status, 200);
        assert!(replay1[0].blocks[0].html_byte_offset.is_some());
        assert!(replay1[0].to_footnote_markdown().contains("[^1]: url=https://example.com/article"));
        assert!(replay1[0].to_jsonl().unwrap().contains("\"dom_path\""));

        let _ = std::fs::remove_file(&tmp);
    }
}
