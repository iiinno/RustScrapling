use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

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
            let deadline = Instant::now() + Duration::from_secs(20);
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

fn en_pdf() -> Vec<u8> {
    build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>"
                    .to_vec(),
            ),
            (
                4,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ),
            (
                5,
                stream_obj("", b"BT /F1 12 Tf 72 720 Td (CLI PDF Extraction OK) Tj ET"),
            ),
            (6, b"<< /Title (CLI PDF) /Author (Tester) >>".to_vec()),
        ],
        "/Root 1 0 R /Info 6 0 R",
    )
}

fn jp_pdf() -> Vec<u8> {
    let cmap = b"\
begincmap
1 begincodespacerange
<0001> <00FF>
endcodespacerange
3 beginbfchar
<0001> <65E5>
<0002> <672C>
<0003> <8A9E>
endbfchar
endcmap
";
    let info = format!(
        "<< /Title <{}> /Author <{}> >>",
        utf16be_hex("日本語タイトル"),
        utf16be_hex("著者名")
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
                stream_obj("", b"BT /F1 12 Tf 72 720 Td <000100020003> Tj ET"),
            ),
            (7, info),
        ],
        "/Root 1 0 R /Info 7 0 R",
    )
}

fn encrypted_pdf() -> Vec<u8> {
    build_pdf(
        &[
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (3, b"<< /Type /Page /Parent 2 0 R >>".to_vec()),
            (
                4,
                b"<< /Filter /Standard /V 2 /R 3 /O <AAAA> /U <BBBB> /P -4 >>".to_vec(),
            ),
        ],
        "/Root 1 0 R /Encrypt 4 0 R",
    )
}

fn image_only_pdf() -> Vec<u8> {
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
                    &[0, 255, 0],
                ),
            ),
            (5, stream_obj("", b"q 50 0 0 50 0 0 cm /Im0 Do Q")),
        ],
        "/Root 1 0 R",
    )
}

fn run_cli(args: &[&str], state_file: &PathBuf) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rustscrapling"))
        .args(args)
        .env("RUSTSCRAPLING_DAEMON_STATE", state_file)
        .output()
        .expect("run rustscrapling cli")
}

#[test]
fn cli_handles_pdf_and_non_text_binary_with_out_preservation() {
    let png_bytes = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0xDE, 0xAD, 0xBE, 0xEF,
    ];
    let zip_bytes = vec![
        b'P', b'K', 0x03, 0x04, 0x14, 0x00, 0x00, 0x00, 0x08, 0x00, 0xCA, 0xFE, 0xBA, 0xBE,
    ];
    let server = FixtureServer::start(vec![
        ("/en.pdf", "application/pdf", en_pdf()),
        ("/jp.pdf", "application/pdf", jp_pdf()),
        ("/encrypted.pdf", "application/pdf", encrypted_pdf()),
        ("/image-only.pdf", "application/pdf", image_only_pdf()),
        ("/sample.png", "image/png", png_bytes.clone()),
        ("/archive.zip", "application/zip", zip_bytes.clone()),
    ]);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rustscrapling-issue125-{nanos}"));
    std::fs::create_dir_all(&dir).unwrap();
    let state = dir.join("daemon.json");

    // 1. EN PDF
    let en_out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &format!("{}/en.pdf", server.base),
            "--direct",
        ],
        &state,
    );
    assert!(
        en_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&en_out.stderr)
    );
    let en_json: Value = serde_json::from_slice(&en_out.stdout).unwrap();
    assert_eq!(en_json["metadata"]["title"], "CLI PDF");
    assert_eq!(en_json["metadata"]["author"], "Tester");
    assert_eq!(en_json["metadata"]["page_count"], 1);
    assert!(en_json["content"]["text"]
        .as_str()
        .unwrap()
        .contains("CLI PDF Extraction OK"));

    // 2. JP PDF
    let jp_out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &format!("{}/jp.pdf", server.base),
            "--direct",
        ],
        &state,
    );
    assert!(
        jp_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&jp_out.stderr)
    );
    let jp_json: Value = serde_json::from_slice(&jp_out.stdout).unwrap();
    assert_eq!(jp_json["metadata"]["title"], "日本語タイトル");
    assert_eq!(jp_json["metadata"]["author"], "著者名");
    assert!(jp_json["content"]["text"]
        .as_str()
        .unwrap()
        .contains("日本語"));

    // 3. Encrypted PDF -> typed error
    let enc_out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &format!("{}/encrypted.pdf", server.base),
            "--direct",
        ],
        &state,
    );
    assert!(!enc_out.status.success());
    let enc_err: Value = serde_json::from_slice(&enc_out.stderr).unwrap();
    assert_eq!(enc_err["error"]["kind"], "pdf_encrypted");
    assert!(!enc_err["error"]["hint"].as_str().unwrap_or("").is_empty());

    // 4. Image-only PDF -> typed error
    let img_pdf_out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &format!("{}/image-only.pdf", server.base),
            "--direct",
        ],
        &state,
    );
    assert!(!img_pdf_out.status.success());
    let img_err: Value = serde_json::from_slice(&img_pdf_out.stderr).unwrap();
    assert_eq!(img_err["error"]["kind"], "pdf_image_only");
    assert!(!img_err["error"]["hint"].as_str().unwrap_or("").is_empty());

    // 5. PNG without --out -> empty content + content_type & bytes metadata
    let png_out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &format!("{}/sample.png", server.base),
            "--direct",
        ],
        &state,
    );
    assert!(
        png_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&png_out.stderr)
    );
    let png_json: Value = serde_json::from_slice(&png_out.stdout).unwrap();
    assert_eq!(png_json["content"]["text"], "");
    assert_eq!(png_json["content"]["markdown"], "");
    assert_eq!(png_json["content"]["html"], "");
    assert_eq!(png_json["metadata"]["content_type"], "image/png");
    assert_eq!(png_json["metadata"]["bytes"], png_bytes.len());

    // 6. PNG with --out -> raw bytes preserved exactly
    let saved_png = dir.join("saved.png");
    let png_saved_out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &format!("{}/sample.png", server.base),
            "--direct",
            "--out",
            saved_png.to_str().unwrap(),
        ],
        &state,
    );
    assert!(
        png_saved_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&png_saved_out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&png_saved_out.stdout).unwrap();
    assert_eq!(receipt["content_type"], "image/png");
    assert_eq!(receipt["bytes"], png_bytes.len());
    assert_eq!(std::fs::read(&saved_png).unwrap(), png_bytes);

    // 7. ZIP with --out -> raw bytes preserved exactly
    let saved_zip = dir.join("saved.zip");
    let zip_saved_out = run_cli(
        &[
            "auto",
            "--tier",
            "http",
            &format!("{}/archive.zip", server.base),
            "--direct",
            "--out",
            saved_zip.to_str().unwrap(),
        ],
        &state,
    );
    assert!(
        zip_saved_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&zip_saved_out.stderr)
    );
    let zip_receipt: Value = serde_json::from_slice(&zip_saved_out.stdout).unwrap();
    assert_eq!(zip_receipt["content_type"], "application/zip");
    assert_eq!(zip_receipt["bytes"], zip_bytes.len());
    assert_eq!(std::fs::read(&saved_zip).unwrap(), zip_bytes);

    let _ = std::fs::remove_dir_all(&dir);
}
