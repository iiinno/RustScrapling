use super::*;
use crate::decode::META_PRESCAN_LIMIT;
use crate::error::classify_wreq_error_chain;

#[cfg(test)]
mod stealth_default_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_header_echo_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        req.len(),
                        req
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}/")
    }

    // The client adds no referer of its own (D-051): upstream's Google
    // referer belongs to the upstream-compatible `Fetcher` (`FetcherConfig`),
    // and sent on every request it had nytimes refuse pages it serves without.
    #[tokio::test]
    async fn default_options_use_upstream_chrome_and_add_no_referer() {
        let defaults = HttpOptions::default();
        assert_eq!(defaults.impersonate.as_deref(), Some("chrome"));
        assert!(defaults.stealthy_headers);

        let url = spawn_header_echo_server().await;
        let client = HttpClient::new(HttpOptions {
            direct: true,
            retries: 0,
            ..HttpOptions::default()
        })
        .unwrap();
        let res = client.get(&url).await.unwrap();
        let echoed = String::from_utf8_lossy(&res.body).to_ascii_lowercase();
        assert!(
            !echoed.contains("referer:"),
            "the client must not add a referer:\n{echoed}"
        );

        let mut custom = HttpRequest::get(&url);
        custom
            .headers
            .insert("Referer".into(), "https://example.org/from".into());
        let res_custom = client.request(custom).await.unwrap();
        let echoed_custom = String::from_utf8_lossy(&res_custom.body).to_ascii_lowercase();
        assert!(
            echoed_custom.contains("referer: https://example.org/from"),
            "explicit referer was overwritten:\n{echoed_custom}"
        );

        let plain = HttpClient::new(HttpOptions {
            direct: true,
            retries: 0,
            stealthy_headers: false,
            ..HttpOptions::default()
        })
        .unwrap();
        let res_plain = plain.get(&url).await.unwrap();
        let echoed_plain = String::from_utf8_lossy(&res_plain.body).to_ascii_lowercase();
        assert!(
            !echoed_plain.contains("referer:"),
            "referer should be omitted when stealthy_headers=false:\n{echoed_plain}"
        );
    }

    #[test]
    fn tls_classification_distinguishes_cert_verification_from_handshake_failures() {
        for cert_case in [
            "error:1000007d:ssl routines:openssl_internal:certificate_verify_failed",
            "tls error: certificate has expired",
            "ssl error: hostname mismatch for localhost",
            "x509: certificate signed by unknown issuer",
            "self-signed certificate in certificate chain",
        ] {
            let (kind, msg) = classify_wreq_error_chain(cert_case, false, false);
            assert_eq!(kind, ErrorKind::Tls, "case={cert_case}");
            let err = HttpError::new(kind, msg);
            assert!(
                err.is_tls_certificate_error(),
                "expected cert verification error for {cert_case}, got {err:?}"
            );
        }

        for handshake_case in [
            "error:10000410:ssl routines:openssl_internal:sslv3_alert_handshake_failure",
            "error:10000438:ssl routines:openssl_internal:tlsv1_alert_internal_error",
            "tls handshake failed: unexpected eof",
            "ssl connection reset by peer during handshake",
        ] {
            let (kind, msg) = classify_wreq_error_chain(handshake_case, false, false);
            assert_eq!(kind, ErrorKind::Tls, "case={handshake_case}");
            let err = HttpError::new(kind, msg);
            assert!(
                !err.is_tls_certificate_error(),
                "expected handshake failure (not cert error) for {handshake_case}, got {err:?}"
            );
        }
    }
}

#[cfg(test)]
mod decode_perf_tests {
    use super::*;
    use std::borrow::Cow;
    use std::hint::black_box;
    use std::time::Instant;

    #[test]
    fn utf8_fast_path_is_zero_copy_for_cow_and_owned() {
        let html = "<!doctype html><html><head><title>高速テスト</title></head><body><p>Hello UTF-8 世界</p></body></html>";
        let bytes = html.as_bytes();
        let headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];

        // Explicit UTF-8 header: Cow::Borrowed pointing directly into `bytes`.
        let (cow_hdr, enc_hdr) = decode_body_cow(&headers, bytes, "https://example.com/");
        assert_eq!(enc_hdr, "UTF-8");
        assert!(matches!(cow_hdr, Cow::Borrowed(_)));
        assert_eq!(cow_hdr.as_ptr(), bytes.as_ptr());
        assert_eq!(cow_hdr.as_ref(), html);

        // Unspecified charset + valid UTF-8: Cow::Borrowed zero-copy.
        let (cow_none, enc_none) = decode_body_cow(&[], bytes, "https://example.com/");
        assert_eq!(enc_none, "UTF-8");
        assert!(matches!(cow_none, Cow::Borrowed(_)));
        assert_eq!(cow_none.as_ptr(), bytes.as_ptr());
        assert_eq!(cow_none.as_ref(), html);

        // UTF-8 BOM: strips BOM and borrows the remainder without copying.
        let mut with_bom = Vec::with_capacity(3 + bytes.len());
        with_bom.extend_from_slice(b"\xEF\xBB\xBF");
        with_bom.extend_from_slice(bytes);
        let (cow_bom, enc_bom) = decode_body_cow(&[], &with_bom, "https://example.com/");
        assert_eq!(enc_bom, "UTF-8");
        assert!(matches!(cow_bom, Cow::Borrowed(_)));
        assert_eq!(cow_bom.as_ptr(), with_bom[3..].as_ptr());
        assert_eq!(cow_bom.as_ref(), html);

        // Owned buffer reuse: pointer stays identical (zero allocation / zero copy).
        let owned_buf = html.as_bytes().to_vec();
        let orig_ptr = owned_buf.as_ptr();
        let (owned_text, enc_owned) =
            decode_body_owned(&headers, owned_buf, "https://example.com/");
        assert_eq!(enc_owned, "UTF-8");
        assert_eq!(owned_text.as_ptr(), orig_ptr);
        assert_eq!(owned_text, html);

        // Explicit label fast path.
        let labeled = decode_with_label_cow("UTF-8", bytes).expect("utf-8 label");
        assert!(matches!(labeled, Cow::Borrowed(_)));
        assert_eq!(labeled.as_ptr(), bytes.as_ptr());
    }

    #[test]
    fn meta_prescan_handles_charsets_and_respects_bound() {
        // Shift_JIS via <meta http-equiv="Content-Type" content="text/html; charset=Shift_JIS">
        let sjis_html = "<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset = Shift_JIS\"></head><body>日本語シフトJIS</body></html>";
        let (sjis_bytes, _, _) = encoding_rs::SHIFT_JIS.encode(sjis_html);
        let (decoded, enc) = decode_body(&[], &sjis_bytes, "https://example.jp/");
        assert_eq!(enc, "Shift_JIS");
        assert_eq!(decoded, sjis_html);

        // EUC-JP after a decoy empty charset="" in an inline script.
        let euc_html = "<html><head><script>var charset='';</script><meta charset='EUC-JP'></head><body>日本語EUC-JP</body></html>";
        let (euc_bytes, _, _) = encoding_rs::EUC_JP.encode(euc_html);
        let (decoded, enc) = decode_body(&[], &euc_bytes, "https://example.jp/");
        assert_eq!(enc, "EUC-JP");
        assert_eq!(decoded, euc_html);

        // GBK via <meta charset="gbk">
        let gbk_html = "<html><head><meta charset=\"gbk\"></head><body>中文编码测试</body></html>";
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode(gbk_html);
        let (decoded, enc) = decode_body(&[], &gbk_bytes, "https://example.cn/");
        assert_eq!(enc, "GBK");
        assert_eq!(decoded, gbk_html);

        // ISO-8859-1 (maps to windows-1252 per WHATWG Encoding Standard).
        let latin1_html =
            "<html><head><meta charset=\"iso-8859-1\"></head><body>Caf\u{00E9}</body></html>";
        let (latin1_bytes, _, _) = encoding_rs::WINDOWS_1252.encode(latin1_html);
        let (decoded, enc) = decode_body(&[], &latin1_bytes, "https://example.fr/");
        assert_eq!(enc, "windows-1252");
        assert_eq!(decoded, latin1_html);

        // A `<meta charset="Shift_JIS">` placed past META_PRESCAN_LIMIT (2048 bytes)
        // must be ignored by the bounded prescan, letting valid UTF-8 take the fast path.
        let mut late_meta = String::with_capacity(META_PRESCAN_LIMIT + 256);
        late_meta.push_str("<html><head><!-- ");
        late_meta.push_str(&"x".repeat(META_PRESCAN_LIMIT + 64));
        late_meta.push_str(" --><meta charset=\"Shift_JIS\"></head><body>UTF-8本文</body></html>");
        let (cow, enc) = decode_body_cow(&[], late_meta.as_bytes(), "https://example.com/");
        assert_eq!(enc, "UTF-8");
        assert!(matches!(cow, Cow::Borrowed(_)));
        assert_eq!(cow.as_ref(), late_meta);
    }

    #[test]
    fn microbench_fast_utf8_vs_non_utf8_charsets_parity() {
        let mut sample = String::with_capacity(64 * 1024);
        sample.push_str("<!doctype html><html><head><title>Bench</title></head><body>");
        while sample.len() < 60 * 1024 {
            sample.push_str(
                "<p>RustScrapling高速デコード検証: 日本語とASCIIの混在テキスト 0123456789.</p>",
            );
        }
        sample.push_str("</body></html>");

        let utf8_bytes = sample.as_bytes();
        let mut utf8_bom_bytes = Vec::with_capacity(3 + utf8_bytes.len());
        utf8_bom_bytes.extend_from_slice(b"\xEF\xBB\xBF");
        utf8_bom_bytes.extend_from_slice(utf8_bytes);

        let (sjis_bytes, _, _) = encoding_rs::SHIFT_JIS.encode(&sample);
        let (euc_bytes, _, _) = encoding_rs::EUC_JP.encode(&sample);

        let utf8_headers = vec![("Content-Type".into(), "text/html; charset=utf-8".into())];
        let sjis_headers = vec![("Content-Type".into(), "text/html; charset=Shift_JIS".into())];
        let euc_headers = vec![("Content-Type".into(), "text/html; charset=EUC-JP".into())];

        // Parity check against reference encoding_rs::Encoding::decode.
        let (ref_utf8, _, _) = encoding_rs::UTF_8.decode(utf8_bytes);
        let (ref_bom, _, _) = encoding_rs::UTF_8.decode(&utf8_bom_bytes);
        let (ref_sjis, _, _) = encoding_rs::SHIFT_JIS.decode(&sjis_bytes);
        let (ref_euc, _, _) = encoding_rs::EUC_JP.decode(&euc_bytes);

        let (fast_utf8, enc) = decode_body_cow(&utf8_headers, utf8_bytes, "https://example.jp/");
        assert_eq!(enc, "UTF-8");
        assert_eq!(fast_utf8.as_ref(), ref_utf8.as_ref());

        let (fast_bom, enc) = decode_body_cow(&[], &utf8_bom_bytes, "https://example.jp/");
        assert_eq!(enc, "UTF-8");
        assert_eq!(fast_bom.as_ref(), ref_bom.as_ref());

        let (dec_sjis, enc) = decode_body_cow(&sjis_headers, &sjis_bytes, "https://example.jp/");
        assert_eq!(enc, "Shift_JIS");
        assert_eq!(dec_sjis.as_ref(), ref_sjis.as_ref());

        let (dec_euc, enc) = decode_body_cow(&euc_headers, &euc_bytes, "https://example.jp/");
        assert_eq!(enc, "EUC-JP");
        assert_eq!(dec_euc.as_ref(), ref_euc.as_ref());

        // Timing harness (kept small so `cargo test` stays fast).
        const ITERS: usize = 200;
        let t0 = Instant::now();
        for _ in 0..ITERS {
            let (out, _) = decode_body_cow(
                black_box(&utf8_headers),
                black_box(utf8_bytes),
                "https://example.jp/",
            );
            black_box(out.len());
        }
        let utf8_fast_elapsed = t0.elapsed();

        let t1 = Instant::now();
        for _ in 0..ITERS {
            let (out, _) = decode_body_cow(
                black_box(&[]),
                black_box(&utf8_bom_bytes),
                "https://example.jp/",
            );
            black_box(out.len());
        }
        let bom_elapsed = t1.elapsed();

        let t2 = Instant::now();
        for _ in 0..ITERS {
            let (out, _) = decode_body_cow(
                black_box(&sjis_headers),
                black_box(&sjis_bytes),
                "https://example.jp/",
            );
            black_box(out.len());
        }
        let sjis_elapsed = t2.elapsed();

        let t3 = Instant::now();
        for _ in 0..ITERS {
            let (out, _) = decode_body_cow(
                black_box(&euc_headers),
                black_box(&euc_bytes),
                "https://example.jp/",
            );
            black_box(out.len());
        }
        let euc_elapsed = t3.elapsed();

        eprintln!(
            "[decode microbench {ITERS}x ~60KiB] utf8_zero_copy={utf8_fast_elapsed:?} utf8_bom={bom_elapsed:?} shift_jis={sjis_elapsed:?} euc_jp={euc_elapsed:?}"
        );
    }
}
