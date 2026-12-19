use super::*;

fn path(name: &str) -> Option<PathBuf> {
    Some(PathBuf::from(name))
}

#[test]
fn a_pinned_engine_is_used_alone() {
    for lane in [
        lane_for(
            None,
            None,
            Some("ws://127.0.0.1:9222/devtools/browser/x".into()),
            path("/lightpanda"),
            path("/obscura"),
            path("/chrome"),
        ),
        lane_for(
            path("/chrome"),
            None,
            None,
            path("/lightpanda"),
            path("/obscura"),
            path("/chrome"),
        ),
        lane_for(
            None,
            path("/obscura"),
            None,
            path("/lightpanda"),
            path("/obscura"),
            path("/chrome"),
        ),
    ] {
        let lane = lane.expect("an explicit engine is a lane");
        assert!(lane.fallback.is_none(), "{lane:?}");
    }
}

#[test]
fn the_default_lane_ladders_obscura_onto_chrome() {
    let lane = lane_for(None, None, None, None, path("/obscura"), path("/chrome"))
        .expect("both engines are installed");
    assert_eq!(lane.primary.label(), "obscura");
    assert_eq!(
        lane.fallback.as_ref().map(BrowserSource::label),
        Some("chrome")
    );
    let single = lane_for(None, None, None, None, None, path("/chrome"))
        .expect("Chrome alone is still a lane");
    assert_eq!(single.primary.label(), "chrome");
    assert!(single.fallback.is_none());
    assert!(lane_for(None, None, None, None, None, None).is_none());
}

#[test]
fn an_opted_in_lightpanda_leads_and_chrome_stands_behind_it() {
    let lane = lane_for(
        None,
        None,
        None,
        path("/lightpanda"),
        path("/obscura"),
        path("/chrome"),
    )
    .expect("the configured engines are a lane");
    assert_eq!(lane.primary.label(), "lightpanda");
    assert_eq!(
        lane.fallback.as_ref().map(BrowserSource::label),
        Some("chrome")
    );
    let alone = lane_for(None, None, None, path("/lightpanda"), None, None)
        .expect("Lightpanda alone is still a lane");
    assert_eq!(alone.primary.label(), "lightpanda");
    assert!(alone.fallback.is_none());
}

/// A local page that answers after `delay`, counting overlapping requests.
async fn slow_site(delay: std::time::Duration) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let active = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = Arc::clone(&peak);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (peak, active) = (Arc::clone(&seen), Arc::clone(&active));
            tokio::spawn(async move {
                let mut buffer = [0u8; 2048];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let page = String::from_utf8_lossy(&buffer[..read]).starts_with("GET /page");
                let body = if page {
                    use std::sync::atomic::Ordering::SeqCst;
                    let now = active.fetch_add(1, SeqCst) + 1;
                    peak.fetch_max(now, SeqCst);
                    tokio::time::sleep(delay).await;
                    active.fetch_sub(1, SeqCst);
                    format!(
                        "<html><body><article><p>{}</p></article></body></html>",
                        "A page served slowly to measure overlap. ".repeat(10)
                    )
                } else {
                    String::new()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    (base, peak)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_browser_pool_serves_overlapping_requests_in_parallel() {
    let chrome = PathBuf::from(
        std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
            .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
    );
    let delay = std::time::Duration::from_millis(1500);
    for (size, expected_peak) in [(1, 1), (3, 3)] {
        let (base, peak) = slow_site(delay).await;
        let backend = CdpBackend::with_pool(
            BrowserSource::Chrome(chrome.clone()),
            None,
            None,
            PageWait::default(),
            None,
            false,
            size,
        );
        let fetches: Vec<_> = (0..3)
            .map(|index| {
                let backend = Arc::clone(&backend);
                let url = format!("{base}/page{index}");
                tokio::spawn(async move { backend.fetch(&url, false).await })
            })
            .collect();
        for fetch in fetches {
            let page = fetch.await.unwrap().expect("every request gets its page");
            assert_eq!(page.status, 200);
        }
        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            expected_peak,
            "pool of {size}"
        );
        backend.shutdown().await;
    }
}

#[cfg(target_os = "linux")]
#[test]
fn the_process_tree_counts_children_memory() {
    let mut child = std::process::Command::new("sleep")
        .arg("5")
        .spawn()
        .unwrap();
    let alone = process_tree_rss(child.id()).unwrap();
    let tree = process_tree_rss(std::process::id()).unwrap();
    child.kill().unwrap();
    let _ = child.wait();
    assert!(alone > 0, "a live child has resident memory");
    // This process's tree holds the child as well as itself.
    assert!(tree > alone);
    assert_eq!(process_tree_rss(u32::MAX), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_browser_over_the_memory_limit_is_replaced_before_the_next_request() {
    let chrome = PathBuf::from(
        std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
            .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
    );
    let (base, _) = slow_site(std::time::Duration::ZERO).await;
    let backend = CdpBackend::with_pool(
        BrowserSource::Chrome(chrome),
        None,
        None,
        PageWait::default(),
        None,
        false,
        1,
    );
    let pid = || async {
        backend.headless[0]
            .lock()
            .await
            .client
            .as_ref()
            .and_then(BrowserClient::process_id)
    };
    backend
        .fetch(&format!("{base}/page1"), false)
        .await
        .unwrap();
    let first = pid().await.expect("a launched browser");
    backend
        .fetch(&format!("{base}/page2"), false)
        .await
        .unwrap();
    assert_eq!(
        pid().await,
        Some(first),
        "under the limit the browser stays"
    );
    // Any running Chrome is over one byte.
    backend
        .recycle_bytes
        .store(1, std::sync::atomic::Ordering::Relaxed);
    let page = backend
        .fetch(&format!("{base}/page3"), false)
        .await
        .unwrap();
    assert_eq!(page.status, 200);
    let second = pid().await.expect("a relaunched browser");
    assert_ne!(second, first, "the grown browser was replaced");
    assert!(
        !std::path::Path::new(&format!("/proc/{first}")).exists(),
        "the replaced browser exited"
    );
    backend.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires an explicitly configured Chrome for Testing binary"]
async fn a_prewarmed_chrome_is_reused_without_launching_a_second_process() {
    let chrome = PathBuf::from(
        std::env::var_os("RUSTSCRAPLING_CHROME_FOR_TESTING")
            .expect("set RUSTSCRAPLING_CHROME_FOR_TESTING to an existing Chrome binary"),
    );
    let (base, _) = slow_site(std::time::Duration::ZERO).await;
    let backend = CdpBackend::with_pool(
        BrowserSource::Chrome(chrome),
        None,
        None,
        PageWait::default(),
        None,
        false,
        2,
    );
    backend.warm_up_chrome();
    // A fetch arriving while warmup is still launching slot 0 must wait
    // for slot 0 instead of spawning a duplicate Chrome in slot 1.
    let page = backend
        .fetch(&format!("{base}/page1"), false)
        .await
        .unwrap();
    assert_eq!(page.status, 200);
    assert!(
        backend.headless[0].lock().await.client.is_some(),
        "slot 0 should hold the pre-warmed Chrome"
    );
    assert!(
        backend.headless[1].lock().await.client.is_none(),
        "a second Chrome must not have launched while slot 0 was warming"
    );
    backend.shutdown().await;
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

async fn mock_cdp_ws_server(connections: Arc<std::sync::atomic::AtomicUsize>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let connections = Arc::clone(&connections);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let key = req
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| v.trim().to_owned())
                    })
                    .unwrap_or_default();
                let accept_input = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                let accept = base64_encode(&sha1_digest(accept_input.as_bytes()));
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                if stream.write_all(resp.as_bytes()).await.is_ok() {
                    connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    // Hold connection open until peer closes.
                    let mut drain = [0u8; 256];
                    while matches!(stream.read(&mut drain).await, Ok(n) if n > 0) {}
                }
            });
        }
    });
    format!("ws://{addr}/devtools/browser/mock")
}

#[tokio::test]
async fn idle_browser_is_reaped_and_relaunched_on_next_request() {
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let endpoint = mock_cdp_ws_server(Arc::clone(&connections)).await;
    let backend = CdpBackend::with_pool(
        BrowserSource::Endpoint(endpoint),
        None,
        None,
        PageWait::default(),
        None,
        false,
        1,
    );
    backend
        .idle_timeout_ms
        .store(80, std::sync::atomic::Ordering::Relaxed);

    // First lease connects and occupies slot 0.
    {
        let lease = backend.lease(false).await.expect("initial lease");
        assert!(lease.is_some());
    }
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(backend.headless[0].lock().await.client.is_some());
    assert_eq!(backend.idle_stats(), (0, 0));

    // Before idle timeout expires, reap_idle does nothing.
    assert_eq!(backend.reap_idle().await, 0);

    // After idle timeout expires, reap_idle closes the idle browser.
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    assert_eq!(backend.reap_idle().await, 1);
    assert!(backend.headless[0].lock().await.client.is_none());
    assert_eq!(backend.idle_stats(), (1, 0));

    // Next request relaunches transparently and records the idle relaunch.
    {
        let lease = backend.lease(false).await.expect("relaunch lease");
        assert!(lease.is_some());
    }
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(backend.idle_stats(), (1, 1));
    backend.shutdown().await;
}

async fn read_ws_text_frame(stream: &mut tokio::net::TcpStream) -> Option<String> {
    use tokio::io::AsyncReadExt;
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).await.ok()?;
    let opcode = head[0] & 0x0F;
    if opcode == 0x8 {
        return None;
    }
    let masked = (head[1] & 0x80) != 0;
    let mut len = (head[1] & 0x7F) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext).await.ok()?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext).await.ok()?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m).await.ok()?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await.ok()?;
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    String::from_utf8(payload).ok()
}

async fn write_ws_text_frame(stream: &mut tokio::net::TcpStream, text: &str) {
    use tokio::io::AsyncWriteExt;
    let bytes = text.as_bytes();
    let mut frame = Vec::with_capacity(bytes.len() + 4);
    frame.push(0x81);
    if bytes.len() < 126 {
        frame.push(bytes.len() as u8);
    } else {
        frame.push(126);
        frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    }
    frame.extend_from_slice(bytes);
    let _ = stream.write_all(&frame).await;
}

/// Mock CDP WebSocket server that emits a Cloudflare 403 challenge
/// `Network.responseReceived` event on `Page.navigate` and immediately
/// drops the connection mid-response (simulating Obscura EOF/crash, #149).
async fn mock_cdp_cf_disconnect_server() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let key = req
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("sec-websocket-key")
                            .then(|| v.trim().to_owned())
                    })
                    .unwrap_or_default();
                let accept_input = format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
                let accept = base64_encode(&sha1_digest(accept_input.as_bytes()));
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                if stream.write_all(resp.as_bytes()).await.is_err() {
                    return;
                }
                while let Some(text) = read_ws_text_frame(&mut stream).await {
                    let Ok(msg) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    let id = msg.get("id").and_then(serde_json::Value::as_u64);
                    let method = msg
                        .get("method")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    match method {
                        "Target.createTarget" => {
                            let reply = serde_json::json!({
                                "id": id,
                                "result": {"targetId": "target-cf-1"}
                            });
                            write_ws_text_frame(&mut stream, &reply.to_string()).await;
                        }
                        "Target.attachToTarget" => {
                            let reply = serde_json::json!({
                                "id": id,
                                "result": {"sessionId": "session-cf-1"}
                            });
                            write_ws_text_frame(&mut stream, &reply.to_string()).await;
                        }
                        "Page.navigate" => {
                            let url = msg
                                .pointer("/params/url")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("https://stackoverflow.com/");
                            let event = serde_json::json!({
                                "method": "Network.responseReceived",
                                "sessionId": "session-cf-1",
                                "params": {
                                    "requestId": "req-cf-1",
                                    "type": "Document",
                                    "response": {
                                        "url": url,
                                        "status": 403,
                                        "headers": {
                                            "server": "cloudflare",
                                            "cf-mitigated": "challenge",
                                            "cf-ray": "8abc1234-NRT",
                                            "content-type": "text/html"
                                        }
                                    }
                                }
                            });
                            write_ws_text_frame(&mut stream, &event.to_string()).await;
                            // Drop connection abruptly mid-response without answering Page.navigate.
                            let _ = stream.shutdown().await;
                            return;
                        }
                        _ => {
                            let reply = serde_json::json!({"id": id, "result": {}});
                            write_ws_text_frame(&mut stream, &reply.to_string()).await;
                        }
                    }
                }
            });
        }
    });
    format!("ws://{addr}/devtools/browser/mock-cf-drop")
}

struct MockChromeBackend {
    cloudflare_calls: Arc<std::sync::atomic::AtomicUsize>,
    plain_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl BrowserBackend for MockChromeBackend {
    fn fetch<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.plain_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(FetchResponse::new(
                200,
                url.to_owned(),
                vec![("content-type".into(), "text/html".into())],
                format!(
                    "<html><body><main>{}</main></body></html>",
                    "Plain fallback content. ".repeat(15)
                )
                .into_bytes(),
                FetchTier::Browser,
            )
            .with_protocol("CDP"))
        })
    }

    fn fetch_cloudflare<'a>(&'a self, url: &'a str, _headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.cloudflare_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(FetchResponse::new(
                200,
                url.to_owned(),
                vec![("content-type".into(), "text/html".into())],
                format!(
                    "<html><body><main>{}</main></body></html>",
                    "Chrome cleared Cloudflare challenge on Stack Overflow. ".repeat(12)
                )
                .into_bytes(),
                FetchTier::Browser,
            )
            .with_protocol("CDP"))
        })
    }
}

#[tokio::test]
async fn mid_challenge_cdp_disconnect_classifies_as_cloudflare_waf_and_falls_back_to_chrome() {
    let endpoint = mock_cdp_cf_disconnect_server().await;
    let url = "https://stackoverflow.com/questions/149";

    // (a) Single CdpBackend classifies the mid-challenge disconnect as Blocked(Cloudflare).
    let primary = CdpBackend::with_pool(
        BrowserSource::Endpoint(endpoint.clone()),
        None,
        None,
        PageWait::default(),
        None,
        false,
        1,
    );
    let err = primary
        .fetch(url, false)
        .await
        .expect_err("mid-challenge disconnect must return typed Blocked error");
    assert_eq!(err.kind, FetchErrorKind::Blocked, "got: {err:?}");
    assert_eq!(err.status, Some(403), "got: {err:?}");
    assert_eq!(
        err.waf_vendor,
        Some(rustscrapling_fetch::WafVendor::Cloudflare),
        "got: {err:?}"
    );
    primary.shutdown().await;

    // (b) BrowserLadder falls back to Chrome via fetch_cloudflare when available.
    let obscura_sim = CdpBackend::with_pool(
        BrowserSource::Endpoint(endpoint),
        None,
        None,
        PageWait::default(),
        None,
        false,
        1,
    );
    let cf_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let plain_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let chrome = Arc::new(MockChromeBackend {
        cloudflare_calls: Arc::clone(&cf_calls),
        plain_calls: Arc::clone(&plain_calls),
    });
    let ladder = BrowserLadder::with_fallback(obscura_sim.clone(), "obscura", chrome, "chrome");
    let page = ladder
        .fetch(url, false)
        .await
        .expect("BrowserLadder must fall back to Chrome on Cloudflare mid-response drop");
    assert_eq!(page.status, 200);
    assert_eq!(
        cf_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "Chrome must be invoked via fetch_cloudflare"
    );
    assert_eq!(plain_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(
        page.protocol.as_deref(),
        Some("CDP; fallback=chrome; reason=blocked; status=403")
    );
    obscura_sim.shutdown().await;
}

#[test]
fn browser_waf_config_maps_all_six_vendors_to_per_vendor_strategies() {
    for vendor in WafVendor::ALL {
        let (browser_vendor, strategy) = browser_waf_config(vendor);
        assert_eq!(browser_vendor.as_str(), vendor.as_str());
        assert_eq!(
            strategy.run_cloudflare_solver,
            vendor == WafVendor::Cloudflare
        );
        assert_eq!(
            strategy.challenge_settle_timeout_ms,
            vendor.strategy().challenge_settle_timeout_ms
        );
        assert_eq!(strategy.passive_wait_ms, vendor.strategy().passive_wait_ms);
        assert_eq!(
            strategy.max_settle_cycles,
            vendor.strategy().max_settle_cycles
        );
        assert_eq!(
            infer_waf_vendor_from_message(&format!(
                "{} WAF challenge/block remained unresolved",
                vendor.as_str()
            )),
            Some(vendor)
        );
    }
}

#[test]
fn get_options_scales_navigation_timeout_beyond_30s() {
    let backend = CdpBackend::with_pool(
        BrowserSource::Endpoint("ws://127.0.0.1:9222/devtools/browser/test".into()),
        None,
        None,
        PageWait::default(),
        None,
        false,
        1,
    );
    let opts = backend.get_options(false, std::time::Duration::from_secs(120));
    assert_eq!(opts.navigation_timeout, std::time::Duration::from_secs(120));
}

#[test]
fn redirect_loop_detection_and_canonical_retry_helpers_handle_cdp_errors() {
    assert!(is_redirect_loop_error(
        "protocol error -32000: Network error: Too many redirects: https://gigazine.net/news/"
    ));
    assert!(is_redirect_loop_error(
        "navigation failed: net::ERR_TOO_MANY_REDIRECTS"
    ));
    assert!(!is_redirect_loop_error("timeout waiting for load event"));

    assert_eq!(
        canonical_redirect_retry_url("https://gigazine.net/news/").as_deref(),
        Some("https://gigazine.net/news")
    );
    assert_eq!(
        canonical_redirect_retry_url("https://gigazine.net/news/?utm_source=x#top").as_deref(),
        Some("https://gigazine.net/news/")
    );
    assert_eq!(canonical_redirect_retry_url("https://gigazine.net/"), None);

    assert_eq!(
        canonical_origin_root_url("https://gigazine.net/news/").as_deref(),
        Some("https://gigazine.net/")
    );
    assert_eq!(canonical_origin_root_url("https://gigazine.net/"), None);

    let err = redirect_loop_error("https://gigazine.net/news/");
    assert_eq!(err.kind, FetchErrorKind::Transport);
    assert!(err.message.contains("redirect loop"), "{}", err.message);
    assert!(!err.message.contains("-32000"), "{}", err.message);
    assert!(
        err.hint.contains("https://gigazine.net/"),
        "hint should suggest canonical root: {}",
        err.hint
    );
    assert!(
        err.hint.contains("--no-redirects"),
        "hint should mention --no-redirects: {}",
        err.hint
    );
    assert_eq!(err.final_url.as_deref(), Some("https://gigazine.net/news/"));
}

#[test]
fn bench_browser_adapter_400kb_response_conversion() {
    use std::collections::BTreeMap;
    use std::hint::black_box;
    use std::time::Instant;

    let section = "<section class=\"article\"><h2>Benchmark Heading</h2>\
        <p>RustScrapling browser adapter converts 400KB CDP HTML responses into FetchResponse \
        without redundant allocations or cloning.</p></section>\n";
    let mut template_html = String::with_capacity(410 * 1024);
    template_html.push_str("<!DOCTYPE html><html><head><title>Bench</title></head><body><main>");
    while template_html.len() < 400 * 1024 {
        template_html.push_str(section);
    }
    template_html.push_str("</main></body></html>");

    let mut template_headers = BTreeMap::new();
    template_headers.insert(
        "content-type".to_owned(),
        "text/html; charset=utf-8".to_owned(),
    );
    template_headers.insert("server".to_owned(), "cloudflare".to_owned());
    template_headers.insert("cf-ray".to_owned(), "8a1b2c3d4e5f-NRT".to_owned());
    template_headers.insert("content-length".to_owned(), template_html.len().to_string());

    let source = BrowserSource::Chrome(PathBuf::from("/usr/bin/google-chrome"));
    let iters = 200usize;
    let t0 = Instant::now();
    let mut total_bytes = 0usize;
    for _ in 0..iters {
        let headers = template_headers.clone();
        let body = template_html.clone();
        let (status, headers_vec, body_bytes) =
            verify_browser_response(&source, Some(200), headers, body).expect("valid response");
        let resp = finalize_browser_response(
            status,
            "https://www.example.com/articles/perf".to_owned(),
            headers_vec,
            body_bytes,
            FetchTier::Browser,
            Vec::new(),
            vec![rustscrapling_browser::PerformedAction {
                kind: rustscrapling_browser::PerformedActionKind::Consent,
                target: "#accept-cookies".to_owned(),
            }],
            None,
            None,
        )
        .expect("fetch response");
        total_bytes += black_box(resp.body.len());
    }
    let elapsed = t0.elapsed();

    // Also time error-classification string helpers (10,000 calls).
    let err_iters = 10_000usize;
    let t1 = Instant::now();
    let mut err_hits = 0usize;
    for i in 0..err_iters {
        let msg = if i.is_multiple_of(2) {
            "CDP error -32000: Network error: Too many redirects (Cloudflare)"
        } else {
            "navigation timed out waiting for Page.loadEventFired"
        };
        if is_redirect_loop_error(black_box(msg)) {
            err_hits += 1;
        }
        if infer_waf_vendor_from_message(black_box(msg)).is_some() {
            err_hits += 1;
        }
    }
    let err_elapsed = t1.elapsed();

    eprintln!(
        "=== browser_adapter 400KB response conversion ({iters}x): {:.3} ms ({:.3} us/iter, bytes={}) ===",
        elapsed.as_secs_f64() * 1e3,
        elapsed.as_secs_f64() * 1e6 / iters as f64,
        total_bytes / iters
    );
    eprintln!(
        "=== browser_adapter error classifiers ({err_iters}x): {:.3} ms (hits={err_hits}) ===",
        err_elapsed.as_secs_f64() * 1e3
    );
    assert_eq!(total_bytes, iters * template_html.len());
    assert_eq!(err_hits, err_iters);
}

#[tokio::test]
async fn a_headed_window_is_reaped_before_the_headless_browser() {
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let endpoint = mock_cdp_ws_server(Arc::clone(&connections)).await;
    let backend = CdpBackend::with_pool(
        BrowserSource::Endpoint(endpoint),
        None,
        None,
        PageWait::default(),
        None,
        false,
        1,
    );
    drop(backend.lease(false).await.expect("headless lease"));
    drop(backend.lease(true).await.expect("headed lease"));
    backend
        .headed_idle_timeout_ms
        .store(20, std::sync::atomic::Ordering::Relaxed);
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    assert_eq!(backend.reap_idle().await, 1);
    assert!(backend.headed.lock().await.client.is_none());
    assert!(backend.headless[0].lock().await.client.is_some());
    backend.shutdown().await;
}
