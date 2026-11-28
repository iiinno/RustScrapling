//! Bridges the low-level CDP browser to the shared tiered fetch policy.
//! The default browser Page/FrameManager abstraction is never instantiated.

use std::path::PathBuf;
use std::sync::Arc;

use rustscrapling_browser::{BrowserClient, BrowserGetOptions, LaunchOptions, ObscuraOptions};
use rustscrapling_fetch::{
    BrowserBackend, BrowserFuture, FetchError, FetchErrorKind, FetchResponse, FetchTier,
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

pub struct CdpBackend {
    source: BrowserSource,
    proxy: Option<String>,
    headless: Mutex<Option<BrowserClient>>,
    headed: Mutex<Option<BrowserClient>>,
}

impl CdpBackend {
    /// Explicit choices win in the order endpoint, Obscura, Chrome. Without
    /// one, Obscura (RUSTSCRAPLING_OBSCURA_PATH or PATH) is preferred over a
    /// discovered Chrome/Chromium.
    pub fn new(
        chrome_path: Option<PathBuf>,
        obscura_path: Option<PathBuf>,
        endpoint: Option<String>,
        proxy: Option<String>,
    ) -> Option<Arc<Self>> {
        let source = if let Some(url) = endpoint {
            BrowserSource::Endpoint(url)
        } else if let Some(path) = obscura_path {
            BrowserSource::Obscura(path)
        } else if let Some(path) = chrome_path {
            BrowserSource::Chrome(path)
        } else if let Some(path) = obscura_executable() {
            BrowserSource::Obscura(path)
        } else {
            BrowserSource::Chrome(chrome_executable()?)
        };
        Some(Arc::new(Self {
            source,
            proxy,
            headless: Mutex::new(None),
            headed: Mutex::new(None),
        }))
    }

    async fn ensure_browser(
        &self,
        headed: bool,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<BrowserClient>>, FetchError> {
        let slot = if headed { &self.headed } else { &self.headless };
        let mut guard = slot.lock().await;
        if guard.is_none() {
            let client = match &self.source {
                BrowserSource::Endpoint(url) => BrowserClient::connect(url).await,
                BrowserSource::Obscura(path) => {
                    if headed {
                        // Obscura has no visible window; a second launch
                        // would only repeat the headless attempt.
                        return Err(failed("Obscura has no headed mode"));
                    }
                    let mut launch = ObscuraOptions::new(path);
                    launch.proxy = self.proxy.clone();
                    BrowserClient::launch_obscura(launch).await
                }
                BrowserSource::Chrome(path) => {
                    let mut launch = LaunchOptions::new(path);
                    launch.headless = !headed;
                    launch.proxy = self.proxy.clone();
                    BrowserClient::launch(launch).await
                }
            }
            .map_err(|e| failed(&format!("Could not initialize CDP browser: {e}")))?;
            *guard = Some(client);
        }
        Ok(guard)
    }

    /// Stop browsers this backend launched. Dropping also kills them, but an
    /// explicit shutdown waits for the process and removes the temp profile.
    pub async fn shutdown(&self) {
        for slot in [&self.headless, &self.headed] {
            if let Some(client) = slot.lock().await.take() {
                let _ = client.shutdown().await;
            }
        }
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

impl BrowserBackend for CdpBackend {
    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            let browser = self.ensure_browser(headed).await?;
            let response = browser
                .as_ref()
                .expect("initialized browser")
                .get(url, BrowserGetOptions::default())
                .await
                .map_err(|e| failed(&format!("CDP navigation failed: {e}")))?;
            if response.blocked.is_some() {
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
