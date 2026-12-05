use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rustscrapling_fetch::{ContentInput, FetchErrorKind};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};

struct FixtureServer {
    base: String,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl FixtureServer {
    fn start(routes: Vec<(&'static str, &'static str, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(15);
            while !stopping.load(Ordering::SeqCst) && Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        let _ = socket.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));
                        let mut req = Vec::new();
                        let mut buf = [0u8; 1024];
                        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                            let n = match socket.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => n,
                            };
                            req.extend_from_slice(&buf[..n]);
                        }
                        let first_line = String::from_utf8_lossy(&req)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .to_owned();
                        let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                        let (status, ct, body) = routes
                            .iter()
                            .find(|(p, _, _)| *p == path)
                            .map(|(_, ct, body)| ("200 OK", *ct, body.as_slice()))
                            .unwrap_or(("404 Not Found", "text/plain", b"not found"));
                        let mut resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        resp.extend_from_slice(body);
                        let _ = socket.write_all(&resp);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(err) => panic!("fixture accept error: {err}"),
                }
            }
        });
        Self {
            base,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn build_pdf(objects: &[(u32, Vec<u8>)], trailer_entries: &str) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = BTreeMap::new();
    for (id, body) in objects {
        offsets.insert(*id, out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let max_id = objects.iter().map(|(id, _)| *id).max().unwrap_or(0);
    let xref_pos = out.len();
    out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", max_id + 1).as_bytes());
    for id in 1..=max_id {
        let off = offsets.get(&id).copied().unwrap_or(0);
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} {trailer_entries} >>\nstartxref\n{xref_pos}\n%%EOF\n",
            max_id + 1
        )
        .as_bytes(),
    );
    out
}

fn stream_obj(dict_extra: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< /Length {} {dict_extra} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

fn utf16be_hex(s: &str) -> String {
    let mut hex = String::from("FEFF");
    for unit in s.encode_utf16() {
        hex.push_str(&format!("{unit:04X}"));
    }
    hex
}

fn sample_en_pdf() -> Vec<u8> {
    build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>"
                    .to_vec(),
            ),
            (
                4,
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>"
                    .to_vec(),
            ),
            (
                5,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ),
            (
                6,
                stream_obj("", b"BT /F1 12 Tf 72 720 Td (Hello English PDF) Tj ET"),
            ),
            (
                7,
                stream_obj("", b"BT /F1 12 Tf 72 720 Td (Second Page Content) Tj ET"),
            ),
            (
                8,
                b"<< /Title (English Guide) /Author (Alice Smith) >>".to_vec(),
            ),
        ],
        "/Root 1 0 R /Info 8 0 R",
    )
}

fn sample_jp_pdf() -> Vec<u8> {
    let cmap = b"\
begincmap
1 begincodespacerange
<0001> <00FF>
endcodespacerange
4 beginbfchar
<0001> <6771>
<0002> <4EAC>
<0003> <7279>
<0004> <8A31>
endbfchar
endcmap
";
    let info = format!(
        "<< /Title <{}> /Author <{}> >>",
        utf16be_hex("日本語仕様書"),
        utf16be_hex("佐藤花子")
    )
    .into_bytes();
    build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >>"
                    .to_vec(),
            ),
            (
                4,
                b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 5 0 R >>".to_vec(),
            ),
            (5, stream_obj("", cmap)),
            (
                6,
                stream_obj("", b"BT /F1 12 Tf 72 720 Td <0001000200030004> Tj ET"),
            ),
            (7, info),
        ],
        "/Root 1 0 R /Info 7 0 R",
    )
}

fn sample_encrypted_pdf() -> Vec<u8> {
    build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R >>".to_vec()),
            (
                4,
                b"<< /Filter /Standard /V 2 /R 3 /O <1122> /U <3344> /P -4 >>".to_vec(),
            ),
        ],
        "/Root 1 0 R /Encrypt 4 0 R",
    )
}

fn sample_image_only_pdf() -> Vec<u8> {
    build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im0 4 0 R >> >> /Contents 5 0 R >>"
                    .to_vec(),
            ),
            (
                4,
                stream_obj(
                    "/Type /XObject /Subtype /Image /Width 1 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceRGB",
                    &[0xFF, 0x00, 0x00],
                ),
            ),
            (5, stream_obj("", b"q 100 0 0 100 0 0 cm /Im0 Do Q")),
        ],
        "/Root 1 0 R",
    )
}

fn client() -> HttpClient {
    HttpClient::new(HttpOptions {
        direct: true,
        retries: 0,
        timeout: Duration::from_secs(3),
        ..Default::default()
    })
    .unwrap()
}

#[tokio::test]
async fn localhost_pdf_and_binary_extraction_contracts() {
    let png_bytes = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0xFF, 0xFE, 0xFD,
    ];
    let zip_bytes = vec![
        b'P', b'K', 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0xDE, 0xAD, 0xBE, 0xEF,
    ];
    let server = FixtureServer::start(vec![
        ("/en.pdf", "application/pdf", sample_en_pdf()),
        ("/magic.bin", "application/octet-stream", sample_en_pdf()),
        ("/jp.pdf", "application/pdf", sample_jp_pdf()),
        ("/encrypted.pdf", "application/pdf", sample_encrypted_pdf()),
        (
            "/image-only.pdf",
            "application/pdf",
            sample_image_only_pdf(),
        ),
        ("/sample.png", "image/png", png_bytes.clone()),
        ("/archive.zip", "application/zip", zip_bytes.clone()),
    ]);
    let http = client();

    // 1. EN PDF via Content-Type: application/pdf
    let en_resp = http
        .request(HttpRequest::get(format!("{}/en.pdf", server.base)))
        .await
        .unwrap();
    let en = ContentInput::from(&en_resp).extract(None).unwrap();
    assert!(en.binary.is_none());
    let page = en.extracted.expect("PDF must produce ExtractedPage");
    assert_eq!(page.metadata.title.as_deref(), Some("English Guide"));
    assert_eq!(page.metadata.author.as_deref(), Some("Alice Smith"));
    assert_eq!(page.metadata.page_count, Some(2));
    assert!(page.text.contains("Hello English PDF"));
    assert!(page.text.contains("Second Page Content"));

    // 2. PDF detected by %PDF- magic header even with application/octet-stream
    let magic_resp = http
        .request(HttpRequest::get(format!("{}/magic.bin", server.base)))
        .await
        .unwrap();
    let magic = ContentInput::from(&magic_resp).extract(None).unwrap();
    assert!(magic.binary.is_none());
    assert!(magic.source.contains("Hello English PDF"));

    // 3. JP PDF with UTF-16BE metadata & ToUnicode CMap
    let jp_resp = http
        .request(HttpRequest::get(format!("{}/jp.pdf", server.base)))
        .await
        .unwrap();
    let jp = ContentInput::from(&jp_resp).extract(None).unwrap();
    let jp_page = jp.extracted.expect("JP PDF must produce ExtractedPage");
    assert_eq!(jp_page.metadata.title.as_deref(), Some("日本語仕様書"));
    assert_eq!(jp_page.metadata.author.as_deref(), Some("佐藤花子"));
    assert_eq!(jp_page.metadata.page_count, Some(1));
    assert!(jp_page.text.contains("東京特許"), "got: {}", jp_page.text);

    // 4. Encrypted PDF -> typed FetchErrorKind::PdfEncrypted
    let enc_resp = http
        .request(HttpRequest::get(format!("{}/encrypted.pdf", server.base)))
        .await
        .unwrap();
    let enc_err = ContentInput::from(&enc_resp).extract(None).unwrap_err();
    assert_eq!(enc_err.kind, FetchErrorKind::PdfEncrypted);
    assert!(!enc_err.hint.is_empty());

    // 5. Image-only PDF -> typed FetchErrorKind::PdfImageOnly
    let img_pdf_resp = http
        .request(HttpRequest::get(format!("{}/image-only.pdf", server.base)))
        .await
        .unwrap();
    let img_err = ContentInput::from(&img_pdf_resp).extract(None).unwrap_err();
    assert_eq!(img_err.kind, FetchErrorKind::PdfImageOnly);
    assert!(!img_err.hint.is_empty());

    // 6. PNG binary -> empty text + content_type & bytes metadata (no garbled output)
    let png_resp = http
        .request(HttpRequest::get(format!("{}/sample.png", server.base)))
        .await
        .unwrap();
    let png = ContentInput::from(&png_resp).extract(None).unwrap();
    assert!(png.source.is_empty());
    assert!(png.extracted.is_none());
    let png_info = png.binary.expect("PNG must produce BinaryInfo");
    assert_eq!(png_info.content_type, "image/png");
    assert_eq!(png_info.bytes, png_bytes.len());

    // 7. ZIP binary -> empty text + content_type & bytes metadata
    let zip_resp = http
        .request(HttpRequest::get(format!("{}/archive.zip", server.base)))
        .await
        .unwrap();
    let zip = ContentInput::from(&zip_resp).extract(None).unwrap();
    assert!(zip.source.is_empty());
    assert!(zip.extracted.is_none());
    let zip_info = zip.binary.expect("ZIP must produce BinaryInfo");
    assert_eq!(zip_info.content_type, "application/zip");
    assert_eq!(zip_info.bytes, zip_bytes.len());
}
