//! Bridges the low-level CDP browser to the shared tiered fetch policy.
//! The default browser Page/FrameManager abstraction is never instantiated.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rustscrapling_browser::{
    BrowserClient, BrowserGetOptions, InitScript, LaunchOptions, ObscuraOptions,
};
use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, BrowserLadder, FetchError, FetchErrorKind, FetchResponse,
    FetchTier,
};
use tokio::sync::Mutex;

/// Where the CDP browser comes from.
#[derive(Debug, Clone)]
enum BrowserSource {
    /// An externally managed browser; the caller owns its lifetime.
    Endpoint(String),
    /// `obscura serve`, launched and stopped by this process.
    Obscura(PathBuf),
    /// Chrome/Chromium with a private temporary profile.
    Chrome(PathBuf),
}

impl BrowserSource {
    /// The name this engine carries in a `fallback=…` note.
    fn label(&self) -> &'static str {
        match self {
            Self::Endpoint(_) => "cdp",
            Self::Obscura(_) => "obscura",
            Self::Chrome(_) => "chrome",
        }
    }
}

/// The engines a fetch may use, in the order they are tried.
#[derive(Debug, Clone)]
struct Lane {
    primary: BrowserSource,
    /// A second engine, tried once when the primary is refused, too thin or
    /// cannot start. Absent when one engine is all the deployment has.
    fallback: Option<BrowserSource>,
}

/// Explicit choices win in the order `--cdp-url`, `--obscura-path`,
/// `--chrome-path`, and are used alone: a caller who names an engine gets that
/// engine. Without one, Obscura (`RUSTSCRAPLING_OBSCURA_PATH` or `PATH`) is
/// preferred over a discovered Chrome/Chromium, which stays as the fallback
/// browser behind [`BrowserLadder`] so a refused or unstartable Obscura page
/// still arrives.
fn lane_sources(
    chrome_path: Option<PathBuf>,
    obscura_path: Option<PathBuf>,
    endpoint: Option<String>,
) -> Option<Lane> {
    lane_for(
        chrome_path,
        obscura_path,
        endpoint,
        obscura_executable(),
        chrome_executable(),
    )
}

/// [`lane_sources`] with the environment's engines passed in, so the default
/// policy is testable without touching the deployment.
fn lane_for(
    chrome_path: Option<PathBuf>,
    obscura_path: Option<PathBuf>,
    endpoint: Option<String>,
    obscura: Option<PathBuf>,
    chrome: Option<PathBuf>,
) -> Option<Lane> {
    if let Some(url) = endpoint {
        return Some(Lane {
            primary: BrowserSource::Endpoint(url),
            fallback: None,
        });
    }
    if let Some(path) = obscura_path {
        return Some(Lane {
            primary: BrowserSource::Obscura(path),
            fallback: None,
        });
    }
    if let Some(path) = chrome_path {
        return Some(Lane {
            primary: BrowserSource::Chrome(path),
            fallback: None,
        });
    }
    match (obscura, chrome) {
        (Some(primary), Some(fallback)) => Some(Lane {
            primary: BrowserSource::Obscura(primary),
            fallback: Some(BrowserSource::Chrome(fallback)),
        }),
        (Some(primary), None) => Some(Lane {
            primary: BrowserSource::Obscura(primary),
            fallback: None,
        }),
        (None, Some(primary)) => Some(Lane {
            primary: BrowserSource::Chrome(primary),
            fallback: None,
        }),
        (None, None) => None,
    }
}

/// The browser backends one CLI command uses, in the order they are tried.
///
/// The ladder decision itself lives in `rustscrapling-fetch`; this type only
/// owns the launched engines so a command can close them inside its runtime.
pub struct BrowserLane {
    backend: Arc<dyn BrowserBackend>,
    launched: Vec<Arc<CdpBackend>>,
}

impl BrowserLane {
    /// Build the configured browsers. `None` means the deployment has no
    /// browser at all; callers keep their typed "browser unavailable" error.
    /// `init_script` is the already-validated upstream `init_script`: every
    /// page either engine opens runs it before the page's own scripts.
    pub fn open(
        chrome_path: Option<PathBuf>,
        obscura_path: Option<PathBuf>,
        endpoint: Option<String>,
        proxy: Option<String>,
        init_script: Option<InitScript>,
    ) -> Option<Arc<Self>> {
        let lane = lane_sources(chrome_path, obscura_path, endpoint)?;
        let primary =
            CdpBackend::with_source(lane.primary.clone(), proxy.clone(), init_script.clone());
        let mut launched = vec![Arc::clone(&primary)];
        let backend: Arc<dyn BrowserBackend> = match lane.fallback {
            Some(source) => {
                let fallback = CdpBackend::with_source(source.clone(), proxy, init_script);
                launched.push(Arc::clone(&fallback));
                BrowserLadder::with_fallback(
                    primary,
                    lane.primary.label(),
                    fallback,
                    source.label(),
                )
            }
            None => primary,
        };
        Some(Arc::new(Self { backend, launched }))
    }

    /// The backend to hand to [`rustscrapling_fetch::Fetcher::with_browser`].
    pub fn backend(&self) -> Arc<dyn BrowserBackend> {
        Arc::clone(&self.backend)
    }

    /// Eagerly launch and probe the primary headless browser so the first
    /// request after daemon startup does not pay cold-start latency or hit an
    /// uninitialized renderer.
    pub async fn warmup(&self) -> Result<(), FetchError> {
        if let Some(primary) = self.launched.first() {
            primary.warmup().await?;
        }
        Ok(())
    }

    /// Close every browser this lane launched, inside the runtime that owns it.
    pub async fn shutdown(&self) {
        for backend in &self.launched {
            backend.shutdown().await;
        }
    }
}

/// Short settle delay before retrying once when the very first navigation on a
/// freshly launched browser returns a thin HTML shell.
const COLD_START_THIN_SETTLE: Duration = Duration::from_millis(250);
/// Minimum visible text characters expected from a hydrated HTML document
/// (matches `rustscrapling-fetch`'s `MIN_USEFUL_TEXT`).
const MIN_USEFUL_HTML_TEXT: usize = 120;

pub struct CdpBackend {
    source: BrowserSource,
    proxy: Option<String>,
    /// Upstream `init_script`, applied to every page either engine opens.
    init_script: Option<InitScript>,
    headless: Mutex<Option<BrowserClient>>,
    headed: Mutex<Option<BrowserClient>>,
    /// True after a fresh headless browser is launched until its first real
    /// navigation completes, enabling one cold-start thin-body retry.
    first_navigation: AtomicBool,
}

impl CdpBackend {
    fn with_source(
        source: BrowserSource,
        proxy: Option<String>,
        init_script: Option<InitScript>,
    ) -> Arc<Self> {
        Arc::new(Self {
            source,
            proxy,
            init_script,
            headless: Mutex::new(None),
            headed: Mutex::new(None),
            first_navigation: AtomicBool::new(true),
        })
    }

    /// Launch the headless browser and exercise one `open_page` + `close`
    /// cycle so CDP target creation and the renderer are warm before the first
    /// real request arrives.
    pub async fn warmup(&self) -> Result<(), FetchError> {
        let guard = self.ensure_browser(false).await?;
        let client = guard.as_ref().expect("initialized browser");
        let page = client
            .open_page(false)
            .await
            .map_err(|e| failed(&format!("CDP warmup could not open a page: {e}")))?;
        if let Some(settings) = &self.get_options(false).settings {
            let _ = page.apply_settings(settings).await;
        }
        let _ = page.close().await;
        Ok(())
    }

    /// Close every browser this backend launched, inside the runtime that owns
    /// it. Relying on `Drop` at process exit left throwaway profiles behind,
    /// because the drop runs after the runtime and its child handles are gone.
    pub async fn shutdown(&self) {
        for slot in [&self.headless, &self.headed] {
            if let Some(client) = slot.lock().await.take() {
                let _ = client.shutdown().await;
            }
        }
    }

    async fn ensure_browser(
        &self,
        headed: bool,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<BrowserClient>>, FetchError> {
        let slot = if headed { &self.headed } else { &self.headless };
        let mut guard = slot.lock().await;
        // A browser that died (crash, OOM kill) stays dead: without this a
        // long-lived daemon failed every later browser request until restart.
        // The dead client is shut down first so its throwaway profile goes.
        if guard.as_ref().is_some_and(BrowserClient::is_disconnected) {
            if let Some(dead) = guard.take() {
                let _ = dead.shutdown().await;
            }
        }
        if guard.is_none() {
            let client = match &self.source {
                BrowserSource::Endpoint(url) => BrowserClient::connect(url)
                    .await
                    .map(|client| client.with_init_script(self.init_script.clone())),
                BrowserSource::Obscura(path) => {
                    if headed {
                        // Obscura has no visible window; a second launch would
                        // only repeat the headless attempt.
                        return Err(failed("Obscura has no headed mode"));
                    }
                    let mut launch = ObscuraOptions::new(path);
                    launch.proxy = self.proxy.clone();
                    launch.init_script = self.init_script.clone();
                    BrowserClient::launch_obscura(launch).await
                }
                BrowserSource::Chrome(path) => {
                    let mut launch = LaunchOptions::new(path);
                    launch.headless = !headed;
                    launch.proxy = self.proxy.clone();
                    launch.extra_args = rustscrapling_browser::upstream_launch_args(!headed);
                    launch.init_script = self.init_script.clone();
                    BrowserClient::launch(launch).await
                }
            }
            .map_err(|e| failed(&format!("Could not initialize CDP browser: {e}")))?;
            if !headed {
                self.first_navigation.store(true, Ordering::Release);
            }
            *guard = Some(client);
        }
        Ok(guard)
    }
}

fn failed(message: &str) -> FetchError {
    FetchError {
        kind: FetchErrorKind::Browser,
        message: message.into(),
        hint: "Check --obscura-path, --chrome-path, --cdp-url, proxy, and browser permissions"
            .into(),
        status: None,
    }
}

impl CdpBackend {
    /// Upstream StealthyFetcher defaults: Google referrer, 30 s navigation,
    /// and — for browsers launched here (not attached via CDP) — the
    /// headless UA fix and a 1920x1080 viewport.
    fn get_options(&self, headed: bool) -> BrowserGetOptions {
        let settings = match self.source {
            BrowserSource::Endpoint(_) => None,
            BrowserSource::Obscura(_) | BrowserSource::Chrome(_) => {
                Some(rustscrapling_browser::PageSettings {
                    headless: !headed,
                    viewport: Some((1920, 1080)),
                    ..Default::default()
                })
            }
        };
        BrowserGetOptions {
            navigation_timeout: std::time::Duration::from_secs(30),
            capture_network: true,
            settings,
            referrer: Some("https://www.google.com/".into()),
            max_recorded_requests: rustscrapling_browser::UPSTREAM_MAX_RECORDED_REQUESTS,
        }
    }
}

impl BrowserBackend for CdpBackend {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            let browser = self.ensure_browser(headed).await?;
            let options = self.get_options(headed);
            let mut response = browser
                .as_ref()
                .expect("initialized browser")
                .get(url, options.clone())
                .await
                .map_err(|e| failed(&format!("CDP navigation failed: {e}")))?;
            let is_first_nav = !headed && self.first_navigation.swap(false, Ordering::AcqRel);
            if is_first_nav
                && response.blocked.is_none()
                && response.status.is_some_and(|s| (200..300).contains(&s))
                && is_thin_html_body(&response.body)
            {
                tokio::time::sleep(COLD_START_THIN_SETTLE).await;
                if let Ok(retried) = browser
                    .as_ref()
                    .expect("initialized browser")
                    .get(url, options)
                    .await
                {
                    if retried.blocked.is_none()
                        && visible_html_text_len(&retried.body)
                            > visible_html_text_len(&response.body)
                    {
                        response = retried;
                    }
                }
            }
            if response.blocked.is_some() {
                // Upstream solves the interstitial before reporting a failure, so
                // a Cloudflare page is retried through the same solver the MCP
                // executor uses instead of being refused outright.
                let page = browser
                    .as_ref()
                    .expect("initialized browser")
                    .open_page(false)
                    .await
                    .map_err(|e| failed(&format!("CDP could not open a page: {e}")))?;
                let outcome = match page.navigate(url, std::time::Duration::from_secs(30)).await {
                    Ok(()) => rustscrapling_browser::solve_cloudflare(&page, 30_000.0)
                        .await
                        .map_err(|e| failed(&format!("Cloudflare solve failed: {e}"))),
                    Err(error) => Err(failed(&format!("CDP navigation failed: {error}"))),
                };
                let reloaded = if outcome.is_ok() {
                    Some(
                        browser
                            .as_ref()
                            .expect("initialized browser")
                            .get(url, self.get_options(headed))
                            .await,
                    )
                } else {
                    None
                };
                let _ = page.close().await;
                if let Some(Ok(refreshed)) = reloaded {
                    if refreshed.blocked.is_none() {
                        let Some(status) = refreshed.status else {
                            return Err(failed("CDP did not supply an HTTP status"));
                        };
                        return Ok(FetchResponse {
                            status,
                            final_url: refreshed.final_url,
                            headers: refreshed.headers.into_iter().collect(),
                            body: refreshed.body.into_bytes(),
                            tier: if headed {
                                FetchTier::Headed
                            } else {
                                FetchTier::Browser
                            },
                            protocol: Some("CDP".into()),
                        });
                    }
                }
                return Err(FetchError {
                    kind: FetchErrorKind::Blocked,
                    message: "Browser received a CAPTCHA or challenge page".into(),
                    hint: "Site challenge remains unresolved; verify manually".into(),
                    status: response.status,
                });
            }
            let status = response.status.ok_or_else(|| FetchError {
                kind: FetchErrorKind::Transport,
                message: "CDP did not supply an HTTP status for this navigation".into(),
                hint: "Enable network capture or inspect the page".into(),
                status: None,
            })?;
            Ok(FetchResponse {
                status,
                final_url: response.final_url,
                headers: response.headers.into_iter().collect(),
                body: response.body.into_bytes(),
                tier: if headed {
                    FetchTier::Headed
                } else {
                    FetchTier::Browser
                },
                protocol: Some("CDP".into()),
            })
        })
    }
}

fn obscura_executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RUSTSCRAPLING_OBSCURA_PATH") {
        let executable = PathBuf::from(path);
        if executable.is_file() {
            return Some(executable);
        }
    }
    let name = if cfg!(windows) {
        "obscura.exe"
    } else {
        "obscura"
    };
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    })
}

fn chrome_executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("RUSTSCRAPLING_CHROME_PATH") {
        let executable = PathBuf::from(path);
        if executable.is_file() {
            return Some(executable);
        }
    }
    if let Some(installed) = rustscrapling_browser::installed::installed_chrome() {
        return Some(installed);
    }
    let locations: &[&str] = if cfg!(windows) {
        &[
            "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
            "C:\\Program Files (x86)\\Microsoft\\Edge\\Application\\msedge.exe",
        ]
    } else {
        &[
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/opt/google/chrome/chrome",
        ]
    };
    locations
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

/// Count visible text characters in an HTML document, skipping `<script>`,
/// `<style>`, `<noscript>`, comments, and tag markup.
fn visible_html_text_len(body: &str) -> usize {
    let mut visible = 0usize;
    let mut in_tag = false;
    let mut in_ignored: Option<&'static str> = None;
    let bytes = body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(end_tag) = in_ignored {
            if bytes[i..].len() >= end_tag.len()
                && bytes[i..i + end_tag.len()].eq_ignore_ascii_case(end_tag.as_bytes())
            {
                i += end_tag.len();
                in_ignored = None;
                continue;
            }
            i += 1;
            continue;
        }
        if !in_tag && bytes[i] == b'<' {
            if bytes[i..].starts_with(b"<!--") {
                if let Some(end) = body[i + 4..].find("-->") {
                    i += 4 + end + 3;
                    continue;
                }
                break;
            }
            let rest = &bytes[i + 1..];
            for (open, close) in [
                ("script", "</script>"),
                ("style", "</style>"),
                ("noscript", "</noscript>"),
            ] {
                if rest.len() >= open.len()
                    && rest[..open.len()].eq_ignore_ascii_case(open.as_bytes())
                    && rest
                        .get(open.len())
                        .is_none_or(|b| b.is_ascii_whitespace() || *b == b'>' || *b == b'/')
                {
                    if let Some(gt) = body[i..].find('>') {
                        i += gt + 1;
                        in_ignored = Some(close);
                    } else {
                        i = bytes.len();
                    }
                    break;
                }
            }
            if in_ignored.is_some() {
                continue;
            }
            in_tag = true;
            i += 1;
            continue;
        }
        if in_tag {
            if bytes[i] == b'>' {
                in_tag = false;
            }
            i += 1;
            continue;
        }
        if let Some(ch) = body[i..].chars().next() {
            if !ch.is_whitespace() {
                visible += 1;
            }
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    visible
}

/// True when `body` is empty or looks like an HTML document whose visible text
/// is thinner than [`MIN_USEFUL_HTML_TEXT`]. Non-HTML payloads (e.g. short
/// JSON or plain text) are not flagged.
fn is_thin_html_body(body: &str) -> bool {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return true;
    }
    let looks_html = trimmed.contains('<') && trimmed.contains('>');
    looks_html && visible_html_text_len(trimmed) < MIN_USEFUL_HTML_TEXT
}

#[cfg(test)]
mod tests {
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
                path("/obscura"),
                path("/chrome"),
            ),
            lane_for(
                path("/chrome"),
                None,
                None,
                path("/obscura"),
                path("/chrome"),
            ),
            lane_for(
                None,
                path("/obscura"),
                None,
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
        let lane = lane_for(None, None, None, path("/obscura"), path("/chrome"))
            .expect("both engines are installed");
        assert_eq!(lane.primary.label(), "obscura");
        assert_eq!(
            lane.fallback.as_ref().map(BrowserSource::label),
            Some("chrome")
        );
        let single = lane_for(None, None, None, None, path("/chrome"))
            .expect("Chrome alone is still a lane");
        assert_eq!(single.primary.label(), "chrome");
        assert!(single.fallback.is_none());
        assert!(lane_for(None, None, None, None, None).is_none());
    }

    #[test]
    fn thin_html_body_detects_empty_and_script_shells_without_flagging_rich_pages() {
        assert!(is_thin_html_body(""));
        assert!(is_thin_html_body("<html><head><script>var a = 'long script content that must not count as visible text at all 1234567890 1234567890 1234567890';</script></head><body><div id='app'>Loading</div></body></html>"));
        assert!(!is_thin_html_body(r#"{"ok":true}"#));
        let rich = format!(
            "<html><body><article>{}</article></body></html>",
            "Rust ".repeat(40)
        );
        assert!(!is_thin_html_body(&rich));
    }

    // Minimal pure-Rust RFC 6455 mock CDP server so we can verify warmup and
    // cold-start thin-body retry end-to-end without adding external crates.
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
                w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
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
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn b64_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let triple = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
            if chunk.len() > 1 {
                out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() > 2 {
                out.push(TABLE[(triple & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    fn ws_write_text(stream: &mut std::net::TcpStream, text: &str) -> std::io::Result<()> {
        use std::io::Write;
        let payload = text.as_bytes();
        let mut header = vec![0x81u8];
        if payload.len() < 126 {
            header.push(payload.len() as u8);
        } else if payload.len() <= u16::MAX as usize {
            header.push(126);
            header.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            header.push(127);
            header.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        stream.write_all(&header)?;
        stream.write_all(payload)?;
        stream.flush()
    }

    fn ws_read_text(stream: &mut std::net::TcpStream) -> std::io::Result<Option<String>> {
        use std::io::Read;
        let mut head = [0u8; 2];
        if stream.read_exact(&mut head).is_err() {
            return Ok(None);
        }
        let opcode = head[0] & 0x0f;
        if opcode == 0x8 {
            return Ok(None);
        }
        let masked = (head[1] & 0x80) != 0;
        let mut len = (head[1] & 0x7f) as usize;
        if len == 126 {
            let mut ext = [0u8; 2];
            stream.read_exact(&mut ext)?;
            len = u16::from_be_bytes(ext) as usize;
        } else if len == 127 {
            let mut ext = [0u8; 8];
            stream.read_exact(&mut ext)?;
            len = u64::from_be_bytes(ext) as usize;
        }
        let mut mask = [0u8; 4];
        if masked {
            stream.read_exact(&mut mask)?;
        }
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf)?;
        if masked {
            for (i, byte) in buf.iter_mut().enumerate() {
                *byte ^= mask[i % 4];
            }
        }
        Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
    }

    fn spawn_mock_cdp(bodies: Vec<String>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let nav_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let nav_count_bg = Arc::clone(&nav_count);
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut key = String::new();
                {
                    let mut reader = BufReader::new(&stream);
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 {
                        if line == "\r\n" || line == "\n" {
                            break;
                        }
                        if let Some(rest) = line.strip_prefix("Sec-WebSocket-Key:") {
                            key = rest.trim().to_owned();
                        }
                        line.clear();
                    }
                }
                let accept = b64_encode(&sha1_digest(
                    format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
                ));
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();

                let mut current_url = String::from("about:blank");
                let mut current_body_idx = 0usize;
                let mut target_seq = 0usize;
                while let Ok(Some(msg)) = ws_read_text(&mut stream) {
                    let v: serde_json::Value = match serde_json::from_str(&msg) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let id = v.get("id").and_then(|x| x.as_u64()).unwrap_or(0);
                    let method = v.get("method").and_then(|x| x.as_str()).unwrap_or("");
                    let session_id = v
                        .get("sessionId")
                        .and_then(|x| x.as_str())
                        .map(str::to_owned);
                    let reply = |stream: &mut std::net::TcpStream, result: serde_json::Value| {
                        let mut payload = serde_json::json!({ "id": id, "result": result });
                        if let Some(ref sid) = session_id {
                            payload["sessionId"] = serde_json::json!(sid);
                        }
                        let _ = ws_write_text(stream, &payload.to_string());
                    };
                    match method {
                        "Target.createTarget" => {
                            target_seq += 1;
                            reply(
                                &mut stream,
                                serde_json::json!({ "targetId": format!("t-{target_seq}") }),
                            );
                        }
                        "Target.attachToTarget" => {
                            reply(
                                &mut stream,
                                serde_json::json!({ "sessionId": format!("s-{target_seq}") }),
                            );
                        }
                        "Page.getFrameTree" => {
                            reply(
                                &mut stream,
                                serde_json::json!({ "frameTree": { "frame": { "id": "main-frame" } } }),
                            );
                        }
                        "Page.navigate" => {
                            current_url = v
                                .pointer("/params/url")
                                .and_then(|x| x.as_str())
                                .unwrap_or("https://example.com/")
                                .to_owned();
                            let idx = nav_count_bg.fetch_add(1, Ordering::SeqCst);
                            current_body_idx = idx.min(bodies.len().saturating_sub(1));
                            let loader = format!("loader-{idx}");
                            reply(
                                &mut stream,
                                serde_json::json!({ "frameId": "main-frame", "loaderId": loader }),
                            );
                            std::thread::sleep(Duration::from_millis(15));
                            if let Some(ref sid) = session_id {
                                let net_ev = serde_json::json!({
                                    "method": "Network.responseReceived",
                                    "sessionId": sid,
                                    "params": {
                                        "requestId": format!("req-{idx}"),
                                        "type": "Document",
                                        "response": {
                                            "url": current_url,
                                            "status": 200,
                                            "headers": { "content-type": "text/html; charset=utf-8" }
                                        }
                                    }
                                });
                                let _ = ws_write_text(&mut stream, &net_ev.to_string());
                                let nav_ev = serde_json::json!({
                                    "method": "Page.frameNavigated",
                                    "sessionId": sid,
                                    "params": { "frame": { "id": "main-frame", "loaderId": loader, "url": current_url } }
                                });
                                let _ = ws_write_text(&mut stream, &nav_ev.to_string());
                                let load_ev = serde_json::json!({
                                    "method": "Page.loadEventFired",
                                    "sessionId": sid,
                                    "params": { "timestamp": 1.0 }
                                });
                                let _ = ws_write_text(&mut stream, &load_ev.to_string());
                            }
                        }
                        "DOM.getDocument" => {
                            reply(
                                &mut stream,
                                serde_json::json!({ "root": { "nodeId": 1, "backendNodeId": 1, "nodeType": 9, "nodeName": "#document", "localName": "", "nodeValue": "" } }),
                            );
                        }
                        "DOM.getOuterHTML" => {
                            let html = bodies.get(current_body_idx).cloned().unwrap_or_default();
                            reply(&mut stream, serde_json::json!({ "outerHTML": html }));
                        }
                        "Runtime.evaluate" => {
                            reply(
                                &mut stream,
                                serde_json::json!({ "result": { "type": "string", "value": current_url } }),
                            );
                        }
                        _ => {
                            reply(&mut stream, serde_json::json!({}));
                        }
                    }
                }
            }
        });
        (format!("ws://{addr}/devtools/browser"), nav_count)
    }

    #[tokio::test]
    async fn warmup_and_cold_start_thin_body_retry_recovers_full_document() {
        let thin = "<html><body><div id='root'>Loading...</div></body></html>".to_owned();
        let full = format!(
            "<html><body><main>{}</main></body></html>",
            "Qiita article content about Rust async patterns. ".repeat(10)
        );
        let tiny_static = "<html><body><p>Short static page</p></body></html>".to_owned();
        let (endpoint, nav_count) = spawn_mock_cdp(vec![thin, full.clone(), tiny_static.clone()]);

        let backend = CdpBackend::with_source(BrowserSource::Endpoint(endpoint), None, None);
        // Warmup connects and probes a target without performing a URL navigation.
        backend.warmup().await.expect("warmup succeeds");
        assert_eq!(nav_count.load(Ordering::SeqCst), 0);

        // First real navigation returns a thin shell, so CdpBackend retries once
        // and recovers the hydrated document.
        let first = backend
            .fetch("https://qiita.com/", false)
            .await
            .expect("first fetch succeeds");
        assert_eq!(String::from_utf8_lossy(&first.body), full);
        assert_eq!(nav_count.load(Ordering::SeqCst), 2);

        // Second navigation on the now-warm browser does NOT retry a short static page.
        let second = backend
            .fetch("https://example.com/short", false)
            .await
            .expect("second fetch succeeds");
        assert_eq!(String::from_utf8_lossy(&second.body), tiny_static);
        assert_eq!(nav_count.load(Ordering::SeqCst), 3);

        backend.shutdown().await;
    }
}
