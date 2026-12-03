//! WAF classification and multi-engine browser ladder routing (Issue #66).
//!
//! Instead of treating every bot challenge as Cloudflare-only, this module
//! fingerprints the active WAF vendor from HTTP status, response headers, and
//! interstitial body markers, then routes each host to the browser engine best
//! suited to clear it:
//! - Cloudflare / AWS WAF / Imperva -> Chrome (`chrome`)
//! - DataDome / Akamai / PerimeterX -> Firefox-based stealth engine (`firefox_stealth`, e.g. Camoufox),
//!   falling back to Chrome when no Firefox stealth engine is configured.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    cloudflare_challenge, ladder_page_improves, BrowserBackend, BrowserFuture, FallbackNote,
    FallbackReason, FetchError, FetchErrorKind, FetchResponse,
};

/// Identified Web Application Firewall / anti-bot vendor.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WafVendor {
    Cloudflare,
    DataDome,
    Akamai,
    PerimeterX,
    AwsWaf,
    Incapsula,
}

impl WafVendor {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloudflare => "cloudflare",
            Self::DataDome => "datadome",
            Self::Akamai => "akamai",
            Self::PerimeterX => "perimeterx",
            Self::AwsWaf => "aws_waf",
            Self::Incapsula => "incapsula",
        }
    }
}

/// Preferred browser engine class for a given WAF vendor.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnginePreference {
    Chrome,
    FirefoxStealth,
}

/// Result of fingerprinting a response for WAF challenge signals.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct WafDetection {
    pub vendor: WafVendor,
    pub preferred_engine: EnginePreference,
    pub signal: &'static str,
}

/// Choose the optimal browser engine class for `vendor`.
pub fn preferred_engine_for(vendor: WafVendor) -> EnginePreference {
    match vendor {
        WafVendor::Cloudflare | WafVendor::AwsWaf | WafVendor::Incapsula => {
            EnginePreference::Chrome
        }
        WafVendor::DataDome | WafVendor::Akamai | WafVendor::PerimeterX => {
            EnginePreference::FirefoxStealth
        }
    }
}

/// Inspect HTTP status, response headers, and body prefix to identify an
/// active WAF challenge or bot block. Ordinary 2xx pages return `None`.
pub fn detect_waf(status: u16, headers: &[(String, String)], body: &[u8]) -> Option<WafDetection> {
    // 1. Cloudflare challenge (header or interstitial markers).
    if cloudflare_challenge(headers, body) {
        return Some(WafDetection {
            vendor: WafVendor::Cloudflare,
            preferred_engine: preferred_engine_for(WafVendor::Cloudflare),
            signal: "cloudflare_challenge",
        });
    }

    let prefix = &body[..body.len().min(16_384)];
    let lower_body = String::from_utf8_lossy(prefix).to_ascii_lowercase();
    let blocked_status = matches!(status, 403 | 429 | 503 | 202);

    // 2. DataDome
    let has_datadome_header = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("x-datadome")
            || (k.eq_ignore_ascii_case("server") && v.to_ascii_lowercase().contains("datadome"))
            || (k.eq_ignore_ascii_case("set-cookie") && v.to_ascii_lowercase().contains("datadome="))
    });
    if (has_datadome_header && blocked_status)
        || lower_body.contains("geo.captcha-delivery.com")
        || lower_body.contains("datadome.co/captcha")
    {
        return Some(WafDetection {
            vendor: WafVendor::DataDome,
            preferred_engine: preferred_engine_for(WafVendor::DataDome),
            signal: "datadome_challenge",
        });
    }

    // 3. Akamai Bot Manager
    let has_akamai_header = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("akamai-grn")
            || k.to_ascii_lowercase().starts_with("x-akamai-")
            || (k.eq_ignore_ascii_case("set-cookie")
                && (v.contains("_abck=") || v.contains("bm_sz=")))
    });
    let has_akamai_body = lower_body.contains("access denied")
        && lower_body.contains("reference #")
        && (lower_body.contains("edgesuite.net") || lower_body.contains("akamai"));
    if (has_akamai_header && blocked_status) || has_akamai_body {
        return Some(WafDetection {
            vendor: WafVendor::Akamai,
            preferred_engine: preferred_engine_for(WafVendor::Akamai),
            signal: "akamai_bot_manager",
        });
    }

    // 4. PerimeterX / HUMAN Security
    let has_px_header = headers.iter().any(|(k, v)| {
        k.to_ascii_lowercase().starts_with("x-px-")
            || (k.eq_ignore_ascii_case("set-cookie")
                && (v.contains("_px3=") || v.contains("_pxhd=")))
    });
    let has_px_body = lower_body.contains("px-captcha")
        || lower_body.contains("_pxappid")
        || lower_body.contains("perimeterx");
    if (has_px_header && blocked_status) || has_px_body {
        return Some(WafDetection {
            vendor: WafVendor::PerimeterX,
            preferred_engine: preferred_engine_for(WafVendor::PerimeterX),
            signal: "perimeterx_challenge",
        });
    }

    // 5. AWS WAF
    let has_aws_waf_header = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("x-amzn-waf-action")
            && (v.eq_ignore_ascii_case("challenge") || v.eq_ignore_ascii_case("captcha"))
    });
    if has_aws_waf_header
        || (blocked_status
            && (lower_body.contains("awswaf.com") || lower_body.contains("aws-waf-token")))
    {
        return Some(WafDetection {
            vendor: WafVendor::AwsWaf,
            preferred_engine: preferred_engine_for(WafVendor::AwsWaf),
            signal: "aws_waf_challenge",
        });
    }

    // 6. Imperva / Incapsula
    let has_incapsula_header = headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("x-iinfo")
            || (k.eq_ignore_ascii_case("x-cdn") && v.to_ascii_lowercase().contains("imperva"))
    });
    if (has_incapsula_header && blocked_status) || lower_body.contains("_incapsula_resource") {
        return Some(WafDetection {
            vendor: WafVendor::Incapsula,
            preferred_engine: preferred_engine_for(WafVendor::Incapsula),
            signal: "incapsula_challenge",
        });
    }

    // 7. Generic Cloudflare 403/503 with cf-ray + challenge text.
    if blocked_status
        && headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("cf-ray"))
        && (lower_body.contains("just a moment") || lower_body.contains("attention required"))
    {
        return Some(WafDetection {
            vendor: WafVendor::Cloudflare,
            preferred_engine: preferred_engine_for(WafVendor::Cloudflare),
            signal: "cloudflare_ray_block",
        });
    }

    None
}

const WAF_HOST_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_WAF_HOSTS: usize = 4096;

/// Bounded per-host memory mapping domains to their detected WAF vendor.
#[derive(Default)]
pub struct WafHostCache {
    entries: Mutex<HashMap<String, (WafVendor, Instant)>>,
}

impl WafHostCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn remember(&self, url: &str, vendor: WafVendor) {
        let Some(host) = normalized_host(url) else {
            return;
        };
        let mut map = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        map.retain(|_, (_, seen)| now.duration_since(*seen) < WAF_HOST_TTL);
        if map.len() >= MAX_WAF_HOSTS && !map.contains_key(&host) {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, (_, seen))| *seen)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            }
        }
        map.insert(host, (vendor, now));
    }

    pub fn lookup(&self, url: &str) -> Option<WafVendor> {
        let host = normalized_host(url)?;
        let map = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(&host)
            .filter(|(_, seen)| seen.elapsed() < WAF_HOST_TTL)
            .map(|(vendor, _)| *vendor)
    }
}

/// Multi-engine browser ladder that routes each host to the browser engine
/// matching its detected WAF vendor:
/// - `primary`: fast default browser (e.g. Obscura)
/// - `chrome`: Chromium/Chrome engine (preferred for Cloudflare / AWS WAF / Imperva)
/// - `firefox_stealth`: optional Firefox-based stealth engine such as Camoufox
///   (preferred for DataDome / Akamai / PerimeterX; falls back to `chrome` if absent)
pub struct WafAwareLadder {
    primary: Arc<dyn BrowserBackend>,
    primary_name: String,
    chrome: Arc<dyn BrowserBackend>,
    chrome_name: String,
    firefox_stealth: Option<(Arc<dyn BrowserBackend>, String)>,
    waf_hosts: WafHostCache,
}

impl WafAwareLadder {
    pub fn new(
        primary: Arc<dyn BrowserBackend>,
        primary_name: &str,
        chrome: Arc<dyn BrowserBackend>,
        chrome_name: &str,
        firefox_stealth: Option<(Arc<dyn BrowserBackend>, &str)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            primary,
            primary_name: primary_name.to_owned(),
            chrome,
            chrome_name: chrome_name.to_owned(),
            firefox_stealth: firefox_stealth.map(|(b, n)| (b, n.to_owned())),
            waf_hosts: WafHostCache::new(),
        })
    }

    /// Record a WAF vendor detected upstream (e.g. during the HTTP tier) so
    /// the very first browser attempt skips directly to the right engine.
    pub fn record_host_waf(&self, url: &str, vendor: WafVendor) {
        self.waf_hosts.remember(url, vendor);
    }

    /// Inspect which WAF vendor is currently remembered for `url`.
    pub fn known_waf(&self, url: &str) -> Option<WafVendor> {
        self.waf_hosts.lookup(url)
    }

    fn select_engine_for(&self, vendor: WafVendor) -> (&Arc<dyn BrowserBackend>, &str) {
        match preferred_engine_for(vendor) {
            EnginePreference::FirefoxStealth => {
                if let Some((ref ff, ref name)) = self.firefox_stealth {
                    (ff, name.as_str())
                } else {
                    (&self.chrome, self.chrome_name.as_str())
                }
            }
            EnginePreference::Chrome => (&self.chrome, self.chrome_name.as_str()),
        }
    }

    async fn fetch_for_vendor(
        &self,
        url: &str,
        vendor: WafVendor,
        headed: bool,
        primary_status: Option<u16>,
    ) -> Result<FetchResponse, FetchError> {
        let (engine, engine_name) = self.select_engine_for(vendor);
        let attempt = if vendor == WafVendor::Cloudflare {
            engine.fetch_cloudflare(url, headed).await
        } else {
            engine.fetch(url, headed).await
        };
        match attempt {
            Ok(mut page) => {
                let note = FallbackNote {
                    browser: engine_name.to_owned(),
                    reason: FallbackReason::Blocked,
                    primary_status,
                };
                page.protocol = Some(format!(
                    "{}; waf={}",
                    note.to_protocol(page.protocol.as_deref()),
                    vendor.as_str()
                ));
                Ok(page)
            }
            Err(err)
                if err.kind == FetchErrorKind::BrowserUnavailable
                    && preferred_engine_for(vendor) == EnginePreference::FirefoxStealth
                    && self.firefox_stealth.is_some() =>
            {
                // Firefox stealth engine unavailable -> fall back to Chrome.
                let mut page = self.chrome.fetch(url, headed).await?;
                let note = FallbackNote {
                    browser: self.chrome_name.clone(),
                    reason: FallbackReason::Blocked,
                    primary_status,
                };
                page.protocol = Some(format!(
                    "{}; waf={}",
                    note.to_protocol(page.protocol.as_deref()),
                    vendor.as_str()
                ));
                Ok(page)
            }
            Err(err) => Err(err),
        }
    }
}

impl BrowserBackend for WafAwareLadder {
    fn fetch_cloudflare<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            self.waf_hosts.remember(url, WafVendor::Cloudflare);
            self.fetch_for_vendor(url, WafVendor::Cloudflare, headed, None)
                .await
        })
    }

    fn fetch<'a>(&'a self, url: &'a str, headed: bool) -> BrowserFuture<'a> {
        Box::pin(async move {
            if let Some(vendor) = self.waf_hosts.lookup(url) {
                return self.fetch_for_vendor(url, vendor, headed, None).await;
            }
            let primary = self.primary.fetch(url, headed).await;
            match primary {
                Ok(response) => {
                    let Some(detection) =
                        detect_waf(response.status, &response.headers, &response.body)
                    else {
                        return Ok(response);
                    };
                    self.waf_hosts.remember(url, detection.vendor);
                    match self
                        .fetch_for_vendor(url, detection.vendor, headed, Some(response.status))
                        .await
                    {
                        Ok(escalated)
                            if ladder_page_improves(
                                (escalated.status, &escalated.body),
                                (response.status, &response.body),
                            ) =>
                        {
                            Ok(escalated)
                        }
                        _ => Ok(response),
                    }
                }
                Err(primary_err) if primary_err.kind == FetchErrorKind::BrowserUnavailable => {
                    let mut page = self.chrome.fetch(url, headed).await.map_err(|mut err| {
                        err.message = format!(
                            "{} [{} after {} unavailable; primary: {}]",
                            err.message, self.chrome_name, self.primary_name, primary_err.message
                        );
                        err
                    })?;
                    let note = FallbackNote {
                        browser: self.chrome_name.clone(),
                        reason: FallbackReason::Unavailable,
                        primary_status: primary_err.status,
                    };
                    page.protocol = Some(note.to_protocol(page.protocol.as_deref()));
                    Ok(page)
                }
                Err(err) => Err(err),
            }
        })
    }
}

fn normalized_host(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_ascii_lowercase)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_major_waf_vendors_and_preferred_engines() {
        let dd = detect_waf(
            403,
            &[("x-datadome".into(), "protected".into())],
            b"<html>geo.captcha-delivery.com</html>",
        )
        .expect("DataDome detected");
        assert_eq!(dd.vendor, WafVendor::DataDome);
        assert_eq!(dd.preferred_engine, EnginePreference::FirefoxStealth);

        let akamai = detect_waf(
            403,
            &[("set-cookie".into(), "_abck=xyz; Path=/".into())],
            b"<html><title>Access Denied</title>Reference #18.abc</html>",
        )
        .expect("Akamai detected");
        assert_eq!(akamai.vendor, WafVendor::Akamai);
        assert_eq!(akamai.preferred_engine, EnginePreference::FirefoxStealth);

        let px = detect_waf(
            403,
            &[],
            b"<html><body><div id='px-captcha'></div></body></html>",
        )
        .expect("PerimeterX detected");
        assert_eq!(px.vendor, WafVendor::PerimeterX);
        assert_eq!(px.preferred_engine, EnginePreference::FirefoxStealth);

        let aws = detect_waf(
            202,
            &[("x-amzn-waf-action".into(), "challenge".into())],
            b"<html></html>",
        )
        .expect("AWS WAF detected");
        assert_eq!(aws.vendor, WafVendor::AwsWaf);
        assert_eq!(aws.preferred_engine, EnginePreference::Chrome);

        let cf = detect_waf(
            403,
            &[("cf-mitigated".into(), "challenge".into())],
            b"<html></html>",
        )
        .expect("Cloudflare detected");
        assert_eq!(cf.vendor, WafVendor::Cloudflare);
        assert_eq!(cf.preferred_engine, EnginePreference::Chrome);

        assert!(
            detect_waf(200, &[], b"<html><body><article>Normal news</article></body></html>")
                .is_none()
        );
    }
}
