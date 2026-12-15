//! Integration tests for Chart & Canvas Data Extraction (`--charts`) across
//! SVG charts, CDP-extracted Chart.js/ECharts/Highcharts/Plotly payloads, and
//! raster chart fallbacks with JSON / CSV / Markdown / NDJSON output (#290).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

use serde_json::{json, Value};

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
    format!("http://{addr}/charts")
}

#[test]
fn svg_charts_and_raster_fallbacks_output_json_csv_markdown_and_ndjson() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let html = r##"<!doctype html>
<html>
<head><title>Metrics Dashboard</title></head>
<body>
<main>
  <h1>Metrics Dashboard</h1>
  <h2>Quarterly Revenue</h2>
  <svg id="rev-svg" width="400" height="240" viewBox="0 0 400 240">
    <title>Quarterly Revenue ($M)</title>
    <desc>FY2026 actuals</desc>
    <g class="y-axis">
      <text x="30" y="200">0</text>
      <text x="30" y="100">50</text>
      <text x="30" y="0">100</text>
    </g>
    <g class="x-axis">
      <text x="80" y="220">Q1</text>
      <text x="160" y="220">Q2</text>
      <text x="240" y="220">Q3</text>
    </g>
    <g class="bars">
      <rect x="65" y="120" width="30" height="80" fill="#2563eb"/>
      <rect x="145" y="60" width="30" height="140" fill="#2563eb"/>
      <rect x="225" y="20" width="30" height="180" fill="#2563eb"/>
    </g>
  </svg>
  <figure>
    <img id="static-plot" src="/static/margin-chart.png" alt="Operating margin chart" width="600" height="320"/>
    <figcaption>Figure 1: Operating margin trend</figcaption>
  </figure>
  <figure>
    <canvas id="raw-canvas" aria-label="Realtime load" width="480" height="240"></canvas>
    <figcaption>Figure 2: Realtime cluster load</figcaption>
  </figure>
</main>
</body>
</html>"##;

    // 1. JSON
    let url_json = spawn_one_shot_server("text/html; charset=utf-8", html.as_bytes().to_vec());
    let out_json = Command::new(bin)
        .args(["auto", &url_json, "--charts", "--json", "--direct"])
        .output()
        .expect("run auto --charts --json");
    assert!(
        out_json.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    let doc: Value = serde_json::from_slice(&out_json.stdout).expect("valid JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["chart_count"], 1);
    assert_eq!(doc["total_series"], 1);
    assert_eq!(doc["total_points"], 3);
    assert_eq!(doc["raster_fallback_count"], 2);
    assert_eq!(doc["charts"][0]["source"], "svg");
    assert_eq!(doc["charts"][0]["chart_type"], "bar");
    assert_eq!(doc["charts"][0]["title"], "Quarterly Revenue ($M)");
    assert_eq!(doc["charts"][0]["unit"], "$M");
    assert_eq!(doc["charts"][0]["labels"], json!(["Q1", "Q2", "Q3"]));
    assert_eq!(
        doc["charts"][0]["series"][0]["values"],
        json!([40.0, 70.0, 90.0])
    );
    assert_eq!(doc["raster_fallbacks"][0]["element"], "img");
    assert_eq!(
        doc["raster_fallbacks"][0]["caption"],
        "Figure 1: Operating margin trend"
    );
    assert_eq!(doc["raster_fallbacks"][1]["element"], "canvas");

    // 2. CSV
    let url_csv = spawn_one_shot_server("text/html; charset=utf-8", html.as_bytes().to_vec());
    let out_csv = Command::new(bin)
        .args(["auto", &url_csv, "--charts", "--csv", "--direct"])
        .output()
        .expect("run auto --charts --csv");
    assert!(
        out_csv.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_csv.stderr)
    );
    let csv = String::from_utf8_lossy(&out_csv.stdout);
    assert_eq!(csv.trim(), "Label,Value ($M)\nQ1,40\nQ2,70\nQ3,90");

    // 3. Markdown Table
    let url_md = spawn_one_shot_server("text/html; charset=utf-8", html.as_bytes().to_vec());
    let out_md = Command::new(bin)
        .args(["auto", &url_md, "--charts", "--md", "--direct"])
        .output()
        .expect("run auto --charts --md");
    assert!(
        out_md.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_md.stderr)
    );
    let md = String::from_utf8_lossy(&out_md.stdout);
    assert!(md.contains("### Chart 1: Quarterly Revenue ($M) (bar / svg)"));
    assert!(md.contains("| Label | Value ($M) |"));
    assert!(md.contains("| Q3 | 90 |"));

    // 4. NDJSON
    let url_nd = spawn_one_shot_server("text/html; charset=utf-8", html.as_bytes().to_vec());
    let out_nd = Command::new(bin)
        .args([
            "auto", &url_nd, "--charts", "--format", "ndjson", "--direct",
        ])
        .output()
        .expect("run auto --charts --format ndjson");
    assert!(
        out_nd.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_nd.stderr)
    );
    let line: Value = serde_json::from_str(String::from_utf8_lossy(&out_nd.stdout).trim())
        .expect("valid ndjson line");
    assert_eq!(line["source"], "svg");
}

#[test]
fn cdp_embedded_multi_library_charts_local_file_and_flag_conflicts() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let cdp_payload = json!({
        "charts": [
            {
                "source": "chart_js",
                "chart_type": "bar",
                "title": "Adoption (%)",
                "labels": ["2024", "2025", "2026"],
                "series": [
                    { "name": "Rust", "values": [18, 29, 44] }
                ]
            },
            {
                "source": "echarts",
                "chart_type": "line",
                "title": "Latency (ms)",
                "labels": ["P50", "P95", "P99"],
                "series": [
                    { "name": "Edge", "values": [12, 28, 45] }
                ]
            },
            {
                "source": "highcharts",
                "chart_type": "column",
                "title": "Revenue (USD)",
                "labels": ["Q1", "Q2"],
                "series": [
                    { "name": "ARR", "values": [1000, 1450] }
                ]
            },
            {
                "source": "plotly",
                "chart_type": "scatter",
                "title": "Throughput",
                "labels": ["v1", "v2"],
                "series": [
                    { "name": "RPS", "values": [500, 1200] }
                ]
            }
        ],
        "raster_fallbacks": []
    });

    let html = format!(
        r#"<!doctype html><html><head><title>CDP Charts</title></head><body>
        <main><h1>CDP Charts</h1><canvas id="c1"></canvas></main>
        <script type="application/json" data-rustscrapling-charts="1">{cdp_payload}</script>
        </body></html>"#
    );

    let dir = std::env::temp_dir().join(format!("rscr-charts-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let local_html = dir.join("cdp_charts.html");
    std::fs::write(&local_html, html).unwrap();

    let out = Command::new(bin)
        .args(["auto", local_html.to_str().unwrap(), "--charts", "--json"])
        .output()
        .expect("run md local --charts --json");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["chart_count"], 4);
    assert_eq!(doc["charts"][0]["source"], "chart_js");
    assert_eq!(doc["charts"][1]["source"], "echarts");
    assert_eq!(doc["charts"][2]["source"], "highcharts");
    assert_eq!(doc["charts"][3]["source"], "plotly");

    // Flag conflict: `--charts` + `--tables` must fail.
    let conflict = Command::new(bin)
        .args(["auto", local_html.to_str().unwrap(), "--charts", "--tables"])
        .output()
        .expect("run conflicting flags");
    assert!(!conflict.status.success());

    let _ = std::fs::remove_dir_all(&dir);
}
