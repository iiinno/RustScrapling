//! Deterministic release-mode microbenchmark for `rustscrapling-http` hot paths:
//! (a) charset detection & body decode on 256 KiB UTF-8 / Shift_JIS / EUC-JP / gzip / brotli payloads,
//! (b) request header construction, coherence validation & markdown sniffing,
//! (c) DoH lookup cache hit and cache miss paths over loopback.

use std::collections::BTreeMap;
use std::hint::black_box;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustscrapling_http::{
    decode_body, decode_body_cow, decode_body_owned, is_usable_llms_txt, validate_header_coherence,
    validate_request_coherence, DestinationResolver, DohResolver, FetcherConfig, HttpClient,
    HttpOptions, HttpRequest,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const PAYLOAD_TARGET_BYTES: usize = 256 * 1024;

fn build_html_payload(target_bytes: usize, meta_tag: &str, filler: &str) -> String {
    let mut out = String::with_capacity(target_bytes + 512);
    out.push_str("<!DOCTYPE html><html><head>");
    out.push_str(meta_tag);
    out.push_str("<title>Benchmark Document</title></head><body>\n");
    while out.len() < target_bytes {
        out.push_str("<p>");
        out.push_str(filler);
        out.push_str("</p>\n");
    }
    out.push_str("</body></html>");
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

/// Deterministic RFC 1952 gzip encoder using stored (uncompressed) DEFLATE blocks.
/// Produces a valid gzip stream without extra crate dependencies.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    // Gzip header: ID1, ID2, CM=8 (deflate), FLG=0, MTIME=0, XFL=0, OS=255
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0xff]);
    let mut offset = 0;
    while offset < data.len() || offset == 0 {
        let end = (offset + 65535).min(data.len());
        let is_final = end == data.len();
        let len = (end - offset) as u16;
        let nlen = !len;
        out.push(u8::from(is_final));
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(&data[offset..end]);
        offset = end;
        if is_final {
            break;
        }
    }
    out.extend_from_slice(&crc32_ieee(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// Deterministic RFC 7932 Brotli encoder using uncompressed meta-blocks.
/// Produces a valid Brotli stream without extra crate dependencies.
fn brotli_uncompressed(data: &[u8]) -> Vec<u8> {
    struct BitWriter {
        buf: Vec<u8>,
        acc: u64,
        bits: u32,
    }
    impl BitWriter {
        fn new(cap: usize) -> Self {
            Self {
                buf: Vec::with_capacity(cap),
                acc: 0,
                bits: 0,
            }
        }
        fn push_bits(&mut self, val: u64, count: u32) {
            self.acc |= (val & ((1u64 << count) - 1)) << self.bits;
            self.bits += count;
            while self.bits >= 8 {
                self.buf.push((self.acc & 0xff) as u8);
                self.acc >>= 8;
                self.bits -= 8;
            }
        }
        fn align_byte(&mut self) {
            if self.bits > 0 {
                self.buf.push((self.acc & 0xff) as u8);
                self.acc = 0;
                self.bits = 0;
            }
        }
        fn finish(mut self) -> Vec<u8> {
            self.align_byte();
            self.buf
        }
    }

    let mut bw = BitWriter::new(data.len() + 32);
    // WBITS = 16 -> single 0 bit
    bw.push_bits(0, 1);
    let mut offset = 0;
    while offset < data.len() {
        let chunk_len = (data.len() - offset).min(65536);
        let mlen_minus_1 = (chunk_len - 1) as u64;
        // ISLAST = 0 (we emit an empty last meta-block at the end)
        bw.push_bits(0, 1);
        // MNIBBLES = 4 (encoded as 0b00) -> 16-bit MLEN - 1
        bw.push_bits(0, 2);
        bw.push_bits(mlen_minus_1, 16);
        // ISUNCOMPRESSED = 1
        bw.push_bits(1, 1);
        bw.align_byte();
        bw.buf.extend_from_slice(&data[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    // Empty last meta-block: ISLAST = 1, ISLASTEMPTY = 1
    bw.push_bits(1, 1);
    bw.push_bits(1, 1);
    bw.finish()
}

async fn spawn_static_server(content_encoding: &'static str, body: Arc<Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Encoding: {content_encoding}\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
            body.len()
        );
        let header_bytes = header.into_bytes();
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let _ = socket.set_nodelay(true);
            let header_bytes = header_bytes.clone();
            let body = Arc::clone(&body);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    if socket.write_all(&header_bytes).await.is_err() {
                        break;
                    }
                    if socket.write_all(&body).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    format!("http://{addr}/page")
}

async fn spawn_doh_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let _ = socket.set_nodelay(true);
            tokio::spawn(async move {
                let mut req_buf = Vec::with_capacity(512);
                let mut tmp = [0u8; 2048];
                loop {
                    req_buf.clear();
                    let body_offset = loop {
                        let n = socket.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        req_buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&req_buf[..pos]);
                            let cl = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if req_buf.len() >= pos + 4 + cl {
                                break pos + 4;
                            }
                        }
                    };
                    let query = &req_buf[body_offset..];
                    // Determine QTYPE from question section.
                    let mut p = 12;
                    while p < query.len() && query[p] != 0 {
                        p += 1 + query[p] as usize;
                    }
                    let qtype = if p + 2 < query.len() {
                        u16::from_be_bytes([query[p + 1], query[p + 2]])
                    } else {
                        1
                    };
                    let has_answer = qtype == 1;
                    let mut dns = Vec::with_capacity(query.len() + 16);
                    dns.extend_from_slice(&query[..2]);
                    dns.extend_from_slice(&[0x81, 0x80]);
                    dns.extend_from_slice(&1u16.to_be_bytes());
                    dns.extend_from_slice(&(u16::from(has_answer)).to_be_bytes());
                    dns.extend_from_slice(&0u16.to_be_bytes());
                    dns.extend_from_slice(&0u16.to_be_bytes());
                    dns.extend_from_slice(&query[12..]);
                    if has_answer {
                        // Pointer to offset 12, A, IN, TTL=60, 93.184.216.34
                        dns.extend_from_slice(&[
                            0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 93, 184, 216, 34,
                        ]);
                    }
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/dns-message\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
                        dns.len()
                    );
                    if socket.write_all(head.as_bytes()).await.is_err() {
                        break;
                    }
                    if socket.write_all(&dns).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    format!("http://{addr}/dns-query")
}

fn bench_sync<F: FnMut()>(name: &str, iters: u32, mut f: F) {
    // Warmup
    for _ in 0..iters.clamp(1, 20) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let per_iter_us = elapsed.as_secs_f64() * 1_000_000.0 / f64::from(iters);
    println!(
        "{name:<40} {iters:>6} iters | {per_iter_us:>10.2} us/iter | total {:>8.2} ms",
        elapsed.as_secs_f64() * 1000.0
    );
}

#[tokio::main]
async fn main() {
    println!("=== rustscrapling-http hotpath benchmark (256 KiB payloads) ===");

    // --- (a) Charset detection & body decode ---
    let utf8_html = build_html_payload(
        PAYLOAD_TARGET_BYTES,
        "",
        "RustScrapling HTTP transport benchmark with UTF-8 Japanese text: 日本語のベンチマーク文字列。",
    );
    let utf8_bytes = utf8_html.as_bytes().to_vec();
    let mut utf8_bom_bytes = Vec::with_capacity(utf8_bytes.len() + 3);
    utf8_bom_bytes.extend_from_slice(b"\xEF\xBB\xBF");
    utf8_bom_bytes.extend_from_slice(&utf8_bytes);

    let sjis_html = build_html_payload(
        PAYLOAD_TARGET_BYTES,
        "",
        "日本語のシフトジス本文データ。文字コードの判定とデコード性能を測定します。",
    );
    let (sjis_cow, _, _) = encoding_rs::SHIFT_JIS.encode(&sjis_html);
    let sjis_bytes = sjis_cow.into_owned();

    let euc_meta_html = build_html_payload(
        PAYLOAD_TARGET_BYTES,
        "<meta charset=\"EUC-JP\">",
        "日本語のEUC-JP本文データ。メタタグからの文字コード判定とデコード性能を測定します。",
    );
    let (euc_meta_cow, _, _) = encoding_rs::EUC_JP.encode(&euc_meta_html);
    let euc_meta_bytes = euc_meta_cow.into_owned();

    let euc_sniff_html = build_html_payload(
        PAYLOAD_TARGET_BYTES,
        "",
        "日本語のEUC-JP本文データ。宣言なしの統計的推定とデコード性能を測定します。",
    );
    let (euc_sniff_cow, _, _) = encoding_rs::EUC_JP.encode(&euc_sniff_html);
    let euc_sniff_bytes = euc_sniff_cow.into_owned();

    let empty_headers: Vec<(String, String)> = Vec::new();
    let sjis_headers = vec![(
        "content-type".to_owned(),
        "text/html; charset=Shift_JIS".to_owned(),
    )];
    let utf8_headers = vec![(
        "content-type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    )];
    let jp_url = "https://example.co.jp/article";

    bench_sync("decode_body_cow_utf8_256kb", 500, || {
        let (txt, enc) = decode_body_cow(black_box(&empty_headers), black_box(&utf8_bytes), jp_url);
        black_box((txt.len(), enc));
    });

    bench_sync("decode_body_owned_utf8_256kb", 500, || {
        let owned = utf8_bytes.clone();
        let (txt, enc) = decode_body_owned(black_box(&empty_headers), black_box(owned), jp_url);
        black_box((txt.len(), enc));
    });

    bench_sync("decode_body_owned_utf8_bom_256kb", 500, || {
        let owned = utf8_bom_bytes.clone();
        let (txt, enc) = decode_body_owned(black_box(&utf8_headers), black_box(owned), jp_url);
        black_box((txt.len(), enc));
    });

    bench_sync("decode_body_shift_jis_header_256kb", 200, || {
        let (txt, enc) = decode_body(black_box(&sjis_headers), black_box(&sjis_bytes), jp_url);
        black_box((txt.len(), enc));
    });

    bench_sync("decode_body_shift_jis_sniff_256kb", 200, || {
        let (txt, enc) = decode_body(black_box(&empty_headers), black_box(&sjis_bytes), jp_url);
        black_box((txt.len(), enc));
    });

    bench_sync("decode_body_euc_jp_meta_256kb", 200, || {
        let (txt, enc) = decode_body(
            black_box(&empty_headers),
            black_box(&euc_meta_bytes),
            jp_url,
        );
        black_box((txt.len(), enc));
    });

    bench_sync("decode_body_euc_jp_sniff_256kb", 200, || {
        let (txt, enc) = decode_body(
            black_box(&empty_headers),
            black_box(&euc_sniff_bytes),
            jp_url,
        );
        black_box((txt.len(), enc));
    });

    // Gzip & Brotli 256 KiB end-to-end transport + decode
    let gzip_payload = Arc::new(gzip_stored(&utf8_bytes));
    let br_payload = Arc::new(brotli_uncompressed(&utf8_bytes));
    let gzip_url = spawn_static_server("gzip", gzip_payload).await;
    let br_url = spawn_static_server("br", br_payload).await;

    let client = HttpClient::new(HttpOptions {
        direct: true,
        impersonate: None,
        retries: 0,
        ip_family_failover: false,
        ..HttpOptions::default()
    })
    .unwrap();

    for (label, url) in [
        ("http_fetch_gzip_256kb", gzip_url.as_str()),
        ("http_fetch_brotli_256kb", br_url.as_str()),
    ] {
        let iters = 100u32;
        for _ in 0..5 {
            let resp = client.get(url).await.unwrap();
            let (txt, _) = decode_body_owned(&resp.headers, resp.body, &resp.final_url);
            assert_eq!(txt.len(), utf8_html.len());
        }
        let start = Instant::now();
        for _ in 0..iters {
            let resp = client.get(url).await.unwrap();
            let (txt, enc) = decode_body_owned(&resp.headers, resp.body, &resp.final_url);
            black_box((txt.len(), enc));
        }
        let elapsed = start.elapsed();
        let per_iter_us = elapsed.as_secs_f64() * 1_000_000.0 / f64::from(iters);
        println!(
            "{label:<40} {iters:>6} iters | {per_iter_us:>10.2} us/iter | total {:>8.2} ms",
            elapsed.as_secs_f64() * 1000.0
        );
    }

    // --- (b) Request header construction, coherence & markdown ---
    let mut cfg = FetcherConfig::default();
    cfg.headers
        .insert("Accept".into(), "text/html,application/xhtml+xml".into());
    cfg.headers.insert(
        "Accept-Language".into(),
        "ja-JP,ja;q=0.9,en-US;q=0.8".into(),
    );
    cfg.headers.insert("User-Agent".into(), "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36".into());
    cfg.headers.insert(
        "Sec-CH-UA".into(),
        "\"Chromium\";v=\"149\", \"Not:A-Brand\";v=\"24\", \"Google Chrome\";v=\"149\"".into(),
    );
    cfg.headers
        .insert("Sec-CH-UA-Platform".into(), "\"Windows\"".into());
    cfg.headers.insert("Sec-CH-UA-Mobile".into(), "?0".into());

    let mut req_headers = BTreeMap::new();
    req_headers.insert("x-trace-id".into(), "abc-12345".into());
    req_headers.insert("accept-language".into(), "en-US,en;q=0.9".into());

    bench_sync("fetcher_headers_for", 50_000, || {
        let merged = cfg.headers_for(black_box(&req_headers));
        black_box(merged.len());
    });

    let coherence_pairs: Vec<(String, String)> = cfg
        .headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    bench_sync("validate_header_coherence", 50_000, || {
        let r = validate_header_coherence(black_box(&coherence_pairs), Some("ja-JP"), Some(false));
        black_box(r.ok);
    });

    let mut sample_req = HttpRequest::get("https://example.com/path");
    sample_req.headers = cfg.headers.clone();
    bench_sync("validate_request_coherence", 50_000, || {
        let r = validate_request_coherence(black_box(&sample_req), Some("ja-JP"), Some(false));
        black_box(r.ok);
    });

    let md_headers = vec![("content-type".into(), "text/plain; charset=utf-8".into())];
    let md_256kb = format!("# Heading\n\n{}", "Markdown content line.\n".repeat(12_000));
    bench_sync("is_usable_llms_txt_256kb", 2_000, || {
        let ok = is_usable_llms_txt(200, black_box(&md_headers), black_box(md_256kb.as_bytes()));
        black_box(ok);
    });

    // --- (c) DoH lookup cache hit/miss path ---
    let doh_endpoint = spawn_doh_server().await;
    let doh = DohResolver::with_timeouts(
        &doh_endpoint,
        Duration::from_secs(5),
        Duration::from_secs(5),
    )
    .unwrap();

    // Prime warm entry
    let warm = doh.resolve("warm.example.test", 443).await.unwrap();
    assert!(!warm.is_empty());

    let hit_iters = 20_000u32;
    let start = Instant::now();
    for _ in 0..hit_iters {
        let addrs = doh
            .resolve(black_box("warm.example.test"), 443)
            .await
            .unwrap();
        black_box(addrs.len());
    }
    let elapsed = start.elapsed();
    println!(
        "{:<40} {:>6} iters | {:>10.2} us/iter | total {:>8.2} ms",
        "doh_resolve_cache_hit",
        hit_iters,
        elapsed.as_secs_f64() * 1_000_000.0 / f64::from(hit_iters),
        elapsed.as_secs_f64() * 1000.0
    );

    let miss_iters = 200u32;
    let start = Instant::now();
    for i in 0..miss_iters {
        let host = format!("miss-{i}.example.test");
        let addrs = doh.resolve(&host, 443).await.unwrap();
        black_box(addrs.len());
    }
    let elapsed = start.elapsed();
    println!(
        "{:<40} {:>6} iters | {:>10.2} us/iter | total {:>8.2} ms",
        "doh_resolve_cache_miss",
        miss_iters,
        elapsed.as_secs_f64() * 1_000_000.0 / f64::from(miss_iters),
        elapsed.as_secs_f64() * 1000.0
    );
}
