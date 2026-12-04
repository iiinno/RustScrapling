//! Runtime wiring between [`crate::Fetcher`] and [`PluginRegistry`] (#47).
//!
//! Connects declarative playbooks (headers, preferred tier, CSS extract
//! selectors) and provider plugins (`proxy_select` / `proxy_report` /
//! `challenge_hook`) into the fetch pipeline while keeping default runs with no
//! installed plugins zero-cost and never leaking URL query strings, credentials,
//! or cookies into plugin payloads or error messages.

use crate::plugins::{
    domain_matches, PlaybookSpec, PluginKind, PluginManifest, PluginRegistry, PluginRequest,
};
use crate::FetchTier;
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use rustscrapling_select::css;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Arc;
use url::Url;

/// Selected proxy metadata returned by a `proxy_select` provider.
#[derive(Debug, Clone)]
pub(crate) struct SelectedProxy {
    pub(crate) plugin_id: String,
    pub(crate) proxy_id: Option<String>,
    pub(crate) proxy_url: Option<String>,
    pub(crate) headers: BTreeMap<String, String>,
}

/// Recovery hints returned by a `challenge_hook` provider.
#[derive(Debug, Clone, Default)]
pub(crate) struct ChallengeHookOutcome {
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) cookies: Option<String>,
    pub(crate) retry_http: bool,
}

impl ChallengeHookOutcome {
    pub(crate) fn has_recovery(&self) -> bool {
        self.retry_http || !self.headers.is_empty() || self.cookies.is_some()
    }
}

/// Redact userinfo, query parameters, and fragment before sending a URL to an
/// external plugin process so secrets never leave the host unnecessarily.
pub(crate) fn redact_url_for_plugin(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return String::new();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.into()
}

/// Apply a domain-matched playbook's headers (without overwriting caller
/// headers) and return its preferred starting tier if declared.
pub(crate) fn apply_playbook(
    registry: &PluginRegistry,
    domain: &str,
    request: &mut HttpRequest,
) -> Option<FetchTier> {
    let pb = registry.match_playbook(domain)?;
    merge_headers_if_absent(&mut request.headers, &pb.headers);
    pb.preferred_tier.as_deref().and_then(parse_preferred_tier)
}

/// Extract structured fields from HTML using a [`PlaybookSpec`]'s
/// `extract_selectors` CSS map (#47).
pub fn extract_with_playbook(html: &str, playbook: &PlaybookSpec) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    if playbook.extract_selectors.is_empty() {
        return out;
    }
    let Ok(dom) = parse_html(html, &Html5Options::default()) else {
        return out;
    };
    for (field, selector) in &playbook.extract_selectors {
        if let Ok(matches) = css::css(&dom, dom.root, selector) {
            let values: Vec<String> = matches
                .iter()
                .map(|item| item.get(&dom).trim().to_owned())
                .filter(|v| !v.is_empty())
                .collect();
            out.insert(field.clone(), values);
        }
    }
    out
}

pub(crate) fn merge_headers_if_absent(
    target: &mut BTreeMap<String, String>,
    additions: &BTreeMap<String, String>,
) {
    for (name, value) in additions {
        let exists = target
            .keys()
            .any(|existing| existing.eq_ignore_ascii_case(name));
        if !exists {
            target.insert(name.clone(), value.clone());
        }
    }
}

pub(crate) fn apply_challenge_outcome(request: &mut HttpRequest, outcome: &ChallengeHookOutcome) {
    for (name, value) in &outcome.headers {
        // Remove any prior header differing only in ASCII case before replacing.
        let prior: Vec<String> = request
            .headers
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(name))
            .cloned()
            .collect();
        for key in prior {
            request.headers.remove(&key);
        }
        request.headers.insert(name.clone(), value.clone());
    }
    if let Some(cookies) = &outcome.cookies {
        let prior: Vec<String> = request
            .headers
            .keys()
            .filter(|k| k.eq_ignore_ascii_case("cookie"))
            .cloned()
            .collect();
        for key in prior {
            request.headers.remove(&key);
        }
        request.headers.insert("Cookie".into(), cookies.clone());
    }
}

fn parse_preferred_tier(raw: &str) -> Option<FetchTier> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "http" => Some(FetchTier::Http),
        "browser" => Some(FetchTier::Browser),
        "headed" => Some(FetchTier::Headed),
        _ => None,
    }
}

fn find_provider<'a>(
    registry: &'a PluginRegistry,
    domain: &str,
    capabilities: &[&str],
) -> Option<&'a PluginManifest> {
    registry.plugins.iter().find(|plugin| {
        plugin.enabled
            && plugin.kind == PluginKind::Provider
            && plugin.capabilities.iter().any(|cap| {
                capabilities
                    .iter()
                    .any(|want| cap.eq_ignore_ascii_case(want))
            })
            && (plugin.domain_patterns.is_empty()
                || plugin
                    .domain_patterns
                    .iter()
                    .any(|pat| domain_matches(pat, domain)))
    })
}

/// Ask an enabled `proxy_select` provider to pick a proxy for `domain`.
/// Failures are advisory and return `None` so fetches never break on a misbehaving plugin.
pub(crate) async fn select_proxy(
    registry: &Arc<PluginRegistry>,
    domain: &str,
    url: &str,
) -> Option<SelectedProxy> {
    let plugin_id = find_provider(registry, domain, &["proxy_select", "proxy"])?
        .id
        .clone();
    let reg = Arc::clone(registry);
    let payload = json!({
        "domain": domain,
        "url": redact_url_for_plugin(url),
    });
    let resp = tokio::task::spawn_blocking(move || {
        reg.invoke_plugin(&plugin_id, &PluginRequest::new("proxy_select", payload))
            .map(|r| (plugin_id, r))
    })
    .await
    .ok()?
    .ok()?;
    let (plugin_id, resp) = resp;
    if !resp.ok {
        return None;
    }
    let proxy_url = resp
        .data
        .get("proxy")
        .or_else(|| resp.data.get("proxy_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let proxy_id = resp
        .data
        .get("proxy_id")
        .or_else(|| resp.data.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut headers = BTreeMap::new();
    if let Some(obj) = resp.data.get("headers").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(val) = v.as_str() {
                headers.insert(k.clone(), val.to_owned());
            }
        }
    }
    Some(SelectedProxy {
        plugin_id,
        proxy_id,
        proxy_url,
        headers,
    })
}

/// Build an HTTP client scoped to the selected proxy URL, if valid.
pub(crate) fn http_client_for_proxy(proxy_url: &str) -> Option<HttpClient> {
    let options = HttpOptions {
        proxy: Some(proxy_url.to_owned()),
        direct: false,
        ..HttpOptions::default()
    };
    HttpClient::new(options).ok()
}

/// Report the outcome of a proxied fetch back to the `proxy_report` provider.
pub(crate) async fn report_proxy(
    registry: &Arc<PluginRegistry>,
    selected: &SelectedProxy,
    domain: &str,
    ok: bool,
    status: Option<u16>,
    elapsed_ms: u64,
) {
    let target_id = registry
        .find_plugin(&selected.plugin_id)
        .filter(|p| {
            p.capabilities
                .iter()
                .any(|c| c.eq_ignore_ascii_case("proxy_report") || c.eq_ignore_ascii_case("proxy"))
        })
        .map(|p| p.id.clone())
        .or_else(|| find_provider(registry, domain, &["proxy_report"]).map(|p| p.id.clone()));
    let Some(plugin_id) = target_id else {
        return;
    };
    let reg = Arc::clone(registry);
    let payload = json!({
        "domain": domain,
        "proxy_id": selected.proxy_id,
        "ok": ok,
        "status": status,
        "elapsed_ms": elapsed_ms,
    });
    let _ = tokio::task::spawn_blocking(move || {
        let _ = reg.invoke_plugin(&plugin_id, &PluginRequest::new("proxy_report", payload));
    })
    .await;
}

/// Invoke an enabled `challenge_hook` provider when a challenge or refusal is detected.
pub(crate) async fn run_challenge_hook(
    registry: &Arc<PluginRegistry>,
    domain: &str,
    url: &str,
    status: Option<u16>,
    tier: FetchTier,
) -> Option<ChallengeHookOutcome> {
    let plugin_id = find_provider(registry, domain, &["challenge_hook", "challenge"])?
        .id
        .clone();
    let reg = Arc::clone(registry);
    let tier_label = match tier {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    };
    let payload = json!({
        "domain": domain,
        "url": redact_url_for_plugin(url),
        "status": status,
        "tier": tier_label,
    });
    let resp = tokio::task::spawn_blocking(move || {
        reg.invoke_plugin(&plugin_id, &PluginRequest::new("challenge_hook", payload))
    })
    .await
    .ok()?
    .ok()?;
    if !resp.ok {
        return None;
    }
    let mut headers = BTreeMap::new();
    if let Some(obj) = resp.data.get("headers").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(val) = v.as_str() {
                headers.insert(k.clone(), val.to_owned());
            }
        }
    }
    let cookies = resp
        .data
        .get("cookies")
        .or_else(|| resp.data.get("cookie"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let retry_http = resp
        .data
        .get("retry_http")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let outcome = ChallengeHookOutcome {
        headers,
        cookies,
        retry_http,
    };
    outcome.has_recovery().then_some(outcome)
}
