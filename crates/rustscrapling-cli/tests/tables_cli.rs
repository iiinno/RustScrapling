//! Integration tests for structured table extraction (`--tables`) across
//! HTML (`<table>` with colspan/rowspan/multi-row headers/nested tables, `<dl>`,
//! key-value lists) and multi-page PDFs with JSON / CSV / Markdown output (#289).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

use serde_json::Value;

fn spawn_one_shot_server(content_type: &'static str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        }
    });
    format!("http://{addr}/doc")
}

fn build_minimal_pdf(page_streams: &[&[u8]]) -> Vec<u8> {
    let mut objects: Vec<(u32, Vec<u8>)> = Vec::new();
    let page_count = page_streams.len();
    // 1: Catalog, 2: Pages, 3: Font
    let mut kids = Vec::new();
    let mut next_id = 4u32;
    let mut page_objs = Vec::new();
    for stream in page_streams {
        let page_id = next_id;
        let content_id = next_id + 1;
        next_id += 2;
        kids.push(format!("{page_id} 0 R"));
        page_objs.push((
            page_id,
            format!(
                "<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 3 0 R >> >> /Contents {content_id} 0 R >>"
            )
            .into_bytes(),
        ));
        let mut s = format!("<< /Length {} >>\nstream\n", stream.len()).into_bytes();
        s.extend_from_slice(stream);
        s.extend_from_slice(b"\nendstream");
        page_objs.push((content_id, s));
    }

    objects.push((1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()));
    objects.push((
        2,
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            page_count
        )
        .into_bytes(),
    ));
    objects.push((
        3,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
    ));
    objects.extend(page_objs);

    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = BTreeMap::new();
    for (id, body) in &objects {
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
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
            max_id + 1
        )
        .as_bytes(),
    );
    out
}

#[test]
fn html_tables_json_csv_markdown_and_japanese_types() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let html = r#"<!doctype html>
<html>
<head><title>IR 決算ハイライト</title></head>
<body>
<main>
  <h1>IR 決算ハイライト</h1>
  <h2>業績推移</h2>
  <table>
    <caption>連結業績サマリー</caption>
    <thead>
      <tr>
        <th rowspan="2">決算期</th>
        <th colspan="2">業績（百万円）</th>
        <th rowspan="2">従業員数</th>
        <th rowspan="2">開示日</th>
        <th rowspan="2">監査済</th>
      </tr>
      <tr>
        <th>売上高</th>
        <th>前年比</th>
      </tr>
    </thead>
    <tbody>
      <tr>
        <td>2024年度</td>
        <td>１２，５００百万円</td>
        <td>＋１２．５％</td>
        <td>１，２００</td>
        <td>令和6年5月15日</td>
        <td>○</td>
      </tr>
      <tr>
        <td>2025年度</td>
        <td>１４，０００百万円</td>
        <td>＋１２．０％</td>
        <td>１，３５０</td>
        <td>令和7年5月14日</td>
        <td>有</td>
      </tr>
    </tbody>
  </table>
  <h2>会社概要</h2>
  <dl>
    <dt>社名</dt><dd>株式会社テスト</dd>
    <dt>設立</dt><dd>平成20年4月1日</dd>
  </dl>
</main>
</body>
</html>"#;

    // 1. JSON output via `auto <url> --tables --json --direct`
    let url_json = spawn_one_shot_server("text/html; charset=utf-8", html.as_bytes().to_vec());
    let out = Command::new(bin)
        .args(["auto", &url_json, "--tables", "--json", "--direct"])
        .output()
        .expect("run auto --tables --json");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["table_count"], 2);
    assert_eq!(doc["total_rows"], 4);
    let tables = doc["tables"].as_array().expect("tables array");
    assert_eq!(tables[0]["kind"], "html_table");
    assert_eq!(tables[0]["heading"], "業績推移");
    assert_eq!(tables[0]["caption"], "連結業績サマリー");
    assert_eq!(
        tables[0]["headers"],
        serde_json::json!([
            "決算期",
            "業績（百万円） / 売上高",
            "業績（百万円） / 前年比",
            "従業員数",
            "開示日",
            "監査済"
        ])
    );
    assert_eq!(tables[0]["columns"][1]["inferred_type"], "currency");
    assert_eq!(tables[0]["columns"][1]["unit"], "百万円");
    assert_eq!(tables[0]["columns"][2]["inferred_type"], "percent");
    assert_eq!(tables[0]["columns"][3]["inferred_type"], "integer");
    assert_eq!(tables[0]["columns"][4]["inferred_type"], "date");
    assert_eq!(tables[0]["columns"][5]["inferred_type"], "boolean");
    assert_eq!(tables[0]["records"][0]["従業員数"], 1200);
    assert_eq!(tables[0]["records"][0]["監査済"], true);
    assert_eq!(tables[1]["kind"], "definition_list");
    assert_eq!(tables[1]["heading"], "会社概要");

    // 2. CSV output via `auto <url> --tables --csv --direct`
    let url_csv = spawn_one_shot_server("text/html; charset=utf-8", html.as_bytes().to_vec());
    let out_csv = Command::new(bin)
        .args(["auto", &url_csv, "--tables", "--csv", "--direct"])
        .output()
        .expect("run auto --tables --csv");
    assert!(
        out_csv.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_csv.stderr)
    );
    let csv = String::from_utf8_lossy(&out_csv.stdout);
    assert!(
        csv.contains(
            "決算期,業績（百万円） / 売上高,業績（百万円） / 前年比,従業員数,開示日,監査済"
        ),
        "csv={csv}"
    );
    assert!(csv.contains("令和6年5月15日"), "csv={csv}");
    assert!(csv.contains("key,value\n社名,株式会社テスト"), "csv={csv}");

    // 3. Markdown Table output via `auto <url> --tables --md --direct`
    let url_md = spawn_one_shot_server("text/html; charset=utf-8", html.as_bytes().to_vec());
    let out_md = Command::new(bin)
        .args(["auto", &url_md, "--tables", "--md", "--direct"])
        .output()
        .expect("run auto --tables --md");
    assert!(
        out_md.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_md.stderr)
    );
    let md = String::from_utf8_lossy(&out_md.stdout);
    assert!(md.contains("### Table 1: 連結業績サマリー"), "md={md}");
    assert!(
        md.contains("| 決算期 | 業績（百万円） / 売上高 |"),
        "md={md}"
    );
    assert!(md.contains("### Table 2: 会社概要"), "md={md}");
}

#[test]
fn pdf_tables_multipage_repeating_header_via_local_file_and_http() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let page1 = b"BT /F1 12 Tf \
        1 0 0 1 72 760 Tm (Quarterly Financial Report) Tj \
        1 0 0 1 72 720 Tm (Quarter) Tj \
        1 0 0 1 200 720 Tm (Revenue) Tj \
        1 0 0 1 320 720 Tm (Margin) Tj \
        1 0 0 1 72 700 Tm (2025-Q1) Tj \
        1 0 0 1 200 700 Tm ($1,200) Tj \
        1 0 0 1 320 700 Tm (18.5%) Tj \
        1 0 0 1 72 680 Tm (2025-Q2) Tj \
        1 0 0 1 200 680 Tm ($1,350) Tj \
        1 0 0 1 320 680 Tm (19.2%) Tj \
        ET";
    let page2 = b"BT /F1 12 Tf \
        1 0 0 1 72 720 Tm (Quarter) Tj \
        1 0 0 1 200 720 Tm (Revenue) Tj \
        1 0 0 1 320 720 Tm (Margin) Tj \
        1 0 0 1 72 700 Tm (2025-Q3) Tj \
        1 0 0 1 200 700 Tm ($1,500) Tj \
        1 0 0 1 320 700 Tm (20.0%) Tj \
        ET";
    let pdf_bytes = build_minimal_pdf(&[page1, page2]);

    // 1. Local PDF via `md <file> --tables --json`
    let dir = std::env::temp_dir().join(format!("rscr-tables-pdf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pdf_path = dir.join("quarterly.pdf");
    std::fs::write(&pdf_path, &pdf_bytes).unwrap();

    let out_local = Command::new(bin)
        .args(["auto", pdf_path.to_str().unwrap(), "--tables", "--json"])
        .output()
        .expect("run md pdf --tables --json");
    assert!(
        out_local.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_local.stderr)
    );
    let doc: Value = serde_json::from_slice(&out_local.stdout).expect("valid PDF tables JSON");
    assert_eq!(doc["table_count"], 1);
    assert_eq!(doc["total_rows"], 3);
    let t = &doc["tables"][0];
    assert_eq!(t["kind"], "pdf_table");
    assert_eq!(t["heading"], "Quarterly Financial Report");
    assert_eq!(t["page"], 1);
    assert_eq!(t["page_end"], 2);
    assert_eq!(
        t["headers"],
        serde_json::json!(["Quarter", "Revenue", "Margin"])
    );
    assert_eq!(t["columns"][1]["inferred_type"], "currency");
    assert_eq!(t["columns"][2]["inferred_type"], "percent");

    // 2. HTTP PDF via `auto <url> --tables --csv --direct`
    let url_pdf = spawn_one_shot_server("application/pdf", pdf_bytes);
    let out_http = Command::new(bin)
        .args(["auto", &url_pdf, "--tables", "--csv", "--direct"])
        .output()
        .expect("run auto pdf --tables --csv");
    assert!(
        out_http.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_http.stderr)
    );
    let csv = String::from_utf8_lossy(&out_http.stdout);
    assert!(csv.contains("Quarter,Revenue,Margin"), "csv={csv}");
    assert!(csv.contains("2025-Q3,\"$1,500\",20.0%"), "csv={csv}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tables_flag_validation_and_wrap_untrusted() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let dir = std::env::temp_dir().join(format!("rscr-tables-guard-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let html_path = dir.join("simple.html");
    std::fs::write(
        &html_path,
        "<!doctype html><html><body><table><thead><tr><th>Item</th><th>Qty</th></tr></thead><tbody><tr><td>Widget</td><td>42</td></tr></tbody></table></body></html>",
    )
    .unwrap();

    // 1. `--format csv` without `--tables` fails with typed `invalid_arguments`
    let err_csv = Command::new(bin)
        .args(["auto", html_path.to_str().unwrap(), "--format", "csv"])
        .output()
        .expect("run csv without tables");
    assert!(!err_csv.status.success());
    let err_doc: Value = serde_json::from_slice(&err_csv.stderr).expect("typed JSON error");
    assert_eq!(err_doc["error"]["kind"], "invalid_arguments");

    // 2. `--tables` + `--wrap-untrusted` + `--md` wraps output safely
    let wrapped = Command::new(bin)
        .args([
            "auto",
            html_path.to_str().unwrap(),
            "--tables",
            "--md",
            "--wrap-untrusted",
        ])
        .output()
        .expect("run wrapped tables md");
    assert!(
        wrapped.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&wrapped.stderr)
    );
    let stdout = String::from_utf8_lossy(&wrapped.stdout);
    assert!(stdout.contains("<<<RUSTSCRAPLING_UNTRUSTED_CONTENT"));
    assert!(stdout.contains("| Item | Qty |"));
    assert!(stdout.contains("<<<END_RUSTSCRAPLING_UNTRUSTED_CONTENT>>>"));

    let _ = std::fs::remove_dir_all(&dir);
}
