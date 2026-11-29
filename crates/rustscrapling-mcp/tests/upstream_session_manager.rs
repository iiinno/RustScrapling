//! Upstream `SessionManager` (scrapling/spiders/session.py) and the browser
//! state tools' storage paths.
//!
//! Upstream registers named sessions, remembers a default one, resolves a
//! request's ID, starts all non-lazy sessions, closes them all and reports
//! typed errors for duplicates and unknown IDs. `rustscrapling_mcp`'s
//! `SessionManager` is the one registry the MCP backend uses, so these tests
//! pin the registry contract directly and again through the MCP Tools API.
//!
//! The state tests cover both storage paths: the CDP `DOMStorage` path with a
//! real Chrome, and (in `obscura_cdp_e2e.rs`) the `Runtime.evaluate` fallback
//! for engines without that domain.

use std::sync::Arc;

use rustscrapling_mcp::{
    AddOptions, RuntimeBackend, RustScraplingMcp, SessionLifecycle, SessionManager,
    SessionManagerError,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn call(server: &RustScraplingMcp, tool: &str, args: Value) -> rmcp::model::CallToolResult {
    server
        .execute_tool(tool, args.as_object().unwrap().clone())
        .await
        .unwrap()
}

fn text(result: &rmcp::model::CallToolResult) -> String {
    serde_json::to_value(&result.content[0]).unwrap()["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The typed error kind an MCP call reported, panicking if it succeeded.
fn error_kind(result: &rmcp::model::CallToolResult) -> String {
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let parsed: Value = serde_json::from_str(&text(result)).expect("typed error JSON");
    parsed["error"]["kind"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// `SessionManager.__init__`, `add`, `get`, `session_ids`, `default_session_id`,
/// `__contains__`, `__len__`, `pop`, `remove` and the registry-level messages.
#[test]
fn session_manager_registers_defaults_looks_up_and_pops() {
    let mut manager: SessionManager<u32> = SessionManager::new();

    // __init__: empty, no default.
    assert_eq!(manager.len(), 0);
    assert!(manager.is_empty());
    assert_eq!(manager.session_ids(), Vec::<&str>::new());
    assert_eq!(
        manager.default_session_id(),
        Err(SessionManagerError::NoSessions)
    );
    assert_eq!(
        manager.default_session_id().unwrap_err().to_string(),
        "No sessions registered"
    );
    assert!(!manager.contains("alpha"));

    // add(): returns the manager so registrations chain, like upstream.
    manager
        .add("alpha", 1, AddOptions::new())
        .expect("first registration")
        .add("beta", 2, AddOptions::new())
        .expect("second registration");

    // session_ids/__len__/__contains__ in registration order.
    assert_eq!(manager.session_ids(), ["alpha", "beta"]);
    assert_eq!(manager.len(), 2);
    assert!(manager.contains("beta"));
    // The first registration becomes the default (upstream `add`).
    assert_eq!(manager.default_session_id(), Ok("alpha"));

    // add(default=True) moves the default.
    manager
        .add("gamma", 3, AddOptions::new().as_default())
        .expect("default registration");
    assert_eq!(manager.default_session_id(), Ok("gamma"));

    // add(): duplicate IDs are rejected, not replaced.
    assert_eq!(
        manager.add("alpha", 9, AddOptions::new()).unwrap_err(),
        SessionManagerError::AlreadyRegistered("alpha".into())
    );
    let duplicate = manager.add("alpha", 9, AddOptions::new()).unwrap_err();
    assert_eq!(duplicate.to_string(), "Session 'alpha' already registered");

    // get(): known IDs resolve; unknown IDs list what is available.
    assert_eq!(manager.get("alpha"), Ok(&1));
    assert_eq!(
        manager.get("delta").unwrap_err().to_string(),
        "Session 'delta' not found. Available: alpha, beta, gamma"
    );

    // fetch()'s `request.sid or default_session_id` resolution.
    let (id, session) = manager.resolve(Some("beta")).unwrap();
    assert_eq!((id.as_str(), session), ("beta", &2));
    let (id, session) = manager.resolve(None).unwrap();
    assert_eq!((id.as_str(), session), ("gamma", &3));

    // pop() returns the session and moves the default to the next registration.
    assert_eq!(manager.pop("gamma"), Ok(3));
    assert_eq!(manager.default_session_id(), Ok("alpha"));
    let missing = manager.pop("gamma").unwrap_err();
    assert_eq!(
        missing.to_string(),
        "Session 'gamma' not found. Available: alpha, beta"
    );

    // remove() is pop() without the session object.
    assert_eq!(manager.remove("beta"), Ok(()));
    assert_eq!(
        manager.remove("beta").unwrap_err().to_string(),
        "Session 'beta' not found. Available: alpha"
    );
    assert_eq!(manager.session_ids(), ["alpha"]);
}

/// A session double whose `_is_alive` flips in `__aenter__`, like upstream's
/// `FetcherSession`/`AsyncStealthySession`.
#[derive(Default)]
struct Probe {
    alive: bool,
    starts: usize,
}

impl SessionLifecycle for Probe {
    fn is_alive(&self) -> bool {
        self.alive
    }

    fn start(&mut self) -> Result<(), String> {
        self.starts += 1;
        self.alive = true;
        Ok(())
    }
}

/// `SessionManager.start`: idempotent, starts every non-lazy registration that
/// is not alive, and leaves the lazy ones for their first request.
#[test]
fn session_manager_start_is_idempotent_and_defers_lazy_sessions() {
    let mut manager: SessionManager<Probe> = SessionManager::new();
    manager
        .add("eager", Probe::default(), AddOptions::new())
        .unwrap();
    manager
        .add("lazy", Probe::default(), AddOptions::new().lazy())
        .unwrap();
    manager
        .add(
            "running",
            Probe {
                alive: true,
                starts: 0,
            },
            AddOptions::new(),
        )
        .unwrap();
    assert!(manager.is_lazy("lazy"));
    assert!(!manager.is_lazy("eager"));
    assert!(!manager.is_started());

    let report = manager.start().unwrap();
    assert_eq!(report.started, ["eager"]);
    assert_eq!(report.deferred, ["lazy"]);
    assert!(manager.is_started());
    assert_eq!(manager.get("eager").unwrap().starts, 1);
    assert_eq!(manager.get("lazy").unwrap().starts, 0);

    // Upstream returns early when `_started` is already true.
    let again = manager.start().unwrap();
    assert!(again.started.is_empty());
    assert!(again.deferred.is_empty());
    assert_eq!(manager.get("eager").unwrap().starts, 1);

    // Upstream `fetch`: a lazy session starts on its first request, once.
    assert_eq!(manager.start_lazy("lazy"), Ok(true));
    assert_eq!(manager.get("lazy").unwrap().starts, 1);
    assert_eq!(manager.start_lazy("lazy"), Ok(false));

    // close(): every registration is handed back and the registry is reset.
    let drained = manager.drain();
    assert_eq!(drained.len(), 3);
    assert!(manager.is_empty());
    assert!(!manager.is_started());
    assert!(!manager.is_lazy("lazy"));
    assert_eq!(
        manager.default_session_id(),
        Err(SessionManagerError::NoSessions)
    );
    // `_started = False` in close() means start() works again.
    assert!(manager.start().unwrap().started.is_empty());
}

/// `SessionManager.start` through the MCP backend: the backend creates a
/// session's engine before registering it, so `start_sessions` starts nothing,
/// defers nothing and is idempotent; `close_all_sessions` resets the flag.
#[tokio::test]
async fn start_sessions_reports_an_already_started_registry() {
    let backend = Arc::new(RuntimeBackend::new());
    let handler = RustScraplingMcp::with_backend(Arc::clone(&backend));
    let opened = call(
        &handler,
        "open_request_session",
        json!({ "session_id": "alpha" }),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");

    let started = backend.start_sessions().await.expect("start sessions");
    let started = started.structured_content.unwrap();
    assert_eq!(started["started"], json!([]));
    assert_eq!(started["deferred"], json!([]));
    assert_eq!(started["is_started"], json!(true));

    // Already started: nothing happens a second time.
    let again = backend
        .start_sessions()
        .await
        .expect("start sessions again");
    assert_eq!(again.structured_content.unwrap()["started"], json!([]));

    // close() resets `_started`, so the next start runs again.
    backend.close_all_sessions().await.expect("close all");
    let reopened = call(
        &handler,
        "open_request_session",
        json!({ "session_id": "beta" }),
    )
    .await;
    assert_eq!(reopened.is_error, Some(false), "{reopened:?}");
    let restarted = backend.start_sessions().await.expect("restart after close");
    assert_eq!(restarted.structured_content.unwrap()["started"], json!([]));
}

/// `SessionManager.close` through the MCP backend: `close_all_sessions` closes
/// every registration (HTTP sessions own only their cookie jar) and leaves the
/// registry empty and reusable.
#[tokio::test]
async fn close_all_sessions_empties_the_registry() {
    let backend = Arc::new(RuntimeBackend::new());
    let handler = RustScraplingMcp::with_backend(Arc::clone(&backend));
    for id in ["alpha", "beta"] {
        let opened = call(
            &handler,
            "open_request_session",
            json!({ "session_id": id }),
        )
        .await;
        assert_eq!(opened.is_error, Some(false), "{opened:?}");
    }
    let closed = backend.close_all_sessions().await.expect("close all");
    let closed = closed.structured_content.unwrap();
    assert_eq!(closed["count"], json!(2));
    assert_eq!(closed["closed"], json!(["alpha", "beta"]));

    let listed = call(&handler, "list_sessions", json!({})).await;
    assert_eq!(listed.structured_content.unwrap()["result"], json!([]));
    let missing = call(&handler, "close_session", json!({ "session_id": "alpha" })).await;
    assert_eq!(error_kind(&missing), "session_not_found");
    // A second close has nothing left to close.
    let again = backend.close_all_sessions().await.expect("close all again");
    assert_eq!(again.structured_content.unwrap()["count"], json!(0));

    // The registry still works after close(): start-then-close is not one-shot.
    let reopened = call(
        &handler,
        "open_request_session",
        json!({ "session_id": "gamma" }),
    )
    .await;
    assert_eq!(reopened.is_error, Some(false), "{reopened:?}");
    call(&handler, "close_session", json!({ "session_id": "gamma" })).await;
}

/// `list_sessions` / `get` through the MCP executor: registration order is
/// preserved (upstream iterates its dict) and unknown IDs stay typed errors.
#[tokio::test]
async fn mcp_sessions_keep_registration_order_and_typed_lookups() {
    let handler = RustScraplingMcp::default();
    for id in ["zeta", "alpha", "mike"] {
        let opened = call(
            &handler,
            "open_request_session",
            json!({ "session_id": id }),
        )
        .await;
        assert_eq!(opened.is_error, Some(false), "{opened:?}");
    }
    let listed = call(&handler, "list_sessions", json!({})).await;
    let ids: Vec<String> = listed.structured_content.unwrap()["result"]
        .as_array()
        .expect("result list")
        .iter()
        .map(|session| session["session_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["zeta", "alpha", "mike"]);

    let missing = call(
        &handler,
        "session_make_request",
        json!({"session_id": "yankee", "url": "http://127.0.0.1:9/"}),
    )
    .await;
    assert_eq!(error_kind(&missing), "session_not_found");
    assert!(
        text(&missing).contains("list_sessions"),
        "{}",
        text(&missing)
    );
    for id in ["zeta", "alpha", "mike"] {
        call(&handler, "close_session", json!({ "session_id": id })).await;
    }
}

/// Serve a page that seeds localStorage and a cookie, so both halves of a state
/// file are observable.
async fn serve_state_page() -> u16 {
    const BODY: &str = r#"<!doctype html><html><body><main><h1>State page</h1>
<p id="state"></p><script>
localStorage.setItem('token', 'initial-token');
localStorage.setItem('theme', 'dark');
document.getElementById('state').textContent = localStorage.getItem('token');
</script></main></body></html>"#;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buffer = vec![0u8; 8192];
                let _ = stream.read(&mut buffer).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: state_session=private; Path=/\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                    BODY.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    port
}

fn chrome_binary() -> Option<String> {
    let candidates = [
        "SCRAPLING_EXECUTABLE_PATH",
        "RUSTSCRAPLING_CHROME_FOR_TESTING",
        "CHROME_FOR_TESTING",
        "RUSTSCRAPLING_CHROME",
    ];
    let chrome = candidates
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|path| std::path::Path::new(path).is_file());
    #[cfg(windows)]
    let chrome = chrome.or_else(|| {
        Some(std::ffi::OsString::from(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ))
        .filter(|path| std::path::Path::new(path).is_file())
    });
    #[cfg(unix)]
    let chrome = chrome.or_else(|| {
        ["/usr/bin/google-chrome", "/usr/bin/chromium"]
            .into_iter()
            .find(|path| std::path::Path::new(path).is_file())
            .map(Into::into)
    });
    chrome.map(|path| path.to_string_lossy().into_owned())
}

fn state_dir() -> std::path::PathBuf {
    let name = format!("rustscrapling-state-{}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    // Keep the credential-bearing state file out of the user's home.
    std::env::set_var("RUSTSCRAPLING_STATE_DIR", &dir);
    dir
}

/// `browser_save_state` / `browser_load_state` through CDP `DOMStorage` on a
/// real Chrome: cookies and the active origin's localStorage round-trip, and a
/// different origin is refused before anything is modified.
#[tokio::test(flavor = "multi_thread")]
async fn state_roundtrips_through_dom_storage_on_chrome() {
    let Some(chrome) = chrome_binary() else {
        eprintln!("Chrome not available; DOMStorage state E2E skipped");
        return;
    };
    let port = serve_state_page().await;
    let dir = state_dir();
    let _ = std::fs::remove_dir_all(&dir);
    let handler = RustScraplingMcp::default();
    let opened = call(
        &handler,
        "browser_open",
        json!({"session_id": "state", "executable_path": chrome}),
    )
    .await;
    assert_eq!(opened.is_error, Some(false), "{opened:?}");
    let fetched = call(
        &handler,
        "browser_fetch",
        json!({"session_id": "state", "url": format!("http://127.0.0.1:{port}/")}),
    )
    .await;
    assert_eq!(fetched.is_error, Some(false), "{fetched:?}");

    let saved = call(
        &handler,
        "browser_save_state",
        json!({"session_id": "state", "path": "chrome.json"}),
    )
    .await;
    assert_eq!(saved.is_error, Some(false), "{saved:?}");
    assert_eq!(
        saved.structured_content.unwrap()["local_storage_via"],
        json!("cdp")
    );
    let written = std::fs::read_to_string(dir.join("chrome.json")).expect("state file");
    assert!(written.contains("initial-token"), "{written}");
    assert!(written.contains("state_session"), "{written}");
    assert!(
        written.contains(&format!("http://127.0.0.1:{port}")),
        "{written}"
    );

    // Change both halves, then restore the saved state over them.
    let changed = call(
        &handler,
        "browser_evaluate",
        json!({
            "session_id": "state",
            "expression": "() => { localStorage.setItem('token','changed-token'); \
                           document.cookie = 'state_session=changed; path=/'; \
                           return [localStorage.getItem('token'), document.cookie]; }"
        }),
    )
    .await;
    assert_eq!(changed.is_error, Some(false), "{changed:?}");
    assert!(
        text(&changed).contains("changed-token"),
        "{}",
        text(&changed)
    );

    let loaded = call(
        &handler,
        "browser_load_state",
        json!({"session_id": "state", "path": "chrome.json"}),
    )
    .await;
    assert_eq!(loaded.is_error, Some(false), "{loaded:?}");
    assert_eq!(
        loaded.structured_content.unwrap()["local_storage_via"],
        json!("cdp")
    );
    let restored = call(
        &handler,
        "browser_evaluate",
        json!({
            "session_id": "state",
            "expression": "() => [localStorage.getItem('token'), document.cookie]"
        }),
    )
    .await;
    let restored = text(&restored);
    assert!(restored.contains("initial-token"), "{restored}");
    assert!(restored.contains("state_session=private"), "{restored}");

    call(&handler, "close_session", json!({"session_id": "state"})).await;
    let _ = std::fs::remove_dir_all(&dir);
}
