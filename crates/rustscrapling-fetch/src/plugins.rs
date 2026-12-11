//! Core executable plugin registry and declarative playbook loader (§5.1–§5.2, D-060).
//!
//! Bundled extensions live under `extensions/limitbreak/`. Playbooks are
//! standard (D-062); executable plugin manifests (`contract_version: 1`,
//! JSON over stdin/stdout) are loaded only with `--limitbreak` /
//! `RUSTSCRAPLING_LIMITBREAK=1`.
//!
//! Plugins default to one-shot invocation (`protocol: "oneshot"`), or opt into
//! a persistent newline-delimited JSON worker (`protocol: "ndjson"`) so a
//! Python provider pays interpreter startup once instead of per call (#48).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub const PLUGIN_CONTRACT_VERSION: u32 = 1;

/// A plugin that prints more than this on stdout or stderr is stopped.
const MAX_PLUGIN_OUTPUT: u64 = 16 * 1024 * 1024;
/// Bounded stderr tail retained for persistent workers so a noisy worker never
/// blocks on a full pipe and crashes still report diagnostic context.
const MAX_WORKER_STDERR_TAIL: usize = 4096;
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

/// Wire framing between the host and an executable plugin (#48).
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PluginProtocol {
    /// Spawn a fresh process per request, write one JSON document, read one JSON document.
    #[default]
    Oneshot,
    /// Keep a long-lived worker process alive per plugin id, exchanging one
    /// compact JSON object per line (`\n`-delimited) on stdin and stdout.
    Ndjson,
}

/// When a `fetch_handler` plugin runs relative to the normal fetch ladder (#314).
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FetchHandlerWhen {
    /// Always delegate matching URLs to the handler; never fall back on failure.
    Always,
    /// Try the handler first; fall back to normal fetch on failure.
    #[default]
    Prefer,
    /// Run normal fetch first; invoke the handler only when normal fetch fails.
    Fallback,
}

impl FetchHandlerWhen {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::Prefer => "prefer",
            Self::Fallback => "fallback",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PluginManifest {
    #[serde(alias = "schema_version")]
    pub contract_version: u32,
    pub id: String,
    pub kind: PluginKind,
    #[serde(default)]
    pub version: String,
    /// Command executed when invoking this plugin, split on whitespace (no
    /// shell, no quoting). It runs with the plugin root as working directory.
    pub entry: String,
    #[serde(default)]
    pub domain_patterns: Vec<String>,
    /// Optional regex matched against the target URL for `fetch_handler` plugins (#314).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_pattern: Option<String>,
    /// Invocation policy for `fetch_handler` plugins (`always`, `prefer`, `fallback`) (#314).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<FetchHandlerWhen>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Wall-clock limit for one invocation; the plugin is killed when it is exceeded.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Execution protocol: `oneshot` (default) or persistent `ndjson` worker (#48).
    #[serde(default)]
    pub protocol: PluginProtocol,
    /// The plugin root the manifest was found under (set at load time, not
    /// serialized); `entry` runs with it as working directory.
    #[serde(skip)]
    pub base_dir: Option<PathBuf>,
}

impl PluginManifest {
    /// Whether this manifest is an enabled `fetch_handler` plugin (#314).
    pub fn is_fetch_handler(&self) -> bool {
        self.enabled && self.capabilities.iter().any(|c| c == "fetch_handler")
    }

    /// Effective `when` policy for a `fetch_handler` plugin (defaults to `prefer`).
    pub fn effective_when(&self) -> FetchHandlerWhen {
        self.when.unwrap_or(FetchHandlerWhen::Prefer)
    }
}

/// Structured document returned by a `fetch_handler` plugin (#314).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchHandlerOutput {
    pub status: u16,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub markdown: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

/// Typed failure classification for `fetch_handler` plugin execution (#314).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchHandlerErrorKind {
    InvalidPattern,
    Spawn,
    Timeout,
    NonZeroExit,
    OutputLimit,
    InvalidJson,
    HandlerFailed,
    InvalidResponse,
}

impl FetchHandlerErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidPattern => "invalid_pattern",
            Self::Spawn => "spawn",
            Self::Timeout => "timeout",
            Self::NonZeroExit => "non_zero_exit",
            Self::OutputLimit => "output_limit",
            Self::InvalidJson => "invalid_json",
            Self::HandlerFailed => "handler_failed",
            Self::InvalidResponse => "invalid_response",
        }
    }
}

/// Typed error returned when matching or executing a `fetch_handler` plugin (#314).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchHandlerError {
    pub plugin_id: String,
    pub kind: FetchHandlerErrorKind,
    pub exit_code: Option<i32>,
    pub message: String,
}

impl FetchHandlerError {
    pub fn new(
        plugin_id: impl Into<String>,
        kind: FetchHandlerErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            kind,
            exit_code: None,
            message: message.into(),
        }
    }

    pub fn with_exit_code(mut self, exit_code: Option<i32>) -> Self {
        self.exit_code = exit_code;
        self
    }
}

impl std::fmt::Display for FetchHandlerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "fetch_handler '{}' ({}): {}",
            self.plugin_id,
            self.kind.as_str(),
            self.message
        )
    }
}

impl std::error::Error for FetchHandlerError {}

fn default_true() -> bool {
    true
}

fn default_timeout_ms() -> u64 {
    15_000
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybookScrollSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_ms: Option<u64>,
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
    #[serde(default)]
    pub alternates: Vec<crate::playbook::AlternateRule>,
    /// Custom CSS selectors for rejecting/dismissing consent banners (#133).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub consent_selectors: Vec<String>,
    /// Custom CSS selectors for safe in-page prose expand buttons (#133).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expand_selectors: Vec<String>,
    /// Optional custom lazy-load scroll settings for this domain (#133).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll: Option<PlaybookScrollSpec>,
    /// Optional authenticated acquisition hints and SSO selectors (#122 §3.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<crate::auth::PlaybookAuthSpec>,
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

#[derive(Default)]
struct WorkerPool {
    workers: Mutex<HashMap<String, Arc<Mutex<Option<PersistentWorker>>>>>,
}

impl std::fmt::Debug for WorkerPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.workers.lock().map(|m| m.len()).unwrap_or(0);
        f.debug_struct("WorkerPool")
            .field("active_slots", &count)
            .finish()
    }
}

impl WorkerPool {
    fn slot(&self, plugin_id: &str) -> Arc<Mutex<Option<PersistentWorker>>> {
        let mut map = self
            .workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(
            map.entry(plugin_id.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(None))),
        )
    }

    fn shutdown_all(&self) {
        let slots: Vec<Arc<Mutex<Option<PersistentWorker>>>> = {
            let mut map = self
                .workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.drain().map(|(_, slot)| slot).collect()
        };
        for slot in slots {
            let mut guard = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = guard.take();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

enum WorkerLine {
    Line(String),
    Eof,
    Error(String),
}

struct PersistentWorker {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<WorkerLine>,
    stderr_tail: Arc<Mutex<VecDeque<u8>>>,
}

impl PersistentWorker {
    fn spawn(plugin: &PluginManifest) -> Result<Self, String> {
        let mut cmd = build_plugin_command(plugin)?;
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawning plugin '{}' ({}): {e}", plugin.id, plugin.entry))?;
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("plugin '{}' stdout pipe unavailable", plugin.id))?;
        let stderr = child.stderr.take();

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                let mut limited = (&mut reader).take(MAX_PLUGIN_OUTPUT + 1);
                match limited.read_until(b'\n', &mut buf) {
                    Ok(0) => {
                        let _ = tx.send(WorkerLine::Eof);
                        break;
                    }
                    Ok(_) => {
                        if buf.len() as u64 > MAX_PLUGIN_OUTPUT {
                            let _ = tx.send(WorkerLine::Error(format!(
                                "output exceeded {MAX_PLUGIN_OUTPUT} bytes"
                            )));
                            break;
                        }
                        if buf.ends_with(b"\n") {
                            buf.pop();
                            if buf.ends_with(b"\r") {
                                buf.pop();
                            }
                        }
                        let line = String::from_utf8_lossy(&buf).into_owned();
                        if tx.send(WorkerLine::Line(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(WorkerLine::Error(format!("reading output: {e}")));
                        break;
                    }
                }
            }
        });

        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(mut stderr) = stderr {
            let sink = Arc::clone(&stderr_tail);
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = stderr.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut tail = sink
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    tail.extend(&buf[..n]);
                    let excess = tail.len().saturating_sub(MAX_WORKER_STDERR_TAIL);
                    tail.drain(..excess);
                }
            });
        }

        Ok(Self {
            child,
            stdin,
            lines: rx,
            stderr_tail,
        })
    }

    fn stderr_snippet(&self) -> String {
        let tail = self
            .stderr_tail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bytes: Vec<u8> = tail.iter().copied().collect();
        String::from_utf8_lossy(&bytes).trim().to_owned()
    }

    fn call(
        &mut self,
        plugin_id: &str,
        request_line: &[u8],
        timeout: Duration,
    ) -> Result<PluginResponse, WorkerCallError> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err(WorkerCallError::Broken("worker stdin closed".into()));
        };
        if let Err(e) = stdin.write_all(request_line).and_then(|()| stdin.flush()) {
            return Err(WorkerCallError::Broken(format!(
                "writing request to persistent worker: {e}"
            )));
        }
        match self.lines.recv_timeout(timeout) {
            Ok(WorkerLine::Line(line)) => {
                serde_json::from_str::<PluginResponse>(&line).map_err(|e| {
                    WorkerCallError::Protocol(format!(
                        "invalid JSON response from plugin '{plugin_id}': {e}"
                    ))
                })
            }
            Ok(WorkerLine::Eof) => {
                let stderr = self.stderr_snippet();
                let detail = if stderr.is_empty() {
                    "persistent worker exited before answering".to_owned()
                } else {
                    format!("persistent worker exited before answering: {stderr}")
                };
                Err(WorkerCallError::Broken(detail))
            }
            Ok(WorkerLine::Error(msg)) => Err(WorkerCallError::Fatal(msg)),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(WorkerCallError::Fatal(format!(
                "timed out after {} ms",
                timeout.as_millis()
            ))),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let stderr = self.stderr_snippet();
                let detail = if stderr.is_empty() {
                    "persistent worker closed stdout".to_owned()
                } else {
                    format!("persistent worker closed stdout: {stderr}")
                };
                Err(WorkerCallError::Broken(detail))
            }
        }
    }
}

impl Drop for PersistentWorker {
    fn drop(&mut self) {
        // Close stdin first so well-behaved workers see EOF, then ensure termination.
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

enum WorkerCallError {
    /// Transport/EOF error on an already-live worker (eligible for one clean respawn).
    Broken(String),
    /// Invalid JSON returned by the worker.
    Protocol(String),
    /// Timeout or output-limit violation: kill and report immediately without retrying.
    Fatal(String),
}

impl WorkerCallError {
    fn into_message(self, plugin_id: &str) -> String {
        match self {
            Self::Broken(msg) | Self::Fatal(msg) => format!("plugin '{plugin_id}': {msg}"),
            Self::Protocol(msg) => msg,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct PluginRegistry {
    pub plugins: Vec<PluginManifest>,
    pub playbooks: Vec<PlaybookSpec>,
    /// Precompiled `url_pattern` regexes keyed by plugin ID (`Result<Regex, String>`
    /// so invalid patterns are recorded once at load time and surfaced on dispatch
    /// as `FetchHandlerErrorKind::InvalidPattern`).
    compiled_url_patterns: HashMap<String, Result<regex::Regex, String>>,
    workers: Arc<WorkerPool>,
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
                    if let Some(raw_pattern) = &manifest.url_pattern {
                        let compiled = regex::Regex::new(raw_pattern)
                            .map_err(|e| format!("invalid url_pattern '{raw_pattern}': {e}"));
                        self.compiled_url_patterns
                            .insert(manifest.id.clone(), compiled);
                    }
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

    pub fn plugins_with_capability(&self, capability: &str) -> Vec<&PluginManifest> {
        self.plugins
            .iter()
            .filter(|p| p.enabled && p.capabilities.iter().any(|c| c == capability))
            .collect()
    }

    /// Find the first enabled `fetch_handler` plugin matching `target_url` (#314).
    ///
    /// Matching checks `domain_patterns` against the parsed URL host (via
    /// [`domain_matches`]) and, when present, `url_pattern` as a regex against
    /// `target_url`. A handler with neither `domain_patterns` nor `url_pattern`
    /// is skipped so it cannot accidentally hijack unrelated URLs.
    pub fn match_fetch_handler(
        &self,
        target_url: &str,
    ) -> Result<Option<&PluginManifest>, FetchHandlerError> {
        let Ok(parsed) = url::Url::parse(target_url) else {
            return Ok(None);
        };
        let Some(host) = parsed.host_str() else {
            return Ok(None);
        };
        for plugin in self.plugins.iter().filter(|p| p.is_fetch_handler()) {
            if !plugin.domain_patterns.is_empty() {
                if !plugin
                    .domain_patterns
                    .iter()
                    .any(|pat| domain_matches(pat, host))
                {
                    continue;
                }
            } else if plugin.url_pattern.is_none() {
                continue;
            }
            if let Some(raw_pattern) = &plugin.url_pattern {
                let matched = match self.compiled_url_patterns.get(&plugin.id) {
                    Some(Ok(re)) => re.is_match(target_url),
                    Some(Err(msg)) => {
                        return Err(FetchHandlerError::new(
                            &plugin.id,
                            FetchHandlerErrorKind::InvalidPattern,
                            msg.clone(),
                        ));
                    }
                    None => {
                        let re = regex::Regex::new(raw_pattern).map_err(|e| {
                            FetchHandlerError::new(
                                &plugin.id,
                                FetchHandlerErrorKind::InvalidPattern,
                                format!("invalid url_pattern '{raw_pattern}': {e}"),
                            )
                        })?;
                        re.is_match(target_url)
                    }
                };
                if !matched {
                    continue;
                }
            }
            return Ok(Some(plugin));
        }
        Ok(None)
    }

    /// Invoke a `fetch_handler` plugin without a shell, enforcing timeout and
    /// output-size limits, and returning a structured [`FetchHandlerOutput`]
    /// or a typed [`FetchHandlerError`] (#314).
    pub fn invoke_fetch_handler(
        &self,
        plugin: &PluginManifest,
        target_url: &str,
        tier: &str,
        timeout_override: Option<Duration>,
    ) -> Result<FetchHandlerOutput, FetchHandlerError> {
        let request = PluginRequest::new(
            "fetch",
            serde_json::json!({
                "url": target_url,
                "tier": tier,
            }),
        );
        let plugin_timeout = Duration::from_millis(plugin.timeout_ms.max(1));
        let effective_timeout = match timeout_override {
            Some(limit) if !limit.is_zero() => plugin_timeout.min(limit),
            _ => plugin_timeout,
        };
        match plugin.protocol {
            PluginProtocol::Ndjson => {
                let resp = self
                    .invoke_ndjson_with_timeout(plugin, &request, effective_timeout)
                    .map_err(|msg| classify_worker_error(&plugin.id, msg))?;
                parse_fetch_handler_plugin_response(&plugin.id, target_url, resp)
            }
            PluginProtocol::Oneshot => {
                invoke_fetch_handler_oneshot(plugin, target_url, &request, effective_timeout)
            }
        }
    }

    pub fn match_playbook(&self, domain: &str) -> Option<&PlaybookSpec> {
        let low = domain.to_ascii_lowercase();
        self.playbooks
            .iter()
            .find(|pb| domain_matches(&pb.domain_pattern, &low))
    }

    /// Terminate and reap all currently running persistent plugin workers.
    pub fn shutdown_workers(&self) {
        self.workers.shutdown_all();
    }

    /// Execute an enabled plugin using the versioned JSON-over-stdin/stdout
    /// protocol. The plugin is killed when it runs past `timeout_ms` or prints
    /// more than 16 MiB.
    ///
    /// Plugins with `protocol: "ndjson"` reuse a persistent worker process
    /// across calls so interpreter startup is paid once (#48).
    pub fn invoke_plugin(
        &self,
        plugin_id: &str,
        request: &PluginRequest,
    ) -> Result<PluginResponse, String> {
        let plugin = self
            .find_plugin(plugin_id)
            .ok_or_else(|| format!("enabled plugin '{plugin_id}' not found"))?;

        match plugin.protocol {
            PluginProtocol::Oneshot => invoke_oneshot(plugin, request),
            PluginProtocol::Ndjson => self.invoke_ndjson(plugin, request),
        }
    }

    /// Execute a batch of requests against an enabled plugin (#48).
    ///
    /// - `protocol: "ndjson"` plugins stream all requests through their
    ///   persistent worker without spawning extra processes.
    /// - `protocol: "oneshot"` plugins advertising the `"batch"` capability
    ///   receive a single `action: "batch"` invocation with
    ///   `payload: { "requests": [...] }`.
    /// - Legacy `oneshot` plugins fall back to sequential calls.
    pub fn invoke_plugin_batch(
        &self,
        plugin_id: &str,
        requests: &[PluginRequest],
    ) -> Result<Vec<PluginResponse>, String> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let plugin = self
            .find_plugin(plugin_id)
            .ok_or_else(|| format!("enabled plugin '{plugin_id}' not found"))?;

        match plugin.protocol {
            PluginProtocol::Ndjson => {
                let mut responses = Vec::with_capacity(requests.len());
                for request in requests {
                    responses.push(self.invoke_ndjson(plugin, request)?);
                }
                Ok(responses)
            }
            PluginProtocol::Oneshot if plugin.capabilities.iter().any(|cap| cap == "batch") => {
                let batch_req =
                    PluginRequest::new("batch", serde_json::json!({ "requests": requests }));
                let resp = invoke_oneshot(plugin, &batch_req)?;
                if !resp.ok {
                    return Err(format!(
                        "plugin '{plugin_id}' batch failed: {}",
                        resp.error.unwrap_or_else(|| "unknown error".into())
                    ));
                }
                let raw_list = if resp.data.is_array() {
                    resp.data
                } else if let Some(list) = resp.data.get("responses") {
                    list.clone()
                } else {
                    return Err(format!(
                        "plugin '{plugin_id}' batch response must be an array or {{\"responses\": [...]}}"
                    ));
                };
                let parsed: Vec<PluginResponse> =
                    serde_json::from_value(raw_list).map_err(|e| {
                        format!("invalid batch response from plugin '{plugin_id}': {e}")
                    })?;
                if parsed.len() != requests.len() {
                    return Err(format!(
                        "plugin '{plugin_id}' batch returned {} responses for {} requests",
                        parsed.len(),
                        requests.len()
                    ));
                }
                Ok(parsed)
            }
            PluginProtocol::Oneshot => {
                let mut responses = Vec::with_capacity(requests.len());
                for request in requests {
                    responses.push(invoke_oneshot(plugin, request)?);
                }
                Ok(responses)
            }
        }
    }

    fn invoke_ndjson(
        &self,
        plugin: &PluginManifest,
        request: &PluginRequest,
    ) -> Result<PluginResponse, String> {
        self.invoke_ndjson_with_timeout(plugin, request, Duration::from_millis(plugin.timeout_ms))
    }

    fn invoke_ndjson_with_timeout(
        &self,
        plugin: &PluginManifest,
        request: &PluginRequest,
        timeout: Duration,
    ) -> Result<PluginResponse, String> {
        let mut req_line = serde_json::to_string(request)
            .map_err(|e| format!("serializing plugin request: {e}"))?;
        req_line.push('\n');
        let slot = self.workers.slot(&plugin.id);
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for attempt in 0..2 {
            let reused = guard.is_some();
            if guard.is_none() {
                *guard = Some(PersistentWorker::spawn(plugin)?);
            }
            let worker = guard.as_mut().expect("worker initialized above");
            match worker.call(&plugin.id, req_line.as_bytes(), timeout) {
                Ok(resp) => return Ok(resp),
                Err(WorkerCallError::Broken(reason)) if reused && attempt == 0 => {
                    // An idle worker exited or broke its pipe between calls;
                    // drop/reap it and retry once on a fresh process.
                    let _ = reason;
                    guard.take();
                    continue;
                }
                Err(err) => {
                    // Evict any broken, timed-out, or desynchronized worker so
                    // the next call starts cleanly.
                    guard.take();
                    return Err(err.into_message(&plugin.id));
                }
            }
        }
        Err(format!("plugin '{}': worker retry exhausted", plugin.id))
    }
}

fn build_plugin_command(plugin: &PluginManifest) -> Result<Command, String> {
    let parts: Vec<&str> = plugin.entry.split_whitespace().collect();
    if parts.is_empty() {
        return Err(format!("plugin '{}' has empty entry command", plugin.id));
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
    Ok(cmd)
}

fn invoke_oneshot(
    plugin: &PluginManifest,
    request: &PluginRequest,
) -> Result<PluginResponse, String> {
    let mut cmd = build_plugin_command(plugin)?;
    let req_json =
        serde_json::to_string(request).map_err(|e| format!("serializing plugin request: {e}"))?;
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawning plugin '{}' ({}): {e}", plugin.id, plugin.entry))?;
    let output = run_bounded(
        &mut child,
        req_json.into_bytes(),
        Duration::from_millis(plugin.timeout_ms),
    )
    .map_err(|e| format!("plugin '{}': {e}", plugin.id))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "plugin '{}' exited with {}: {err}",
            plugin.id, output.status
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str::<PluginResponse>(&stdout)
        .map_err(|e| format!("invalid JSON response from plugin '{}': {e}", plugin.id))
}

fn invoke_fetch_handler_oneshot(
    plugin: &PluginManifest,
    target_url: &str,
    request: &PluginRequest,
    timeout: Duration,
) -> Result<FetchHandlerOutput, FetchHandlerError> {
    let mut cmd = build_plugin_command(plugin)
        .map_err(|msg| FetchHandlerError::new(&plugin.id, FetchHandlerErrorKind::Spawn, msg))?;
    let req_json = serde_json::to_string(request).map_err(|e| {
        FetchHandlerError::new(
            &plugin.id,
            FetchHandlerErrorKind::Spawn,
            format!("serializing plugin request: {e}"),
        )
    })?;
    let mut child = cmd.spawn().map_err(|e| {
        FetchHandlerError::new(
            &plugin.id,
            FetchHandlerErrorKind::Spawn,
            format!("spawning plugin '{}' ({}): {e}", plugin.id, plugin.entry),
        )
    })?;
    let output = run_bounded(&mut child, req_json.into_bytes(), timeout).map_err(|msg| {
        let kind = if msg.contains("timed out") {
            FetchHandlerErrorKind::Timeout
        } else if msg.contains("output exceeded") {
            FetchHandlerErrorKind::OutputLimit
        } else {
            FetchHandlerErrorKind::Spawn
        };
        FetchHandlerError::new(&plugin.id, kind, msg)
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr_trimmed = stderr.trim();
        let detail = if stderr_trimmed.is_empty() {
            format!("exited with {}", output.status)
        } else {
            let truncated: String = stderr_trimmed.chars().take(400).collect();
            format!("exited with {}: {truncated}", output.status)
        };
        return Err(
            FetchHandlerError::new(&plugin.id, FetchHandlerErrorKind::NonZeroExit, detail)
                .with_exit_code(output.status.code()),
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let raw: Value = serde_json::from_str(&stdout).map_err(|e| {
        FetchHandlerError::new(
            &plugin.id,
            FetchHandlerErrorKind::InvalidJson,
            format!("invalid JSON response: {e}"),
        )
    })?;
    parse_fetch_handler_value(&plugin.id, target_url, raw)
}

fn classify_worker_error(plugin_id: &str, msg: String) -> FetchHandlerError {
    let kind = if msg.contains("timed out") {
        FetchHandlerErrorKind::Timeout
    } else if msg.contains("output exceeded") {
        FetchHandlerErrorKind::OutputLimit
    } else if msg.contains("invalid JSON") {
        FetchHandlerErrorKind::InvalidJson
    } else {
        FetchHandlerErrorKind::Spawn
    };
    FetchHandlerError::new(plugin_id, kind, msg)
}

fn parse_fetch_handler_plugin_response(
    plugin_id: &str,
    target_url: &str,
    resp: PluginResponse,
) -> Result<FetchHandlerOutput, FetchHandlerError> {
    if !resp.ok {
        return Err(FetchHandlerError::new(
            plugin_id,
            FetchHandlerErrorKind::HandlerFailed,
            resp.error
                .unwrap_or_else(|| "fetch_handler returned ok=false".to_owned()),
        ));
    }
    parse_fetch_handler_payload(plugin_id, target_url, &resp.data)
}

fn parse_fetch_handler_value(
    plugin_id: &str,
    target_url: &str,
    raw: Value,
) -> Result<FetchHandlerOutput, FetchHandlerError> {
    let Some(obj) = raw.as_object() else {
        return Err(FetchHandlerError::new(
            plugin_id,
            FetchHandlerErrorKind::InvalidResponse,
            "handler response must be a JSON object",
        ));
    };
    if obj.get("ok").and_then(Value::as_bool).is_some() {
        let resp: PluginResponse = serde_json::from_value(raw).map_err(|e| {
            FetchHandlerError::new(
                plugin_id,
                FetchHandlerErrorKind::InvalidJson,
                format!("invalid plugin envelope: {e}"),
            )
        })?;
        return parse_fetch_handler_plugin_response(plugin_id, target_url, resp);
    }
    parse_fetch_handler_payload(plugin_id, target_url, &raw)
}

fn parse_fetch_handler_payload(
    plugin_id: &str,
    target_url: &str,
    payload: &Value,
) -> Result<FetchHandlerOutput, FetchHandlerError> {
    let Some(obj) = payload.as_object() else {
        return Err(FetchHandlerError::new(
            plugin_id,
            FetchHandlerErrorKind::InvalidResponse,
            "handler payload must be a JSON object",
        ));
    };
    let status = match obj.get("status") {
        None | Some(Value::Null) => 200u16,
        Some(v) => v
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .ok_or_else(|| {
                FetchHandlerError::new(
                    plugin_id,
                    FetchHandlerErrorKind::InvalidResponse,
                    "handler 'status' must be an HTTP status code integer",
                )
            })?,
    };
    if !(200..300).contains(&status) {
        return Err(FetchHandlerError::new(
            plugin_id,
            FetchHandlerErrorKind::HandlerFailed,
            format!("handler returned non-2xx status {status}"),
        ));
    }
    let markdown = obj
        .get("markdown")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if markdown.trim().is_empty() {
        return Err(FetchHandlerError::new(
            plugin_id,
            FetchHandlerErrorKind::InvalidResponse,
            "handler response missing non-empty 'markdown' field",
        ));
    }
    let url = obj
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(target_url)
        .to_owned();
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut metadata = BTreeMap::new();
    if let Some(meta_val) = obj.get("metadata") {
        if let Some(meta_obj) = meta_val.as_object() {
            for (k, v) in meta_obj {
                metadata.insert(k.clone(), v.clone());
            }
        } else if !meta_val.is_null() {
            return Err(FetchHandlerError::new(
                plugin_id,
                FetchHandlerErrorKind::InvalidResponse,
                "handler 'metadata' must be a JSON object",
            ));
        }
    }
    Ok(FetchHandlerOutput {
        status,
        url,
        title,
        markdown,
        metadata,
    })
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
    crate::util::domain_pattern_matches(pattern, domain)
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
        assert_eq!(reg.plugins[0].protocol, PluginProtocol::Oneshot);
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

    #[test]
    fn playbook_supports_optional_pre_extract_selectors() {
        let pb: PlaybookSpec = serde_json::from_str(
            r##"{
                "contract_version": 1,
                "id": "custom-news",
                "domain_pattern": "*.news.example",
                "consent_selectors": ["#custom-reject"],
                "expand_selectors": ["button.show-full-story"],
                "scroll": {"selector": ".article-feed", "max_steps": 3, "settle_ms": 100}
            }"##,
        )
        .unwrap();
        assert_eq!(pb.consent_selectors, vec!["#custom-reject"]);
        assert_eq!(pb.expand_selectors, vec!["button.show-full-story"]);
        let scroll = pb.scroll.expect("scroll config");
        assert_eq!(scroll.selector.as_deref(), Some(".article-feed"));
        assert_eq!(scroll.max_steps, Some(3));
        assert_eq!(scroll.settle_ms, Some(100));
    }

    #[test]
    fn ndjson_worker_reuses_a_single_python_process_across_calls() {
        let dir = scratch("ndjson-reuse");
        std::fs::create_dir_all(dir.join("providers")).unwrap();
        std::fs::write(
            dir.join("providers/worker.py"),
            concat!(
                "import os, sys, json\n",
                "count = 0\n",
                "for line in sys.stdin:\n",
                "    line = line.strip()\n",
                "    if not line:\n",
                "        continue\n",
                "    req = json.loads(line)\n",
                "    count += 1\n",
                "    print(json.dumps({'contract_version': 1, 'ok': True, 'data': {'pid': os.getpid(), 'count': count, 'action': req['action']}}), flush=True)\n",
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("providers/worker.plugin.json"),
            r#"{"contract_version":1,"id":"ndjson-worker","kind":"provider","version":"0.1.0","entry":"python3 -u providers/worker.py","protocol":"ndjson","timeout_ms":5000}"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        assert_eq!(reg.plugins[0].protocol, PluginProtocol::Ndjson);

        let first = reg
            .invoke_plugin(
                "ndjson-worker",
                &PluginRequest::new("proxy_select", serde_json::json!({})),
            )
            .unwrap();
        let first_pid = first.data["pid"].as_u64().unwrap();
        assert_eq!(first.data["count"], 1);

        let batch: Vec<PluginRequest> = (0..10)
            .map(|i| PluginRequest::new("proxy_report", serde_json::json!({ "i": i })))
            .collect();
        let responses = reg.invoke_plugin_batch("ndjson-worker", &batch).unwrap();
        assert_eq!(responses.len(), 10);
        for (idx, resp) in responses.iter().enumerate() {
            assert!(resp.ok);
            assert_eq!(resp.data["pid"].as_u64(), Some(first_pid));
            assert_eq!(resp.data["count"].as_u64(), Some((idx + 2) as u64));
        }

        // Shutdown stops the worker; the next call spawns a fresh process.
        reg.shutdown_workers();
        let restarted = reg
            .invoke_plugin(
                "ndjson-worker",
                &PluginRequest::new("proxy_select", serde_json::json!({})),
            )
            .unwrap();
        assert_eq!(restarted.data["count"], 1);
        reg.shutdown_workers();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ndjson_worker_recovers_after_exit_and_enforces_timeout() {
        let dir = scratch("ndjson-recover");
        std::fs::create_dir_all(dir.join("providers")).unwrap();
        std::fs::write(
            dir.join("providers/flaky.py"),
            concat!(
                "import os, sys, json, time\n",
                "for line in sys.stdin:\n",
                "    req = json.loads(line)\n",
                "    if req['action'] == 'sleep':\n",
                "        time.sleep(5)\n",
                "    print(json.dumps({'contract_version': 1, 'ok': True, 'data': {'pid': os.getpid()}}), flush=True)\n",
                "    if req['action'] == 'exit_after':\n",
                "        sys.exit(0)\n",
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("providers/flaky.plugin.json"),
            r#"{"contract_version":1,"id":"flaky","kind":"provider","version":"0.1.0","entry":"python3 -u providers/flaky.py","protocol":"ndjson","timeout_ms":250}"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        let r1 = reg
            .invoke_plugin(
                "flaky",
                &PluginRequest::new("exit_after", serde_json::json!({})),
            )
            .unwrap();
        let pid1 = r1.data["pid"].as_u64().unwrap();
        // Give the child a moment to exit after flushing its response.
        std::thread::sleep(Duration::from_millis(50));

        // Next call transparently respawns after detecting EOF/EPIPE on the exited worker.
        let r2 = reg
            .invoke_plugin("flaky", &PluginRequest::new("ping", serde_json::json!({})))
            .unwrap();
        let pid2 = r2.data["pid"].as_u64().unwrap();
        assert_ne!(pid1, pid2);

        // Timeout kills and evicts the hung worker; a subsequent call succeeds on a new worker.
        let err = reg
            .invoke_plugin("flaky", &PluginRequest::new("sleep", serde_json::json!({})))
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");

        let r3 = reg
            .invoke_plugin("flaky", &PluginRequest::new("ping", serde_json::json!({})))
            .unwrap();
        assert!(r3.ok);
        reg.shutdown_workers();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_invocation_uses_single_spawn_for_batch_capable_oneshot_plugin() {
        let dir = scratch("batch-oneshot");
        std::fs::create_dir_all(dir.join("providers")).unwrap();
        std::fs::write(
            dir.join("providers/batch.py"),
            concat!(
                "import os, sys, json\n",
                "req = json.load(sys.stdin)\n",
                "pid = os.getpid()\n",
                "if req['action'] == 'batch':\n",
                "    resps = [{'contract_version': 1, 'ok': True, 'data': {'pid': pid, 'action': r['action']}} for r in req['payload']['requests']]\n",
                "    print(json.dumps({'contract_version': 1, 'ok': True, 'data': {'responses': resps}}))\n",
                "else:\n",
                "    print(json.dumps({'contract_version': 1, 'ok': True, 'data': {'pid': pid, 'action': req['action']}}))\n",
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("providers/batch.plugin.json"),
            r#"{"contract_version":1,"id":"batch-oneshot","kind":"provider","version":"0.1.0","entry":"python3 providers/batch.py","capabilities":["batch"],"timeout_ms":5000}"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        let requests = vec![
            PluginRequest::new("proxy_select", serde_json::json!({})),
            PluginRequest::new("proxy_report", serde_json::json!({})),
            PluginRequest::new("proxy_select", serde_json::json!({})),
        ];
        let responses = reg.invoke_plugin_batch("batch-oneshot", &requests).unwrap();
        assert_eq!(responses.len(), 3);
        let pid = responses[0].data["pid"].as_u64().unwrap();
        assert!(responses
            .iter()
            .all(|r| r.ok && r.data["pid"].as_u64() == Some(pid)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_handler_manifest_matches_domain_and_url_pattern_and_invokes() {
        let dir = scratch("fetch-handler-ok");
        std::fs::create_dir_all(dir.join("providers")).unwrap();
        std::fs::write(
            dir.join("providers/yt.py"),
            concat!(
                "import sys, json\n",
                "req = json.load(sys.stdin)\n",
                "url = req['payload']['url']\n",
                "print(json.dumps({\n",
                "    'contract_version': 1,\n",
                "    'ok': True,\n",
                "    'data': {\n",
                "        'status': 200,\n",
                "        'url': url,\n",
                "        'title': 'Demo Video',\n",
                "        'markdown': '# Demo Video\\n\\nFirst transcript paragraph.\\n\\nSecond paragraph about Rust.',\n",
                "        'metadata': {'author': 'Channel A', 'published_at': '2026-12-01'}\n",
                "    }\n",
                "}))\n",
            ),
        )
        .unwrap();
        // Exact Issue #314 manifest shape (note: omits optional "version" field).
        std::fs::write(
            dir.join("providers/yt.plugin.json"),
            r#"{
                "contract_version": 1,
                "id": "youtube-transcript",
                "kind": "provider",
                "entry": "python3 providers/yt.py",
                "capabilities": ["fetch_handler"],
                "domain_patterns": ["*.youtube.com", "youtu.be"],
                "url_pattern": "/watch|/shorts/|youtu\\.be/",
                "when": "prefer",
                "timeout_ms": 10000
            }"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        let matched = reg
            .match_fetch_handler("https://www.youtube.com/watch?v=abc123")
            .unwrap()
            .expect("should match youtube watch url");
        assert_eq!(matched.id, "youtube-transcript");
        assert_eq!(matched.effective_when(), FetchHandlerWhen::Prefer);

        // Domain matches, but url_pattern does not match channel page.
        assert!(reg
            .match_fetch_handler("https://www.youtube.com/@somechannel")
            .unwrap()
            .is_none());
        // Unrelated domain does not match.
        assert!(reg
            .match_fetch_handler("https://example.com/watch?v=abc123")
            .unwrap()
            .is_none());

        let out = reg
            .invoke_fetch_handler(
                matched,
                "https://www.youtube.com/watch?v=abc123",
                "auto",
                None,
            )
            .unwrap();
        assert_eq!(out.status, 200);
        assert_eq!(out.title.as_deref(), Some("Demo Video"));
        assert!(out.markdown.contains("Second paragraph about Rust."));
        assert_eq!(
            out.metadata.get("author").and_then(Value::as_str),
            Some("Channel A")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_handler_accepts_flat_json_and_reports_typed_errors() {
        let dir = scratch("fetch-handler-errors");
        std::fs::create_dir_all(dir.join("providers")).unwrap();
        std::fs::write(
            dir.join("providers/flat.py"),
            concat!(
                "import sys, json\n",
                "req = json.load(sys.stdin)\n",
                "url = req['payload']['url']\n",
                "if 'exit42' in url:\n",
                "    sys.stderr.write('boom on stderr\\n')\n",
                "    sys.exit(42)\n",
                "if 'badjson' in url:\n",
                "    print('not-json')\n",
                "    sys.exit(0)\n",
                "if 'failok' in url:\n",
                "    print(json.dumps({'contract_version': 1, 'ok': False, 'error': 'auth expired'}))\n",
                "    sys.exit(0)\n",
                "if 'empty' in url:\n",
                "    print(json.dumps({'status': 200, 'url': url, 'markdown': '   '}))\n",
                "    sys.exit(0)\n",
                "print(json.dumps({'status': 200, 'url': url, 'title': 'Flat Title', 'markdown': '# Flat Title\\n\\nBody text.'}))\n",
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("providers/flat.plugin.json"),
            r#"{
                "contract_version": 1,
                "id": "flat-handler",
                "kind": "provider",
                "entry": "python3 providers/flat.py",
                "capabilities": ["fetch_handler"],
                "domain_patterns": ["example.test"],
                "when": "always",
                "timeout_ms": 5000
            }"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        let plugin = reg
            .match_fetch_handler("https://example.test/ok")
            .unwrap()
            .unwrap();
        assert_eq!(plugin.effective_when(), FetchHandlerWhen::Always);

        let ok = reg
            .invoke_fetch_handler(plugin, "https://example.test/ok", "auto", None)
            .unwrap();
        assert_eq!(ok.title.as_deref(), Some("Flat Title"));
        assert!(ok.markdown.contains("Body text."));

        let err = reg
            .invoke_fetch_handler(plugin, "https://example.test/exit42", "auto", None)
            .unwrap_err();
        assert_eq!(err.kind, FetchHandlerErrorKind::NonZeroExit);
        assert_eq!(err.exit_code, Some(42));
        assert!(err.message.contains("boom on stderr"), "{}", err.message);

        let err = reg
            .invoke_fetch_handler(plugin, "https://example.test/badjson", "auto", None)
            .unwrap_err();
        assert_eq!(err.kind, FetchHandlerErrorKind::InvalidJson);

        let err = reg
            .invoke_fetch_handler(plugin, "https://example.test/failok", "auto", None)
            .unwrap_err();
        assert_eq!(err.kind, FetchHandlerErrorKind::HandlerFailed);
        assert!(err.message.contains("auth expired"), "{}", err.message);

        let err = reg
            .invoke_fetch_handler(plugin, "https://example.test/empty", "auto", None)
            .unwrap_err();
        assert_eq!(err.kind, FetchHandlerErrorKind::InvalidResponse);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fetch_handler_enforces_timeout_and_invalid_pattern() {
        let dir = scratch("fetch-handler-timeout");
        std::fs::write(
            dir.join("slow.plugin.json"),
            r#"{
                "contract_version": 1,
                "id": "slow-handler",
                "kind": "provider",
                "entry": "sleep 30",
                "capabilities": ["fetch_handler"],
                "domain_patterns": ["slow.test"],
                "when": "always",
                "timeout_ms": 150
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("badre.plugin.json"),
            r#"{
                "contract_version": 1,
                "id": "badre-handler",
                "kind": "provider",
                "entry": "true",
                "capabilities": ["fetch_handler"],
                "domain_patterns": ["badre.test"],
                "url_pattern": "[unclosed",
                "when": "fallback"
            }"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        let slow = reg
            .match_fetch_handler("https://slow.test/page")
            .unwrap()
            .unwrap();
        let started = Instant::now();
        let err = reg
            .invoke_fetch_handler(slow, "https://slow.test/page", "auto", None)
            .unwrap_err();
        assert_eq!(err.kind, FetchHandlerErrorKind::Timeout);
        assert!(started.elapsed() < Duration::from_secs(5));

        let bad_re_err = reg
            .match_fetch_handler("https://badre.test/page")
            .unwrap_err();
        assert_eq!(bad_re_err.kind, FetchHandlerErrorKind::InvalidPattern);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
