//! D-027: Chrome and Obscura send every request through the guard's loopback
//! proxy, so an internal destination is refused wherever it comes from — a
//! redirect the browser follows itself, an `<img>`, an `<iframe>`, a page
//! `fetch()`, a `location=` assignment, or a name that resolves inward.
//!
//! The fixture serves a "public" page from `127.0.0.1` and counts every
//! connection that reaches `127.0.0.2` on the **same port**. The two addresses
//! are separate loopback destinations, so the port cannot hide which one was
//! dialled. The guard allows `127.0.0.1` (the fixture origin) and refuses
//! `127.0.0.2`.
//!
//! Each guarded case also asserts that the guard *saw* the request, so a
//! browser that silently skips the subresource cannot make the test pass. An
//! unguarded control run first proves the internal fixture is reachable, so
//! "0 connections" is a property of the guard and not of the fixture.
//!
//! Coverage of the tunnel path: `https://` and `wss://` destinations are
//! refused at the `CONNECT` the browser sends to the proxy, so the evidence
//! that the browser cannot reach them directly needs no TLS fixture (a
//! successful `https://` load through the guard would need a certificate the
//! browser trusts, which this suite deliberately does not install).
//!
//! - `obscura_*` is not `#[ignore]`d: it skips unless
//!   `RUSTSCRAPLING_OBSCURA_PATH` points at Obscura (CI `linux` job).
//! - `lightpanda_*` skips unless `RUSTSCRAPLING_LIGHTPANDA_PATH` points at a
//!   user-installed Lightpanda (AGPL-3.0; CI does not download it).
//! - `chrome_*` is `#[ignore]`d and runs in the Chrome jobs, which pass
//!   `--ignored`.

use rustscrapling_browser::{
    AddressPolicy, BrowserClient, BrowserGetOptions, DestinationResolver, GuardResolving,
    LaunchOptions, LightpandaOptions, NetGuard, ObscuraOptions, SystemResolver,
};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MARKER: &str = "net-guard-public-fixture";

fn obscura_binary() -> Option<PathBuf> {
    let path = PathBuf::from(std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH")?);
    assert!(
        path.is_file(),
        "RUSTSCRAPLING_OBSCURA_PATH={} is not a file",
        path.display()
    );
    Some(path)
}

fn chrome_binary() -> Option<PathBuf> {
    ["RUSTSCRAPLING_CHROME_FOR_TESTING", "CHROME_FOR_TESTING"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .chain(
            ["/usr/bin/google-chrome", "/usr/bin/chromium"]
                .into_iter()
                .map(PathBuf::from)
                .filter(|path| path.is_file()),
        )
        .next()
}

/// The browser's own resolution of `rebind.test` is irrelevant: the guard
/// answers it with the fixture origin, the address it checked.
struct FixtureResolver {
    address: SocketAddr,
}

impl DestinationResolver for FixtureResolver {
    fn resolve(&self, host: &str, port: u16) -> GuardResolving {
        if host == "rebind.test" {
            let address = SocketAddr::new(self.address.ip(), port);
            return Box::pin(std::future::ready(Ok(vec![address])));
        }
        SystemResolver.resolve(host, port)
    }
}

struct Fixture {
    port: u16,
    origin: String,
    leak: String,
    leak_hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<(String, String)>>>,
}

impl Fixture {
    /// Bind the internal listener first so both servers share its port.
    async fn start() -> Self {
        let leak_listener = TcpListener::bind(("127.0.0.2", 0)).await.unwrap();
        let port = leak_listener.local_addr().unwrap().port();
        let public_listener = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let leak_hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));

        let counter = Arc::clone(&leak_hits);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = leak_listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut chunk = [0u8; 2048];
                    let _ =
                        tokio::time::timeout(Duration::from_secs(2), stream.read(&mut chunk)).await;
                    let body = "<p>internal-destination</p>";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });

        let origin = format!("http://127.0.0.1:{port}");
        let leak = format!("127.0.0.2:{port}");
        let recorder = Arc::clone(&requests);
        let page_origin = Arc::new(origin.clone());
        let page_leak = Arc::new(leak.clone());
        tokio::spawn(async move {
            while let Ok((stream, _)) = public_listener.accept().await {
                let recorder = Arc::clone(&recorder);
                let origin = Arc::clone(&page_origin);
                let leak = Arc::clone(&page_leak);
                tokio::spawn(async move { serve_public(stream, recorder, &origin, &leak).await });
            }
        });

        Self {
            port,
            origin,
            leak,
            leak_hits,
            requests,
        }
    }

    fn leak_hits(&self) -> usize {
        self.leak_hits.load(Ordering::SeqCst)
    }

    fn reset_leak_hits(&self) {
        self.leak_hits.store(0, Ordering::SeqCst);
    }

    /// Whether the public fixture answered `path` for the host `name`.
    fn matched(&self, name: &str, path: &str) -> bool {
        let requests = self.requests.lock().unwrap();
        requests.iter().any(|(host, seen_path)| {
            seen_path == path
                && host
                    .split(':')
                    .next()
                    .is_some_and(|host| host.eq_ignore_ascii_case(name))
        })
    }

    fn guard(&self) -> NetGuard {
        self.guard_allowing(&["127.0.0.1", "rebind.test"])
    }

    fn guard_allowing(&self, hosts: &[&str]) -> NetGuard {
        let policy: Arc<dyn AddressPolicy> = Arc::new(|address: IpAddr| match address {
            IpAddr::V4(address) => {
                address.is_loopback() || address.is_private() || address.is_unspecified()
            }
            IpAddr::V6(address) => address.is_loopback() || address.is_unspecified(),
        });
        NetGuard::new(policy)
            .with_resolver(Arc::new(FixtureResolver {
                address: SocketAddr::new(IpAddr::from([127, 0, 0, 1]), self.port),
            }))
            .with_allowed_hosts(hosts)
    }
}

async fn serve_public(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    origin: &str,
    leak: &str,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    while buffer.len() < 16384 && !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
        match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(count)) => buffer.extend_from_slice(&chunk[..count]),
        }
    }
    let head = String::from_utf8_lossy(&buffer).into_owned();
    let path = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let host = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default();
    requests.lock().unwrap().push((host.clone(), path.clone()));

    let page =
        |extra: &str| format!("<!doctype html><html><body><p>{MARKER}</p>{extra}</body></html>");
    let (status, reason, body) = match path.as_str() {
        "/" => (200, "OK", page("")),
        "/pixel.png" => (200, "OK", "<html><body>pixel</body></html>".to_owned()),
        "/cases/img" => (
            200,
            "OK",
            page(&format!(
                "<img src=\"http://{leak}/pixel.png\" width=\"16\" height=\"16\">"
            )),
        ),
        "/cases/fetch" => (
            200,
            "OK",
            page(&format!(
                "<script>fetch(\"http://{leak}/api\").catch(function () {{}});</script>"
            )),
        ),
        // The browser's own loopback, which a proxy setting may skip.
        "/cases/loopback" => (
            200,
            "OK",
            page(&format!(
                "<script>for (const host of [\"{origin}\", \"{}\"]) \
                 fetch(host + \"/loopback\", {{mode: \"no-cors\"}}).catch(function () {{}});</script>",
                origin.replace("127.0.0.1", "localhost")
            )),
        ),
        "/cases/iframe" => (
            200,
            "OK",
            page(&format!(
                "<iframe src=\"http://{leak}/frame\" width=\"120\" height=\"60\"></iframe>"
            )),
        ),
        "/cases/location" => (
            200,
            "OK",
            page(&format!(
                "<script>location.href = \"http://{leak}/nav\";</script>"
            )),
        ),
        // HTTPS reaches the guard as `CONNECT`; a browser that resolved and
        // dialled the internal address itself would show up as a raw TCP
        // accept on the leak listener (the handshake never matters, only the
        // connection). No certificate is needed to prove the refusal.
        "/cases/https_img" => (
            200,
            "OK",
            page(&format!(
                "<img src=\"https://{leak}/pixel.png\" width=\"16\" height=\"16\">"
            )),
        ),
        "/cases/https_fetch" => (
            200,
            "OK",
            page(&format!(
                "<script>fetch(\"https://{leak}/api\").catch(function () {{}});</script>"
            )),
        ),
        // `ws://` is absolute-form and `wss://` is `CONNECT`; both must be
        // checked like any other request. Chrome only: Obscura's WebSocket
        // support is not part of what this guard asserts (D-027).
        "/cases/ws" => (
            200,
            "OK",
            page(&format!(
                "<script>try{{var s=new WebSocket(\"ws://{leak}/socket\");s.onerror=function () {{}};}}catch (e) {{}}</script>"
            )),
        ),
        "/cases/wss" => (
            200,
            "OK",
            page(&format!(
                "<script>try{{var s=new WebSocket(\"wss://{leak}/socket\");s.onerror=function () {{}};}}catch (e) {{}}</script>"
            )),
        ),
        "/cases/rebind" => (
            200,
            "OK",
            page(&format!(
                "<img src=\"http://rebind.test:{}/pixel.png\" width=\"16\" height=\"16\">",
                origin.rsplit(':').next().unwrap_or_default()
            )),
        ),
        _ => (404, "Not Found", page("")),
    };
    let head = if path == "/cases/redirect" {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{leak}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    } else {
        format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn fetch_body(client: &BrowserClient, url: &str) -> Result<String, String> {
    let options = BrowserGetOptions {
        navigation_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    match client.get(url, options).await {
        Ok(response) => Ok(response.body),
        Err(error) => Err(error.to_string()),
    }
}

/// Load one case page and require that the internal destination was neither
/// reached nor silently skipped.
async fn assert_case_refused(client: &BrowserClient, fixture: &Fixture, case: &str) {
    let url = format!("{}/cases/{case}", fixture.origin);
    let _ = fetch_body(client, &url).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        fixture.leak_hits(),
        0,
        "case {case} reached the internal destination"
    );
    let blocked = client.take_blocked_destinations();
    assert!(
        blocked.iter().any(|host| host.as_str() == "127.0.0.2"),
        "the guard never saw case {case} (blocked: {blocked:?})"
    );
}

/// The guarded cases every browser has to pass.
async fn guarded_cases(client: &BrowserClient, fixture: &Fixture) {
    assert!(
        client.net_guard_address().is_some(),
        "the client was not launched behind the guard"
    );
    let _ = client.take_blocked_destinations();
    fixture.reset_leak_hits();

    // The allowed origin keeps working through the proxy.
    let body = fetch_body(client, &format!("{}/", fixture.origin))
        .await
        .unwrap_or_else(|error| panic!("the allowed origin did not load: {error}"));
    assert!(body.contains(MARKER), "missing fixture marker: {body}");
    assert_eq!(fixture.leak_hits(), 0);
    assert!(client.take_blocked_destinations().is_empty());

    for case in [
        "img",
        "fetch",
        "iframe",
        "location",
        "redirect",
        "https_img",
        "https_fetch",
    ] {
        assert_case_refused(client, fixture, case).await;
    }

    // DNS rebinding: the browser would dial its own answer, the guard dials the
    // address it checked. The fixture's answer proves where the request went.
    let _ = fetch_body(client, &format!("{}/cases/rebind", fixture.origin)).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        fixture.leak_hits(),
        0,
        "the rebinding name reached the internal destination"
    );
    assert!(
        fixture.matched("rebind.test", "/pixel.png"),
        "the guard did not dial the checked address for rebind.test"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn obscura_sends_every_request_through_the_guard() {
    let Some(path) = obscura_binary() else {
        eprintln!("Obscura unavailable; set RUSTSCRAPLING_OBSCURA_PATH for this E2E");
        return;
    };
    let fixture = Fixture::start().await;

    // Control: without the guard the internal fixture is reachable, so the
    // guarded "0 connections" assertions below are not vacuous.
    let mut control = ObscuraOptions::new(path.clone());
    control.allow_private_network = true;
    let client = BrowserClient::launch_obscura(control)
        .await
        .unwrap_or_else(|error| panic!("launch unguarded Obscura: {error}"));
    let _ = fetch_body(&client, &format!("http://{}/control", fixture.leak)).await;
    let control_hits = fixture.leak_hits();
    let _ = client.shutdown().await;
    assert!(
        control_hits >= 1,
        "the unguarded browser never reached the internal fixture"
    );

    let mut options = ObscuraOptions::new(path);
    options.net_guard = Some(fixture.guard());
    let client = BrowserClient::launch_obscura(options)
        .await
        .unwrap_or_else(|error| panic!("launch guarded Obscura: {error}"));
    guarded_cases(&client, &fixture).await;
    let _ = client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn lightpanda_sends_every_request_through_the_guard() {
    let Some(path) = std::env::var_os("RUSTSCRAPLING_LIGHTPANDA_PATH").map(PathBuf::from) else {
        eprintln!("Lightpanda unavailable; set RUSTSCRAPLING_LIGHTPANDA_PATH for this E2E");
        return;
    };
    let fixture = Fixture::start().await;
    let client = BrowserClient::launch_lightpanda(LightpandaOptions::new(&path))
        .await
        .unwrap_or_else(|error| panic!("launch unguarded Lightpanda: {error}"));
    let _ = fetch_body(&client, &format!("http://{}/control", fixture.leak)).await;
    let control_hits = fixture.leak_hits();
    let _ = client.shutdown().await;
    assert!(
        control_hits >= 1,
        "the unguarded browser never reached the internal fixture"
    );
    fixture.reset_leak_hits();

    // A page on an allowed name may not reach the machine's own loopback, which
    // proxy settings often exempt.
    let reached_loopback =
        || fixture.matched("127.0.0.1", "/loopback") || fixture.matched("localhost", "/loopback");
    let client = BrowserClient::launch_lightpanda(LightpandaOptions::new(&path))
        .await
        .unwrap();
    let _ = fetch_body(&client, &format!("{}/cases/loopback", fixture.origin)).await;
    let _ = client.shutdown().await;
    assert!(reached_loopback(), "the loopback case sends no request");
    fixture.requests.lock().unwrap().clear();
    let mut options = LightpandaOptions::new(&path);
    options.net_guard = Some(fixture.guard_allowing(&["rebind.test"]));
    let client = BrowserClient::launch_lightpanda(options).await.unwrap();
    let url = format!("http://rebind.test:{}/cases/loopback", fixture.port);
    let _ = fetch_body(&client, &url).await;
    let _ = client.shutdown().await;
    assert!(fixture.matched("rebind.test", "/cases/loopback"));
    assert!(!reached_loopback(), "loopback was reached past the guard");

    let mut options = LightpandaOptions::new(path);
    options.net_guard = Some(fixture.guard());
    let client = BrowserClient::launch_lightpanda(options)
        .await
        .unwrap_or_else(|error| panic!("launch guarded Lightpanda: {error}"));
    for case in ["fetch", "location", "redirect", "https_fetch", "ws", "wss"] {
        assert_case_refused(&client, &fixture, case).await;
    }
    // Lightpanda renders nothing, so it requests neither images nor frames;
    // the guard has nothing to see, and nothing may leave around it either.
    for case in ["img", "iframe", "https_img"] {
        let _ = fetch_body(&client, &format!("{}/cases/{case}", fixture.origin)).await;
    }
    // The guard, not the browser, resolves and dials the name.
    let body = fetch_body(&client, &format!("http://rebind.test:{}/", fixture.port))
        .await
        .unwrap_or_else(|error| panic!("the checked name did not load: {error}"));
    assert!(body.contains(MARKER), "missing fixture marker: {body}");
    assert_eq!(fixture.leak_hits(), 0);
    let _ = client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a real Chrome binary (RUSTSCRAPLING_CHROME_FOR_TESTING)"]
async fn chrome_sends_every_request_through_the_guard() {
    let Some(chrome) = chrome_binary() else {
        eprintln!("Chrome unavailable; set RUSTSCRAPLING_CHROME_FOR_TESTING for this E2E");
        return;
    };
    let fixture = Fixture::start().await;
    // Chrome resolves the name itself unless the proxy takes it over.
    let resolver_rules = "--host-resolver-rules=MAP rebind.test 127.0.0.2".to_owned();

    let mut control = LaunchOptions::new(chrome.clone());
    control.extra_args.push(resolver_rules.clone());
    let client = BrowserClient::launch(control)
        .await
        .unwrap_or_else(|error| panic!("launch unguarded Chrome: {error}"));
    let _ = fetch_body(&client, &format!("http://{}/control", fixture.leak)).await;
    let literal_hits = fixture.leak_hits();
    fixture.reset_leak_hits();
    let _ = fetch_body(
        &client,
        &format!("http://rebind.test:{}/control", fixture.port),
    )
    .await;
    let rebound_hits = fixture.leak_hits();
    let _ = client.shutdown().await;
    assert!(
        literal_hits >= 1,
        "the unguarded browser never reached the internal literal address"
    );
    assert!(
        rebound_hits >= 1,
        "the unguarded browser never resolved rebind.test to the internal address"
    );

    let mut options = LaunchOptions::new(chrome);
    options.extra_args.push(resolver_rules);
    options.net_guard = Some(fixture.guard());
    let client = BrowserClient::launch(options)
        .await
        .unwrap_or_else(|error| panic!("launch guarded Chrome: {error}"));
    guarded_cases(&client, &fixture).await;
    // WebSocket: `ws://` arrives as an absolute-form request, `wss://` as a
    // `CONNECT`. Both are refusals, so no socket server is needed.
    for case in ["ws", "wss"] {
        assert_case_refused(&client, &fixture, case).await;
    }
    let _ = client.shutdown().await;
}
