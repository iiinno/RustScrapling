//! Core executable plugin registry and declarative playbook loader (§5.1–§5.2).
//!
//! Core RustScrapling ships zero site-specific or third-party integrations.
//! External plugin bundles (e.g. `RustScrapling-LimitBreak`) declare typed JSON
//! manifests (`contract_version: 1`) and communicate via JSON-over-stdin/stdout.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const PLUGIN_CONTRACT_VERSION: u32 = 1;

/// A plugin that prints more than this on stdout or stderr is stopped.
const MAX_PLUGIN_OUTPUT: u64 = 16 * 1024 * 1024;
/// Plugin directories nest at most this deep below the plugin root.
const MAX_SCAN_DEPTH: usize = 8;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginKind {
    Provider,
    Session,
    Playbook,
    Transform,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginManifest {
    #[serde(alias = "schema_version")]
    pub contract_version: u32,
    pub id: String,
    pub kind: PluginKind,
    pub version: String,
    /// Command executed when invoking this plugin, split on whitespace (no
    /// shell, no quoting). It runs with the plugin root as working directory.
    pub entry: String,
    #[serde(default)]
    pub domain_patterns: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Wall-clock limit for one invocation; the plugin is killed when it is exceeded.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Keep the plugin process alive across calls using newline-delimited JSON
    /// (one JSON request line on stdin -> one JSON response line on stdout),
    /// avoiding ~35ms per-call Python startup overhead (#48).
    #[serde(default)]
    pub persistent: bool,
    /// Optional execution runtime override (e.g. `"native"` for built-in Rust
    /// providers such as `weighted-proxy-rotator`) (#48).
    #[serde(default)]
    pub runtime: Option<String>,
    /// The plugin root the manifest was found under (set at load time, not
    /// serialized); `entry` runs with it as working directory.
    #[serde(skip)]
    pub base_dir: Option<PathBuf>,
}

fn default_true() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    15_000
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybookSpec {
    #[serde(alias = "schema_version")]
    pub contract_version: u32,
    pub id: String,
    pub domain_pattern: String,
    #[serde(default)]
    pub preferred_tier: Option<String>,
    #[serde(default)]
    pub wait_selector: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub extract_selectors: BTreeMap<String, String>,
}

impl PlaybookSpec {
    /// Parse `preferred_tier` ("http", "browser", "headed") into a [`crate::FetchTier`].
    pub fn preferred_fetch_tier(&self) -> Option<crate::FetchTier> {
        match self
            .preferred_tier
            .as_deref()?
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "http" => Some(crate::FetchTier::Http),
            "browser" => Some(crate::FetchTier::Browser),
            "headed" => Some(crate::FetchTier::Headed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PluginRequest {
    pub contract_version: u32,
    pub action: String,
    pub payload: Value,
}

impl PluginRequest {
    pub fn new(action: impl Into<String>, payload: Value) -> Self {
        Self {
            contract_version: PLUGIN_CONTRACT_VERSION,
            action: action.into(),
            payload,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PluginResponse {
    #[serde(default = "default_contract")]
    pub contract_version: u32,
    pub ok: bool,
    #[serde(default)]
    pub data: Value,
    #[serde(default)]
    pub error: Option<String>,
}

fn default_contract() -> u32 {
    PLUGIN_CONTRACT_VERSION
}

#[derive(Debug, Default, Clone)]
pub struct PluginRegistry {
    pub plugins: Vec<PluginManifest>,
    pub playbooks: Vec<PlaybookSpec>,
}

impl PluginRegistry {
    /// Discover plugins from `$RUSTSCRAPLING_PLUGIN_DIR` and
    /// `~/.config/rustscrapling/plugins`, in that order; for a repeated id the
    /// first directory wins. Missing directories are skipped, but a manifest
    /// that cannot be read or parsed is an error rather than a plugin that
    /// silently disappears. The current directory is never searched: running
    /// inside an untrusted checkout must not pick up its executables (pass
    /// `--dir` for a project-local plugin directory).
    pub fn discover_default() -> Result<Self, String> {
        let mut reg = Self::default();
        let mut dirs = Vec::new();
        if let Ok(env_dir) = std::env::var("RUSTSCRAPLING_PLUGIN_DIR") {
            if !env_dir.trim().is_empty() {
                dirs.push(PathBuf::from(env_dir));
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            dirs.push(PathBuf::from(home).join(".config/rustscrapling/plugins"));
        }
        for d in dirs {
            if d.is_dir() {
                reg.load_into(&d)?;
            }
        }
        Ok(reg)
    }

    pub fn load_from_dir(dir: &Path) -> Result<Self, String> {
        let mut reg = Self::default();
        reg.load_into(dir)?;
        Ok(reg)
    }

    pub fn load_into(&mut self, dir: &Path) -> Result<(), String> {
        if !dir.exists() {
            return Ok(());
        }
        self.scan_recursive(dir, dir, 0)
    }

    fn scan_recursive(&mut self, root: &Path, current: &Path, depth: usize) -> Result<(), String> {
        let entries = std::fs::read_dir(current)
            .map_err(|e| format!("reading plugin dir {}: {e}", current.display()))?;
        let mut entries: Vec<_> = entries
            .collect::<Result<_, _>>()
            .map_err(|e| format!("reading plugin dir {}: {e}", current.display()))?;
        // Directory order is filesystem-dependent; sort so the first-wins
        // rule for repeated ids is reproducible.
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            // `file_type` does not follow symlinks, so a link cannot loop the
            // scan or pull in a tree outside the plugin root.
            let file_type = entry
                .file_type()
                .map_err(|e| format!("inspecting {}: {e}", path.display()))?;
            if file_type.is_dir() {
                if depth < MAX_SCAN_DEPTH {
                    self.scan_recursive(root, &path, depth + 1)?;
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.ends_with(".plugin.json") {
                let raw = std::fs::read_to_string(&path)
                    .map_err(|e| format!("reading {}: {e}", path.display()))?;
                let mut manifest: PluginManifest = serde_json::from_str(&raw)
                    .map_err(|e| format!("parsing {}: {e}", path.display()))?;
                if manifest.contract_version != PLUGIN_CONTRACT_VERSION {
                    return Err(format!(
                        "{}: unsupported contract_version {} (expected {})",
                        path.display(),
                        manifest.contract_version,
                        PLUGIN_CONTRACT_VERSION
                    ));
                }
                manifest.base_dir = Some(root.to_path_buf());
                if !self.plugins.iter().any(|p| p.id == manifest.id) {
                    self.plugins.push(manifest);
                }
            } else if name.ends_with(".playbook.json") {
                let raw = std::fs::read_to_string(&path)
                    .map_err(|e| format!("reading {}: {e}", path.display()))?;
                let pb: PlaybookSpec = serde_json::from_str(&raw)
                    .map_err(|e| format!("parsing {}: {e}", path.display()))?;
                if pb.contract_version != PLUGIN_CONTRACT_VERSION {
                    return Err(format!(
                        "{}: unsupported contract_version {} (expected {})",
                        path.display(),
                        pb.contract_version,
                        PLUGIN_CONTRACT_VERSION
                    ));
                }
                if !self.playbooks.iter().any(|p| p.id == pb.id) {
                    self.playbooks.push(pb);
                }
            }
        }
        Ok(())
    }

    pub fn find_plugin(&self, id: &str) -> Option<&PluginManifest> {
        self.plugins.iter().find(|p| p.id == id && p.enabled)
    }

    pub fn has_entries(&self) -> bool {
        !self.plugins.is_empty() || !self.playbooks.is_empty()
    }

    pub fn match_playbook(&self, domain: &str) -> Option<&PlaybookSpec> {
        let low = domain.to_ascii_lowercase();
        self.playbooks
            .iter()
            .find(|pb| domain_matches(&pb.domain_pattern, &low))
    }

    /// Find the first enabled provider plugin declaring `capability` whose
    /// `domain_patterns` match `domain` (empty patterns match any domain).
    pub fn find_provider_by_capability(
        &self,
        capability: &str,
        domain: &str,
    ) -> Option<&PluginManifest> {
        let low = domain.to_ascii_lowercase();
        self.plugins.iter().find(|p| {
            p.enabled
                && p.kind == PluginKind::Provider
                && p.capabilities.iter().any(|c| c == capability)
                && (p.domain_patterns.is_empty()
                    || p.domain_patterns
                        .iter()
                        .any(|pat| domain_matches(pat, &low)))
        })
    }

    /// Asynchronous wrapper around [`Self::invoke_plugin`] that runs the child
    /// process on Tokio's blocking thread pool so async callers are never stalled.
    pub async fn invoke_plugin_async(
        &self,
        plugin_id: &str,
        request: PluginRequest,
    ) -> Result<PluginResponse, String> {
        let plugin = self
            .find_plugin(plugin_id)
            .cloned()
            .ok_or_else(|| format!("enabled plugin '{plugin_id}' not found"))?;
        tokio::task::spawn_blocking(move || invoke_manifest(&plugin, &request))
            .await
            .map_err(|e| format!("plugin task failed: {e}"))?
    }

    /// Execute an enabled plugin using the versioned JSON-over-stdin/stdout
    /// protocol. The plugin is killed when it runs past `timeout_ms` or prints
    /// more than 16 MiB.
    pub fn invoke_plugin(
        &self,
        plugin_id: &str,
        request: &PluginRequest,
    ) -> Result<PluginResponse, String> {
        let plugin = self
            .find_plugin(plugin_id)
            .ok_or_else(|| format!("enabled plugin '{plugin_id}' not found"))?;
        invoke_manifest(plugin, request)
    }

    /// Execute a batch of requests against an enabled plugin (#48).
    /// Persistent and native plugins reuse their warm state across all items
    /// without respawning a child process per request.
    pub fn invoke_plugin_batch(
        &self,
        plugin_id: &str,
        requests: &[PluginRequest],
    ) -> Result<Vec<PluginResponse>, String> {
        let plugin = self
            .find_plugin(plugin_id)
            .ok_or_else(|| format!("enabled plugin '{plugin_id}' not found"))?;
        let mut responses = Vec::with_capacity(requests.len());
        for req in requests {
            responses.push(invoke_manifest(plugin, req)?);
        }
        Ok(responses)
    }
}

fn use_native_runtime(plugin: &PluginManifest) -> bool {
    if plugin
        .runtime
        .as_deref()
        .is_some_and(|r| r.eq_ignore_ascii_case("native"))
    {
        return true;
    }
    std::env::var("RUSTSCRAPLING_NATIVE_PLUGINS")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        && plugin.id == "weighted-proxy-rotator"
}

fn use_persistent_worker(plugin: &PluginManifest) -> bool {
    plugin.persistent
        || std::env::var("RUSTSCRAPLING_PLUGIN_PERSISTENT")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
}

fn invoke_manifest(
    plugin: &PluginManifest,
    request: &PluginRequest,
) -> Result<PluginResponse, String> {
    if use_native_runtime(plugin) {
        if let Some(resp) = invoke_native_builtin(plugin, request) {
            return resp;
        }
    }
    if use_persistent_worker(plugin) {
        return invoke_persistent(plugin, request);
    }
    invoke_oneshot(plugin, request)
}

fn invoke_oneshot(
    plugin: &PluginManifest,
    request: &PluginRequest,
) -> Result<PluginResponse, String> {
    let plugin_id = &plugin.id;
    let parts: Vec<&str> = plugin.entry.split_whitespace().collect();
    if parts.is_empty() {
        return Err(format!("plugin '{plugin_id}' has empty entry command"));
    }
    let mut cmd = Command::new(parts[0]);
    if parts.len() > 1 {
        cmd.args(&parts[1..]);
    }
    if let Some(dir) = &plugin.base_dir {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let req_json =
        serde_json::to_string(request).map_err(|e| format!("serializing plugin request: {e}"))?;
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawning plugin '{plugin_id}' ({}): {e}", plugin.entry))?;
    let output = run_bounded(
        &mut child,
        req_json.into_bytes(),
        Duration::from_millis(plugin.timeout_ms),
    )
    .map_err(|e| format!("plugin '{plugin_id}': {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "plugin '{plugin_id}' exited with {}: {err}",
            output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str::<PluginResponse>(&stdout)
        .map_err(|e| format!("invalid JSON response from plugin '{plugin_id}': {e}"))
}

/// Apply a playbook's CSS `extract_selectors` to decoded HTML and return
/// non-empty trimmed text values keyed by selector field name.
pub fn apply_playbook_extraction(html: &str, playbook: &PlaybookSpec) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if playbook.extract_selectors.is_empty() {
        return out;
    }
    let Ok(dom) = rustscrapling_dom::html5_backend::parse_html(
        html,
        &rustscrapling_dom::html5_backend::Html5Options::default(),
    ) else {
        return out;
    };
    for (field, selector) in &playbook.extract_selectors {
        if let Ok(nodes) = rustscrapling_select::css::css(&dom, dom.root, selector) {
            let joined: Vec<String> = nodes
                .into_iter()
                .map(|item| {
                    item.get(&dom)
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|text| !text.is_empty())
                .collect();
            if !joined.is_empty() {
                out.insert(field.clone(), joined.join("\n"));
            }
        }
    }
    out
}

/// Parse comma-separated proxy URLs from `RUSTSCRAPLING_PROXIES`.
pub fn default_proxy_pool() -> Vec<String> {
    std::env::var("RUSTSCRAPLING_PROXIES")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Apply a matched playbook's headers to `request` without overwriting headers
/// explicitly set by the caller (case-insensitive).
pub fn apply_playbook_headers(
    request: &mut rustscrapling_http::HttpRequest,
    playbook: &PlaybookSpec,
) {
    for (name, value) in &playbook.headers {
        if !request
            .headers
            .keys()
            .any(|existing| existing.eq_ignore_ascii_case(name))
        {
            request.headers.insert(name.clone(), value.clone());
        }
    }
}

type ProxyClientCache =
    std::sync::Mutex<std::collections::HashMap<String, rustscrapling_http::HttpClient>>;

fn proxy_client_cache() -> &'static ProxyClientCache {
    static CACHE: std::sync::OnceLock<ProxyClientCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn proxy_cache_key(base: &rustscrapling_http::HttpOptions, proxy: &str) -> Option<String> {
    // Do not share cached clients when caller-supplied dynamic state (cookie jar
    // or custom destination resolver) is attached.
    if base.cookie_jar.is_some() || base.destination_resolver.is_some() {
        return None;
    }
    Some(format!(
        "{proxy}|{:?}|{}|{}|{}|{}|{}|{}|{:?}|{}|{}|{:?}|{}|{}|{:?}|{:?}|{}|{}|{:?}|{:?}",
        base.impersonate,
        base.stealthy_headers,
        base.retries,
        base.timeout.as_millis(),
        base.connect_timeout.as_millis(),
        base.read_timeout.as_millis(),
        base.follow_redirects,
        base.protocol,
        base.max_body_bytes,
        base.retry_non_idempotent,
        base.ca_bundle,
        base.verify_tls,
        base.cookie_store,
        base.safe_redirects,
        base.max_redirects,
        base.retry_on_status,
        base.block_internal_destinations,
        base.allowed_internal_hosts,
        base.dns_over_https,
    ))
}

fn http_client_for_proxy(
    base: &rustscrapling_http::HttpOptions,
    proxy: &str,
) -> Result<rustscrapling_http::HttpClient, crate::FetchError> {
    let cache_key = proxy_cache_key(base, proxy);
    if let Some(key) = cache_key.as_deref() {
        if let Ok(cache) = proxy_client_cache().lock() {
            if let Some(client) = cache.get(key) {
                return Ok(client.clone());
            }
        }
    }
    let mut options = base.clone();
    options.direct = false;
    options.proxy = Some(proxy.to_owned());
    options.proxies.clear();
    options.proxy_rotator = None;
    let client = rustscrapling_http::HttpClient::new(options).map_err(crate::FetchError::from)?;
    if let Some(key) = cache_key {
        if let Ok(mut cache) = proxy_client_cache().lock() {
            cache.insert(key, client.clone());
        }
    }
    Ok(client)
}

async fn select_proxy(
    registry: &PluginRegistry,
    proxy_pool: &[String],
    domain: &str,
    url: &str,
) -> Option<String> {
    if proxy_pool.is_empty() {
        return None;
    }
    let provider = registry.find_provider_by_capability("proxy_select", domain)?;
    let payload = serde_json::json!({
        "domain": domain,
        "url": url,
        "proxies": proxy_pool,
    });
    let resp = registry
        .invoke_plugin_async(&provider.id, PluginRequest::new("select", payload))
        .await
        .ok()?;
    if !resp.ok {
        return None;
    }
    resp.data
        .get("selected")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn report_proxy(
    registry: &PluginRegistry,
    domain: &str,
    proxy: &str,
    success: bool,
    elapsed_ms: u64,
) {
    let Some(provider) = registry.find_provider_by_capability("proxy_report", domain) else {
        return;
    };
    let payload = serde_json::json!({
        "proxy": proxy,
        "domain": domain,
        "success": success,
        "elapsed_ms": elapsed_ms,
    });
    let _ = registry
        .invoke_plugin_async(&provider.id, PluginRequest::new("report", payload))
        .await;
}

async fn try_challenge_hook(
    fetcher: &crate::Fetcher,
    registry: &PluginRegistry,
    request: &mut rustscrapling_http::HttpRequest,
    domain: &str,
    tier: crate::FetchTier,
    status: Option<u16>,
) -> Option<Result<crate::FetchResponse, crate::FetchError>> {
    let provider = registry.find_provider_by_capability("challenge_hook", domain)?;
    let payload = serde_json::json!({
        "url": request.url,
        "domain": domain,
        "status": status,
        "tier": tier,
    });
    let resp = registry
        .invoke_plugin_async(&provider.id, PluginRequest::new("solve", payload))
        .await
        .ok()?;
    if !resp.ok {
        return None;
    }
    if let Some(body) = resp
        .data
        .get("html")
        .or_else(|| resp.data.get("body"))
        .and_then(Value::as_str)
    {
        let resolved_status = resp
            .data
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|v| u16::try_from(v).ok())
            .unwrap_or(200);
        let final_url = resp
            .data
            .get("final_url")
            .and_then(Value::as_str)
            .unwrap_or(&request.url)
            .to_owned();
        let mut headers = Vec::new();
        if let Some(map) = resp.data.get("headers").and_then(Value::as_object) {
            for (k, v) in map {
                if let Some(val) = v.as_str() {
                    headers.push((k.clone(), val.to_owned()));
                }
            }
        }
        if !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        {
            headers.push(("content-type".into(), "text/html; charset=utf-8".into()));
        }
        let response = crate::FetchResponse {
            status: resolved_status,
            final_url,
            headers,
            body: body.as_bytes().to_vec(),
            tier,
            protocol: Some(format!("plugin:{}", provider.id)),
        };
        if crate::content_defect(
            response.status,
            &response.headers,
            &response.body,
            response.tier,
            &response.final_url,
        )
        .is_none()
        {
            return Some(Ok(response));
        }
        return None;
    }
    let mut mutated = false;
    if let Some(map) = resp.data.get("headers").and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(val) = v.as_str() {
                request.headers.insert(k.clone(), val.to_owned());
                mutated = true;
            }
        }
    }
    if let Some(cookie_str) = resp.data.get("cookie").and_then(Value::as_str) {
        request
            .headers
            .insert("Cookie".into(), cookie_str.to_owned());
        mutated = true;
    } else if let Some(cookies) = resp.data.get("cookies").and_then(Value::as_object) {
        let pairs: Vec<String> = cookies
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|val| format!("{k}={val}")))
            .collect();
        if !pairs.is_empty() {
            request.headers.insert("Cookie".into(), pairs.join("; "));
            mutated = true;
        }
    }
    if mutated {
        return Some(fetcher.fetch(request.clone(), tier).await);
    }
    None
}

/// Execute `fetcher.fetch` with LimitBreak-compatible plugin wiring (#47):
/// - Matches domain playbooks to inject default headers and `preferred_tier`.
/// - Invokes `proxy_select` / `proxy_report` providers when `proxy_pool` is non-empty.
/// - Invokes `challenge_hook` (`action: "solve"`) when a request is blocked.
pub async fn fetch_with_plugins(
    fetcher: &crate::Fetcher,
    registry: &PluginRegistry,
    proxy_pool: &[String],
    mut request: rustscrapling_http::HttpRequest,
    tier: crate::FetchTier,
) -> Result<crate::FetchResponse, crate::FetchError> {
    if !registry.has_entries() {
        return fetcher.fetch(request, tier).await;
    }
    let dom = url::Url::parse(&request.url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default();

    let mut effective_tier = tier;
    if let Some(playbook) = registry.match_playbook(&dom) {
        apply_playbook_headers(&mut request, playbook);
        if tier == crate::FetchTier::Auto && fetcher.learned_tier(&request.url).await.is_none() {
            if let Some(preferred) = playbook.preferred_fetch_tier() {
                // Only promote to Browser/Headed explicitly; HTTP remains Auto
                // so escalation still works if HTTP is blocked or needs rendering.
                if preferred != crate::FetchTier::Http {
                    effective_tier = preferred;
                }
            }
        }
    }

    // If an HTTP tier is being used and a `proxy_select` provider is active,
    // route the HTTP attempt through the selected proxy and report outcome.
    let use_proxy_plugin = matches!(
        effective_tier,
        crate::FetchTier::Http | crate::FetchTier::Auto
    );
    if use_proxy_plugin {
        if let Some(proxy) = select_proxy(registry, proxy_pool, &dom, &request.url).await {
            let started = Instant::now();
            let proxied = match http_client_for_proxy(fetcher.http_options(), &proxy) {
                Ok(client) => client
                    .request(request.clone())
                    .await
                    .map(crate::FetchResponse::from)
                    .map_err(crate::FetchError::from),
                Err(err) => Err(err),
            };
            let elapsed_ms = started.elapsed().as_millis() as u64;
            match proxied {
                Ok(resp) => {
                    let defect = if request.method == "HEAD" {
                        None
                    } else {
                        crate::content_defect(
                            resp.status,
                            &resp.headers,
                            &resp.body,
                            resp.tier,
                            &resp.final_url,
                        )
                    };
                    match defect {
                        None if (200..300).contains(&resp.status) => {
                            report_proxy(registry, &dom, &proxy, true, elapsed_ms).await;
                            return Ok(resp);
                        }
                        None => {
                            report_proxy(registry, &dom, &proxy, false, elapsed_ms).await;
                            if effective_tier == crate::FetchTier::Http {
                                return Ok(resp);
                            }
                        }
                        Some(err) if err.kind == crate::FetchErrorKind::Blocked => {
                            report_proxy(registry, &dom, &proxy, false, elapsed_ms).await;
                            if let Some(Ok(solved)) = try_challenge_hook(
                                fetcher,
                                registry,
                                &mut request,
                                &dom,
                                effective_tier,
                                err.status.or(Some(resp.status)),
                            )
                            .await
                            {
                                return Ok(solved);
                            }
                            if effective_tier == crate::FetchTier::Http {
                                return Err(err);
                            }
                        }
                        Some(err) => {
                            report_proxy(registry, &dom, &proxy, false, elapsed_ms).await;
                            if effective_tier == crate::FetchTier::Http {
                                return Err(err);
                            }
                        }
                    }
                }
                Err(err) => {
                    report_proxy(registry, &dom, &proxy, false, elapsed_ms).await;
                    if effective_tier == crate::FetchTier::Http {
                        return Err(err);
                    }
                }
            }
        }
    }

    match fetcher.fetch(request.clone(), effective_tier).await {
        Ok(resp) => Ok(resp),
        Err(err) if err.kind == crate::FetchErrorKind::Blocked => {
            if let Some(solved) = try_challenge_hook(
                fetcher,
                registry,
                &mut request,
                &dom,
                effective_tier,
                err.status,
            )
            .await
            {
                return solved;
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

struct PersistentWorker {
    child: Child,
    stdin: std::io::BufWriter<std::process::ChildStdin>,
    stdout: std::io::BufReader<std::process::ChildStdout>,
}

impl PersistentWorker {
    fn spawn(plugin: &PluginManifest) -> Result<Self, String> {
        let plugin_id = &plugin.id;
        let parts: Vec<&str> = plugin.entry.split_whitespace().collect();
        if parts.is_empty() {
            return Err(format!("plugin '{plugin_id}' has empty entry command"));
        }
        let mut cmd = Command::new(parts[0]);
        if parts.len() > 1 {
            cmd.args(&parts[1..]);
        }
        if let Some(dir) = &plugin.base_dir {
            cmd.current_dir(dir);
        }
        cmd.env("RUSTSCRAPLING_PLUGIN_PERSISTENT", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "spawning persistent plugin '{plugin_id}' ({}): {e}",
                plugin.entry
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("persistent plugin '{plugin_id}' missing stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("persistent plugin '{plugin_id}' missing stdout"))?;
        Ok(Self {
            child,
            stdin: std::io::BufWriter::new(stdin),
            stdout: std::io::BufReader::new(stdout),
        })
    }

    fn exchange(&mut self, request: &PluginRequest) -> Result<PluginResponse, String> {
        use std::io::BufRead;
        let mut line = serde_json::to_string(request)
            .map_err(|e| format!("serializing plugin request: {e}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .map_err(|e| format!("writing to persistent plugin: {e}"))?;
        self.stdin
            .flush()
            .map_err(|e| format!("flushing persistent plugin: {e}"))?;
        let mut resp_line = String::new();
        let n = self
            .stdout
            .read_line(&mut resp_line)
            .map_err(|e| format!("reading from persistent plugin: {e}"))?;
        if n == 0 {
            return Err("persistent plugin closed stdout (EOF)".into());
        }
        if resp_line.len() as u64 > MAX_PLUGIN_OUTPUT {
            return Err(format!("output exceeded {MAX_PLUGIN_OUTPUT} bytes"));
        }
        serde_json::from_str::<PluginResponse>(&resp_line)
            .map_err(|e| format!("invalid JSON response from persistent plugin: {e}"))
    }

    fn kill_and_wait(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for PersistentWorker {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

fn persistent_worker_pool() -> &'static std::sync::Mutex<
    std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<Option<PersistentWorker>>>>,
> {
    static POOL: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::HashMap<
                String,
                std::sync::Arc<std::sync::Mutex<Option<PersistentWorker>>>,
            >,
        >,
    > = std::sync::OnceLock::new();
    POOL.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn worker_key(plugin: &PluginManifest) -> String {
    let dir = plugin
        .base_dir
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{}|{}|{}", plugin.id, dir, plugin.entry)
}

fn invoke_persistent(
    plugin: &PluginManifest,
    request: &PluginRequest,
) -> Result<PluginResponse, String> {
    let key = worker_key(plugin);
    let slot = {
        let mut pool = persistent_worker_pool()
            .lock()
            .map_err(|_| "persistent plugin pool poisoned".to_string())?;
        pool.entry(key)
            .or_insert_with(|| std::sync::Arc::new(std::sync::Mutex::new(None)))
            .clone()
    };
    let mut guard = slot
        .lock()
        .map_err(|_| format!("persistent plugin '{}' lock poisoned", plugin.id))?;
    // Try existing worker first; if it exited or failed I/O, respawn once.
    for attempt in 0..2 {
        if guard.is_none() {
            *guard = Some(PersistentWorker::spawn(plugin)?);
        }
        let worker = guard.as_mut().expect("worker initialized");
        match worker.exchange(request) {
            Ok(resp) => return Ok(resp),
            Err(err) => {
                if let Some(mut dead) = guard.take() {
                    dead.kill_and_wait();
                }
                if attempt == 1 {
                    return Err(format!("plugin '{}': {err}", plugin.id));
                }
            }
        }
    }
    Err(format!("plugin '{}': worker retry exhausted", plugin.id))
}

/// In-process Rust EWMA weighted proxy rotator matching LimitBreak's
/// `providers/proxy_rotator.py` scoring and 3-failure 60s cooldown contract (#48).
#[derive(Debug, Clone)]
struct NativeProxyStats {
    ok: u64,
    fail: u64,
    ewma_ms: f64,
    cooldown_until_secs: f64,
}

impl Default for NativeProxyStats {
    fn default() -> Self {
        Self {
            ok: 1,
            fail: 0,
            ewma_ms: 100.0,
            cooldown_until_secs: 0.0,
        }
    }
}

impl NativeProxyStats {
    fn score(&self, now_secs: f64) -> f64 {
        if self.cooldown_until_secs > now_secs {
            return -1.0;
        }
        let denom = (self.ok + self.fail).max(1) as f64;
        (self.ok as f64 / denom) - (self.ewma_ms / 10_000.0)
    }
}

fn native_proxy_state(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, NativeProxyStats>> {
    static STATE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, NativeProxyStats>>,
    > = std::sync::OnceLock::new();
    STATE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn now_secs_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn invoke_native_builtin(
    plugin: &PluginManifest,
    request: &PluginRequest,
) -> Option<Result<PluginResponse, String>> {
    let is_proxy_rotator = plugin.id == "weighted-proxy-rotator"
        || plugin
            .capabilities
            .iter()
            .any(|c| c == "proxy_select" || c == "proxy_report");
    if !is_proxy_rotator {
        return None;
    }
    let now = now_secs_f64();
    let mut state = match native_proxy_state().lock() {
        Ok(guard) => guard,
        Err(_) => return Some(Err("native proxy rotator lock poisoned".into())),
    };
    let resp = match request.action.as_str() {
        "health" => PluginResponse {
            contract_version: PLUGIN_CONTRACT_VERSION,
            ok: true,
            data: serde_json::json!({ "tracked": state.len(), "runtime": "native" }),
            error: None,
        },
        "select" => {
            let proxies: Vec<String> = request
                .payload
                .get("proxies")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if proxies.is_empty() {
                PluginResponse {
                    contract_version: PLUGIN_CONTRACT_VERSION,
                    ok: false,
                    data: Value::Null,
                    error: Some("no proxies provided".into()),
                }
            } else {
                let mut ranked = proxies;
                ranked.sort_by(|a, b| {
                    let sa = state.get(a).cloned().unwrap_or_default().score(now);
                    let sb = state.get(b).cloned().unwrap_or_default().score(now);
                    sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
                });
                let selected = ranked[0].clone();
                PluginResponse {
                    contract_version: PLUGIN_CONTRACT_VERSION,
                    ok: true,
                    data: serde_json::json!({ "selected": selected, "ranked": ranked }),
                    error: None,
                }
            }
        }
        "report" => {
            let proxy = request
                .payload
                .get("proxy")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let success = request
                .payload
                .get("success")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let elapsed_ms = request
                .payload
                .get("elapsed_ms")
                .and_then(Value::as_f64)
                .unwrap_or(100.0);
            let entry = state
                .entry(proxy.clone())
                .or_insert_with(|| NativeProxyStats {
                    ok: 0,
                    fail: 0,
                    ewma_ms: elapsed_ms,
                    cooldown_until_secs: 0.0,
                });
            if success {
                entry.ok = entry.ok.saturating_add(1);
                entry.cooldown_until_secs = 0.0;
            } else {
                entry.fail = entry.fail.saturating_add(1);
                if entry.fail >= 3 {
                    entry.cooldown_until_secs = now + 60.0;
                }
            }
            entry.ewma_ms = 0.3 * elapsed_ms + 0.7 * entry.ewma_ms;
            PluginResponse {
                contract_version: PLUGIN_CONTRACT_VERSION,
                ok: true,
                data: serde_json::json!({
                    "proxy": proxy,
                    "stats": {
                        "ok": entry.ok,
                        "fail": entry.fail,
                        "ewma_ms": entry.ewma_ms,
                        "cooldown_until": entry.cooldown_until_secs,
                    }
                }),
                error: None,
            }
        }
        other => PluginResponse {
            contract_version: PLUGIN_CONTRACT_VERSION,
            ok: false,
            data: Value::Null,
            error: Some(format!("unknown action: {other}")),
        },
    };
    Some(Ok(resp))
}

struct BoundedOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Feed `input` to the child and collect its output on separate threads (so
/// neither side can block on a full pipe), killing it at `timeout` or when an
/// output stream exceeds `MAX_PLUGIN_OUTPUT`.
fn run_bounded(
    child: &mut Child,
    input: Vec<u8>,
    timeout: Duration,
) -> Result<BoundedOutput, String> {
    fn collect(
        stream: Option<impl Read + Send + 'static>,
    ) -> std::thread::JoinHandle<Result<Vec<u8>, String>> {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(stream) = stream {
                stream
                    .take(MAX_PLUGIN_OUTPUT + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("reading output: {e}"))?;
            }
            Ok(buf)
        })
    }
    let stdin = child.stdin.take();
    let writer = std::thread::spawn(move || {
        if let Some(mut stdin) = stdin {
            // A plugin may exit without reading its input; that is its answer,
            // not a write failure.
            let _ = stdin.write_all(&input);
        }
    });
    let stdout = collect(child.stdout.take());
    let stderr = collect(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|e| format!("waiting: {e}"))? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {} ms", timeout.as_millis()));
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    };
    let _ = writer.join();
    let stdout = stdout
        .join()
        .map_err(|_| "stdout reader panicked".to_string())??;
    let stderr = stderr
        .join()
        .map_err(|_| "stderr reader panicked".to_string())??;
    if stdout.len() as u64 > MAX_PLUGIN_OUTPUT || stderr.len() as u64 > MAX_PLUGIN_OUTPUT {
        return Err(format!("output exceeded {MAX_PLUGIN_OUTPUT} bytes"));
    }
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
    })
}

pub fn domain_matches(pattern: &str, domain: &str) -> bool {
    let pat = pattern.trim().to_ascii_lowercase();
    let dom = domain.trim().to_ascii_lowercase();
    if pat == "*" || pat == dom {
        return true;
    }
    if let Some(suffix) = pat.strip_prefix("*.") {
        return dom == suffix || dom.ends_with(&format!(".{suffix}"));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-plugins-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn manifest(id: &str, entry: &str, timeout_ms: u64) -> String {
        format!(
            r#"{{"contract_version":1,"id":"{id}","kind":"provider","version":"0.1.0","entry":"{entry}","timeout_ms":{timeout_ms}}}"#
        )
    }

    #[test]
    fn loads_playbooks_and_executes_json_plugin() {
        let dir = scratch("echo");
        std::fs::create_dir_all(dir.join("providers")).unwrap();
        std::fs::create_dir_all(dir.join("playbooks")).unwrap();
        std::fs::write(
            dir.join("providers/echo.py"),
            "import sys, json\nreq = json.load(sys.stdin)\nprint(json.dumps({'contract_version': 1, 'ok': True, 'data': {'echo': req['action']}}))\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("providers/echo.plugin.json"),
            manifest("echo-provider", "python3 providers/echo.py", 15_000),
        )
        .unwrap();
        std::fs::write(
            dir.join("playbooks/docs.playbook.json"),
            r#"{"contract_version":1,"id":"docs","domain_pattern":"*.docs.rs","preferred_tier":"http"}"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        assert_eq!(reg.plugins.len(), 1);
        assert!(reg.match_playbook("sub.docs.rs").is_some());
        assert!(reg.match_playbook("example.com").is_none());
        let resp = reg
            .invoke_plugin(
                "echo-provider",
                &PluginRequest::new("ping", serde_json::json!({})),
            )
            .unwrap();
        assert!(resp.ok);
        assert_eq!(resp.data["echo"], "ping");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plugin_that_overruns_its_timeout_is_killed() {
        let dir = scratch("timeout");
        std::fs::write(
            dir.join("slow.plugin.json"),
            manifest("slow", "sleep 30", 200),
        )
        .unwrap();
        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        let started = Instant::now();
        let error = reg
            .invoke_plugin("slow", &PluginRequest::new("ping", serde_json::json!({})))
            .unwrap_err();
        assert!(error.contains("timed out"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_large_request_does_not_deadlock_a_plugin_that_answers_first() {
        // `true` exits without reading stdin; a synchronous write of a payload
        // larger than the pipe buffer would block or fail before the wait.
        let dir = scratch("large");
        std::fs::write(
            dir.join("quiet.plugin.json"),
            manifest("quiet", "true", 5_000),
        )
        .unwrap();
        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        let payload = serde_json::json!({ "blob": "x".repeat(4 * 1024 * 1024) });
        let error = reg
            .invoke_plugin("quiet", &PluginRequest::new("ping", payload))
            .unwrap_err();
        assert!(error.contains("invalid JSON response"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_loop_does_not_hang_the_scan() {
        let dir = scratch("loop");
        std::os::unix::fs::symlink(&dir, dir.join("again")).unwrap();
        std::fs::write(dir.join("ok.plugin.json"), manifest("ok", "true", 1_000)).unwrap();
        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        assert_eq!(reg.plugins.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_manifest_is_reported() {
        let dir = scratch("broken");
        std::fs::write(dir.join("bad.plugin.json"), "{not json").unwrap();
        let error = PluginRegistry::load_from_dir(&dir).unwrap_err();
        assert!(error.contains("bad.plugin.json"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
