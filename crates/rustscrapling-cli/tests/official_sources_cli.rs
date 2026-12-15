//! Deterministic local mock-server integration tests for official primary
//! data source adapters (`rscr official <edgar|egov|worldbank|edinet|estat>`, Issue #307).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

#[derive(Clone, Debug)]
struct RecordedRequest {
    path: String,
    headers: HashMap<String, String>,
}

type Handler = Arc<dyn Fn(&RecordedRequest) -> (u16, String) + Send + Sync>;

struct MockServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedRequest) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback mock server");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking on mock listener");
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let reqs_bg = Arc::clone(&requests);
        let stop_bg = Arc::clone(&stop);
        let handler: Handler = Arc::new(handler);

        std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 16384];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let raw = String::from_utf8_lossy(&buf[..n]);
                        let mut lines = raw.lines();
                        let path = lines
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/")
                            .to_owned();
                        let mut headers = HashMap::new();
                        for line in lines {
                            if line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                            }
                        }
                        let rec = RecordedRequest { path, headers };
                        reqs_bg.lock().unwrap().push(rec.clone());

                        let (status, body) = handler(&rec);
                        let reason = match status {
                            200 => "OK",
                            401 => "Unauthorized",
                            404 => "Not Found",
                            _ => "Status",
                        };
                        let resp = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            requests,
            stop,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn recorded(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn edgar_submissions_by_ticker_and_xbrl_facts_csv() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let server = MockServer::start(|req| {
        match req.path.as_str() {
        "/files/company_tickers.json" => (
            200,
            json!({
                "0": { "cik_str": 320193, "ticker": "AAPL", "title": "Apple Inc." }
            })
            .to_string(),
        ),
        "/submissions/CIK0000320193.json" => (
            200,
            json!({
                "cik": "0000320193",
                "name": "Apple Inc.",
                "tickers": ["AAPL"],
                "sicDescription": "ELECTRONIC COMPUTERS",
                "filings": {
                    "recent": {
                        "form": ["10-K", "8-K", "10-Q"],
                        "filingDate": ["2025-11-01", "2025-10-15", "2025-08-01"],
                        "reportDate": ["2025-09-27", "2025-10-15", "2025-06-28"],
                        "accessionNumber": ["0000320193-25-000101", "0000320193-25-000090", "0000320193-25-000077"],
                        "primaryDocument": ["aapl-20250927.htm", "aapl-8k.htm", "aapl-20250628.htm"],
                        "primaryDocDescription": ["10-K", "8-K", "10-Q"]
                    }
                }
            })
            .to_string(),
        ),
        "/api/xbrl/companyfacts/CIK0000320193.json" => (
            200,
            json!({
                "cik": 320193,
                "entityName": "Apple Inc.",
                "facts": {
                    "us-gaap": {
                        "Revenues": {
                            "label": "Revenues",
                            "units": {
                                "USD": [
                                    { "end": "2024-09-28", "val": 391035000000_i64, "accn": "0000320193-24-000123", "fy": 2024, "fp": "FY", "form": "10-K", "filed": "2024-11-01" },
                                    { "end": "2025-09-27", "val": 410500000000_i64, "accn": "0000320193-25-000101", "fy": 2025, "fp": "FY", "form": "10-K", "filed": "2025-11-01" }
                                ]
                            }
                        }
                    }
                }
            })
            .to_string(),
        ),
        _ => (404, json!({"error": "not found"}).to_string()),
    }
    });

    // 1. Ticker resolution + form filtering + JSON output with official/primary tier metadata.
    let out = Command::new(bin)
        .args([
            "source",
            "official",
            "edgar",
            "AAPL",
            "--form",
            "10-K,10-Q",
            "--direct",
            "--base-url",
            &server.base_url(),
            "--user-agent",
            "TestAgent/1.0 (qa@example.org)",
        ])
        .output()
        .expect("run official edgar");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["source_tier"], "official");
    assert_eq!(doc["source_role"], "primary");
    assert_eq!(doc["official"]["source"], "sec_edgar");
    assert_eq!(doc["official"]["published_at"], "2025-11-01");
    assert_eq!(doc["official"]["document_id"], "0000320193-25-000101");
    let records = doc["records"].as_array().expect("records array");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["form"], "10-K");
    assert_eq!(records[1]["form"], "10-Q");

    // Verify custom SEC User-Agent was sent.
    let reqs = server.recorded();
    assert!(reqs
        .iter()
        .any(|r| r.headers.get("user-agent").map(String::as_str)
            == Some("TestAgent/1.0 (qa@example.org)")));

    // 2. XBRL company facts rendered as CSV via `--csv` shorthand + env base URL.
    let csv_out = Command::new(bin)
        .env("RUSTSCRAPLING_EDGAR_BASE_URL", server.base_url())
        .args([
            "source",
            "official",
            "edgar",
            "320193",
            "--concept",
            "Revenues",
            "--csv",
            "--direct",
        ])
        .output()
        .expect("run official edgar --concept --csv");
    assert!(
        csv_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&csv_out.stderr)
    );
    let csv = String::from_utf8_lossy(&csv_out.stdout);
    assert!(csv.contains("taxonomy,concept,unit,value"), "csv={csv}");
    assert!(csv.contains("410500000000"), "csv={csv}");
}

#[test]
fn egov_law_search_and_article_retrieval() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let server = MockServer::start(|req| {
        if req.path.starts_with("/api/2/laws?") {
            (
                200,
                json!({
                    "total_count": 1,
                    "laws": [
                        {
                            "law_info": {
                                "law_id": "415AC0000000057",
                                "law_num": "平成十五年法律第五十七号",
                                "law_type": "Act",
                                "promulgation_date": "2003-05-30"
                            },
                            "revision_info": {
                                "law_title": "個人情報の保護に関する法律",
                                "amendment_enforcement_date": "2024-04-01"
                            }
                        }
                    ]
                })
                .to_string(),
            )
        } else if req.path == "/api/2/law_data/415AC0000000057" {
            (
                200,
                json!({
                    "law_info": {
                        "law_id": "415AC0000000057",
                        "law_num": "平成十五年法律第五十七号",
                        "promulgation_date": "2003-05-30"
                    },
                    "revision_info": {
                        "law_title": "個人情報の保護に関する法律",
                        "amendment_enforcement_date": "2024-04-01"
                    },
                    "law_full_text": {
                        "tag": "Law",
                        "children": [
                            {
                                "tag": "LawBody",
                                "children": [
                                    {
                                        "tag": "Article",
                                        "attr": { "Num": "1" },
                                        "children": [
                                            { "tag": "ArticleCaption", "children": ["（目的）"] },
                                            { "tag": "ArticleTitle", "children": ["第一条"] },
                                            { "tag": "Paragraph", "children": ["この法律は、個人情報の適正な取扱いを定める。"] }
                                        ]
                                    },
                                    {
                                        "tag": "Article",
                                        "attr": { "Num": "2" },
                                        "children": [
                                            { "tag": "ArticleCaption", "children": ["（定義）"] },
                                            { "tag": "ArticleTitle", "children": ["第二条"] },
                                            { "tag": "Paragraph", "children": ["この法律において個人情報とは生存する個人に関する情報をいう。"] }
                                        ]
                                    }
                                ]
                            }
                        ]
                    }
                })
                .to_string(),
            )
        } else {
            (404, json!({"error": "not found"}).to_string())
        }
    });

    // 1. Law search in Markdown (`--md`).
    let search = Command::new(bin)
        .env("RUSTSCRAPLING_EGOV_BASE_URL", server.base_url())
        .args([
            "source",
            "official",
            "egov",
            "--search",
            "個人情報",
            "--md",
            "--direct",
        ])
        .output()
        .expect("run official egov --search");
    assert!(
        search.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&search.stderr)
    );
    let md = String::from_utf8_lossy(&search.stdout);
    assert!(
        md.contains("[tier: official | primary, egov_law]"),
        "md={md}"
    );
    assert!(md.contains("415AC0000000057"), "md={md}");
    assert!(md.contains("個人情報の保護に関する法律"), "md={md}");

    // 2. Article-level retrieval (`--article 1`).
    let art = Command::new(bin)
        .args([
            "source",
            "official",
            "egov",
            "415AC0000000057",
            "--article",
            "1",
            "--base-url",
            &server.base_url(),
            "--direct",
        ])
        .output()
        .expect("run official egov law_data");
    assert!(
        art.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&art.stderr)
    );
    let doc: Value = serde_json::from_slice(&art.stdout).expect("valid JSON");
    assert_eq!(doc["source_tier"], "official");
    assert_eq!(doc["source_role"], "primary");
    assert_eq!(doc["official"]["document_id"], "平成十五年法律第五十七号");
    let records = doc["records"].as_array().expect("records array");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["article_num"], "1");
    assert!(records[0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("個人情報の適正な取扱い"));
}

#[test]
fn worldbank_indicator_series_filters_nulls_and_exports_md_and_csv() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    let server = MockServer::start(|req| {
        if req
            .path
            .starts_with("/v2/country/JPN;USA/indicator/NY.GDP.MKTP.CD?")
        {
            (
                200,
                json!([
                    { "page": 1, "pages": 1, "per_page": 50, "total": 3, "lastupdated": "2025-12-01" },
                    [
                        {
                            "indicator": { "id": "NY.GDP.MKTP.CD", "value": "GDP (current US$)" },
                            "country": { "id": "JP", "value": "Japan" },
                            "countryiso3code": "JPN",
                            "date": "2024",
                            "value": 4212945159819.0
                        },
                        {
                            "indicator": { "id": "NY.GDP.MKTP.CD", "value": "GDP (current US$)" },
                            "country": { "id": "JP", "value": "Japan" },
                            "countryiso3code": "JPN",
                            "date": "2025",
                            "value": null
                        },
                        {
                            "indicator": { "id": "NY.GDP.MKTP.CD", "value": "GDP (current US$)" },
                            "country": { "id": "US", "value": "United States" },
                            "countryiso3code": "USA",
                            "date": "2024",
                            "value": 29184890000000.0
                        }
                    ]
                ])
                .to_string(),
            )
        } else {
            (404, json!({"error": "not found"}).to_string())
        }
    });

    let out = Command::new(bin)
        .env("RUSTSCRAPLING_WORLDBANK_BASE_URL", server.base_url())
        .args([
            "source",
            "official",
            "worldbank",
            "NY.GDP.MKTP.CD",
            "--country",
            "JPN,USA",
            "--date",
            "2024:2025",
            "--direct",
        ])
        .output()
        .expect("run official worldbank");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(doc["source_tier"], "official");
    assert_eq!(doc["source_role"], "primary");
    assert_eq!(doc["official"]["published_at"], "2025-12-01");
    // Null row for 2025 is skipped by default.
    let records = doc["records"].as_array().expect("records array");
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["country_iso3"], "JPN");
    assert_eq!(records[1]["country_iso3"], "USA");

    // Verify `--csv` output.
    let csv_out = Command::new(bin)
        .args([
            "source",
            "official",
            "worldbank",
            "NY.GDP.MKTP.CD",
            "--country",
            "JPN,USA",
            "--csv",
            "--base-url",
            &server.base_url(),
            "--direct",
        ])
        .output()
        .expect("run official worldbank --csv");
    assert!(csv_out.status.success());
    let csv = String::from_utf8_lossy(&csv_out.stdout);
    assert!(
        csv.contains("country,country_iso3,year,value,indicator_id"),
        "csv={csv}"
    );
    assert!(csv.contains("Japan,JPN,2024"), "csv={csv}");
}

#[test]
fn edinet_and_estat_require_opt_in_keys_and_redact_credentials() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    // 1. EDINET without API key returns structured `auth_required` error.
    let missing = Command::new(bin)
        .env_remove("EDINET_API_KEY")
        .args([
            "source",
            "official",
            "edinet",
            "--date",
            "2025-06-25",
            "--direct",
        ])
        .output()
        .expect("run edinet without key");
    assert!(!missing.status.success());
    let err_json: Value = serde_json::from_slice(&missing.stderr).expect("error JSON");
    assert_eq!(err_json["error"]["kind"], "auth_required");
    assert!(err_json["error"]["hint"]
        .as_str()
        .unwrap_or("")
        .contains("rscr vault set"));

    // 2. EDINET with mock server & env key sends header and filters doc_type.
    let server = MockServer::start(|req| {
        if req.path.starts_with("/api/v2/documents.json?") {
            if req
                .headers
                .get("ocp-apim-subscription-key")
                .map(String::as_str)
                != Some("edinet-secret-xyz")
            {
                return (401, json!({"message": "unauthorized"}).to_string());
            }
            (
                200,
                json!({
                    "results": [
                        {
                            "docID": "S100ABCD",
                            "edinetCode": "E02144",
                            "secCode": "72030",
                            "filerName": "トヨタ自動車株式会社",
                            "docTypeCode": "120",
                            "docDescription": "有価証券報告書",
                            "submitDateTime": "2025-06-25 09:00"
                        },
                        {
                            "docID": "S100EFGH",
                            "edinetCode": "E00001",
                            "secCode": "10000",
                            "filerName": "別会社",
                            "docTypeCode": "140",
                            "docDescription": "四半期報告書",
                            "submitDateTime": "2025-06-25 10:00"
                        }
                    ]
                })
                .to_string(),
            )
        } else if req.path.starts_with("/rest/3.0/app/json/getStatsData?") {
            (
                200,
                json!({
                    "GET_STATS_DATA": {
                        "STATISTICAL_DATA": {
                            "TABLE_INF": {
                                "TITLE": { "$": "人口推計" },
                                "UPDATED_DATE": "2025-04-15"
                            },
                            "CLASS_INF": {
                                "CLASS_OBJ": [
                                    { "@id": "area", "CLASS": [{ "@code": "00000", "@name": "全国" }] },
                                    { "@id": "time", "CLASS": [{ "@code": "2024001010", "@name": "2024年10月" }] },
                                    { "@id": "cat01", "CLASS": [{ "@code": "001", "@name": "総人口" }] }
                                ]
                            },
                            "DATA_INF": {
                                "VALUE": [
                                    { "@area": "00000", "@time": "2024001010", "@cat01": "001", "@unit": "千人", "$": "123802" }
                                ]
                            }
                        }
                    }
                })
                .to_string(),
            )
        } else {
            (404, json!({"error": "not found"}).to_string())
        }
    });

    let edinet_ok = Command::new(bin)
        .env("EDINET_API_KEY", "edinet-secret-xyz")
        .env("RUSTSCRAPLING_EDINET_BASE_URL", server.base_url())
        .args([
            "source",
            "official",
            "edinet",
            "--date",
            "2025-06-25",
            "--doc-type",
            "120",
            "--direct",
        ])
        .output()
        .expect("run edinet with key");
    assert!(
        edinet_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&edinet_ok.stderr)
    );
    let stdout = String::from_utf8_lossy(&edinet_ok.stdout);
    assert!(
        !stdout.contains("edinet-secret-xyz"),
        "secret leaked in stdout"
    );
    let doc: Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(doc["source_tier"], "official");
    assert_eq!(doc["records"].as_array().unwrap().len(), 1);
    assert_eq!(doc["records"][0]["doc_id"], "S100ABCD");

    // 3. e-Stat with App ID redacts appId in fetched_url and resolves class labels.
    let estat_ok = Command::new(bin)
        .env("ESTAT_APP_ID", "estat-secret-999")
        .env("RUSTSCRAPLING_ESTAT_BASE_URL", server.base_url())
        .args([
            "source",
            "official",
            "estat",
            "--stats-id",
            "0003410379",
            "--direct",
        ])
        .output()
        .expect("run estat with appId");
    assert!(
        estat_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&estat_ok.stderr)
    );
    let estat_stdout = String::from_utf8_lossy(&estat_ok.stdout);
    assert!(
        !estat_stdout.contains("estat-secret-999"),
        "appId leaked in stdout: {estat_stdout}"
    );
    let estat_doc: Value = serde_json::from_str(&estat_stdout).expect("valid JSON");
    assert_eq!(estat_doc["source_tier"], "official");
    assert_eq!(estat_doc["records"][0]["area"], "全国");
    assert_eq!(estat_doc["records"][0]["value"], "123802");
}

#[test]
fn official_help_json_and_skills_compact_budget() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");

    let help = Command::new(bin)
        .args(["source", "official", "--help-json"])
        .output()
        .expect("run official --help-json");
    assert!(help.status.success());
    let doc: Value = serde_json::from_slice(&help.stdout).expect("valid help-json");
    assert_eq!(doc["command"]["name"], "official");
    assert_eq!(doc["command"]["group"], "crawl_and_research");
    let subs: Vec<&str> = doc["command"]["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for expected in ["edgar", "egov", "worldbank", "edinet", "estat"] {
        assert!(
            subs.contains(&expected),
            "missing subcommand {expected}: {subs:?}"
        );
    }

    let compact = Command::new(bin)
        .args(["skills", "get", "--compact"])
        .output()
        .expect("skills get --compact");
    assert!(compact.status.success());
    assert!(
        compact.stdout.len() < 1024,
        "skills get --compact exceeded 1024 B: {} bytes",
        compact.stdout.len()
    );
}
