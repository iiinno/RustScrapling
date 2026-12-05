//! Core executable plugin registry and declarative playbook loader (§5.1–§5.2, D-060).
//!
//! Built-in LimitBreak extensions live under `extensions/limitbreak/` and stay
//! disabled by default (D-060); enabling `--limitbreak` /
//! `RUSTSCRAPLING_LIMITBREAK=1` activates them alongside any external plugin
//! manifests (`contract_version: 1`) communicating via JSON-over-stdin/stdout.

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

    pub fn plugins_with_capability(&self, capability: &str) -> Vec<&PluginManifest> {
        self.plugins
            .iter()
            .filter(|p| p.enabled && p.capabilities.iter().any(|c| c == capability))
            .collect()
    }

    pub fn match_playbook(&self, domain: &str) -> Option<&PlaybookSpec> {
        let low = domain.to_ascii_lowercase();
        self.playbooks
            .iter()
            .find(|pb| domain_matches(&pb.domain_pattern, &low))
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

        let req_json = serde_json::to_string(request)
            .map_err(|e| format!("serializing plugin request: {e}"))?;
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
}
