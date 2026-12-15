//! Deterministic localhost CLI tests for Issue #123 (`get`, `auto`).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;

use serde_json::Value;

fn spawn_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for _ in 0..32 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let path = req.split_whitespace().nth(1).unwrap_or("/");
            let resp = match path {
                "/empty" => {
                    let body = "<html><body><header><nav><a href='/'>Nav</a></nav></header><div id='app'></div></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/trend" => format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{addr}/login?redirect_to=%2Ftrend\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ),
                p if p.starts_with("/login") => {
                    let body = "<html><body><h1>Log in</h1><p>Please sign in to continue.</p></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/password" => {
                    let body = "<html><body><h1>Sign in</h1><form><input type='email'><input type='password'><button>Log in</button></form></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/google-sorry" => {
                    let body = "<html><head><title>Sorry...</title></head><body><p>Our systems have detected unusual traffic from your computer network.</p></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                "/article-with-sidebar" => {
                    let body = "<html><body><article><h1>Rust Memory Safety</h1><p>Ownership and borrowing enforce memory safety at compile time without a garbage collector.</p></article><aside class='sidebar'><form><input type='email'><input type='password'><button>Sign in</button></form></aside></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned(),
            };
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    format!("http://{addr}")
}

fn run_cli(args: &[&str]) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    Command::new(bin)
        .args(args)
        .env(
            "RUSTSCRAPLING_DAEMON_STATE",
            "/nonexistent/issue123/daemon.json",
        )
        .env_remove("RUSTSCRAPLING_CHROME_PATH")
        .env_remove("RUSTSCRAPLING_OBSCURA_PATH")
        .output()
        .expect("run rustscrapling")
}

#[test]
fn cli_get_and_auto_enforce_issue_123_guards_with_final_url_and_status() {
    let base = spawn_server();

    for (label, prefix) in [
        ("auto --tier http", &["auto", "--tier", "http"][..]),
        ("auto", &["auto"][..]),
    ] {
        let with_url = |path: &str| -> Vec<String> {
            let mut v: Vec<String> = prefix.iter().map(|s| (*s).to_string()).collect();
            v.push(format!("{base}{path}"));
            v.push("--direct".to_string());
            v
        };
        let run_path = |path: &str| {
            let owned = with_url(path);
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            run_cli(&refs)
        };
        let cmd = label;

        // 1. 0 extracted chars -> empty
        let out = run_path("/empty");
        assert!(
            !out.status.success(),
            "{cmd} /empty must fail, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let err: Value = serde_json::from_slice(&out.stderr).expect("error JSON");
        assert_eq!(err["error"]["kind"], "empty", "{cmd}: {err}");
        assert_eq!(err["error"]["status"], 200, "{cmd}: {err}");
        assert_eq!(
            err["error"]["final_url"],
            format!("{base}/empty"),
            "{cmd}: {err}"
        );

        // 2. redirect to /login -> login_required
        let out = run_path("/trend");
        assert!(!out.status.success(), "{cmd} /trend must fail");
        let err: Value = serde_json::from_slice(&out.stderr).expect("error JSON");
        assert_eq!(err["error"]["kind"], "login_required", "{cmd}: {err}");
        assert_eq!(err["error"]["status"], 200, "{cmd}: {err}");
        assert_eq!(
            err["error"]["final_url"],
            format!("{base}/login?redirect_to=%2Ftrend"),
            "{cmd}: {err}"
        );

        // 3. password-only -> login_required
        let out = run_path("/password");
        assert!(!out.status.success(), "{cmd} /password must fail");
        let err: Value = serde_json::from_slice(&out.stderr).expect("error JSON");
        assert_eq!(err["error"]["kind"], "login_required", "{cmd}: {err}");
        assert_eq!(err["error"]["status"], 200, "{cmd}: {err}");
        assert_eq!(
            err["error"]["final_url"],
            format!("{base}/password"),
            "{cmd}: {err}"
        );

        // 4. Google unusual traffic -> source_refused
        let out = run_path("/google-sorry");
        assert!(!out.status.success(), "{cmd} /google-sorry must fail");
        let err: Value = serde_json::from_slice(&out.stderr).expect("error JSON");
        assert_eq!(err["error"]["kind"], "source_refused", "{cmd}: {err}");
        assert_eq!(err["error"]["status"], 200, "{cmd}: {err}");
        assert_eq!(
            err["error"]["final_url"],
            format!("{base}/google-sorry"),
            "{cmd}: {err}"
        );

        // 5. Normal article with sidebar login form -> success
        let out = run_path("/article-with-sidebar");
        assert!(
            out.status.success(),
            "{cmd} /article-with-sidebar must succeed, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let ok: Value = serde_json::from_slice(&out.stdout).expect("ok JSON");
        assert_eq!(ok["status"], 200);
    }
}
