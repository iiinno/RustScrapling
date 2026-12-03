//! Core executable plugin registry and declarative playbook loader (§5.1–§5.2).
//!
//! Core RustScrapling ships zero site-specific or third-party integrations.
//! External plugin bundles (e.g. `RustScrapling-LimitBreak`) declare typed JSON
//! manifests (`contract_version: 1`) and communicate via JSON-over-stdin/stdout.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const PLUGIN_CONTRACT_VERSION: u32 = 1;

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
    /// Command or relative script path executed when invoking this plugin.
    pub entry: String,
    #[serde(default)]
    pub domain_patterns: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Base directory containing the manifest (resolved at load time; not serialized).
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
    /// Discover plugins from standard directories (`$RUSTSCRAPLING_PLUGIN_DIR`,
    /// `~/.config/rustscrapling/plugins`, `.rustscrapling/plugins`).
    /// Missing directories are silently ignored so core functionality never fails.
    pub fn discover_default() -> Self {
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
        dirs.push(PathBuf::from(".rustscrapling/plugins"));
        for d in dirs {
            if d.is_dir() {
                let _ = reg.load_into(&d);
            }
        }
        reg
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
        self.scan_recursive(dir, dir)
    }

    fn scan_recursive(&mut self, root: &Path, current: &Path) -> Result<(), String> {
        let entries = std::fs::read_dir(current)
            .map_err(|e| format!("reading plugin dir {}: {e}", current.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
            let path = entry.path();
            if path.is_dir() {
                self.scan_recursive(root, &path)?;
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
                self.plugins.push(manifest);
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
                self.playbooks.push(pb);
            }
        }
        Ok(())
    }

    pub fn find_plugin(&self, id: &str) -> Option<&PluginManifest> {
        self.plugins.iter().find(|p| p.id == id && p.enabled)
    }

    pub fn match_playbook(&self, domain: &str) -> Option<&PlaybookSpec> {
        let low = domain.to_ascii_lowercase();
        self.playbooks
            .iter()
            .find(|pb| domain_matches(&pb.domain_pattern, &low))
    }

    /// Execute an enabled plugin using the versioned JSON-over-stdin/stdout protocol.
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

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawning plugin '{plugin_id}' ({}): {e}", plugin.entry))?;

        let req_json = serde_json::to_string(request)
            .map_err(|e| format!("serializing plugin request: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(req_json.as_bytes())
                .map_err(|e| format!("writing plugin stdin: {e}"))?;
        }

        let output = child
            .wait_with_output()
            .map_err(|e| format!("waiting for plugin '{plugin_id}': {e}"))?;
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

    #[test]
    fn loads_playbooks_and_executes_json_plugin() {
        let dir = std::env::temp_dir().join("rustscrapling_neon_plugin_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("providers")).unwrap();
        std::fs::create_dir_all(dir.join("playbooks")).unwrap();

        std::fs::write(
            dir.join("providers/echo.plugin.json"),
            r#"{"contract_version":1,"id":"echo-provider","kind":"provider","version":"0.1.0","entry":"python3 -c \"import sys,json; req=json.load(sys.stdin); print(json.dumps({'contract_version':1,'ok':True,'data':{'echo':req['action']}}))\"","domain_patterns":["*"],"enabled":true}"#,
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

        // Write a tiny script file to avoid shell quoting subtleties in split_whitespace
        let script = dir.join("providers/echo.py");
        std::fs::write(
            &script,
            "import sys, json\nreq = json.load(sys.stdin)\nprint(json.dumps({'contract_version': 1, 'ok': True, 'data': {'echo': req['action']}}))\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("providers/echo.plugin.json"),
            r#"{"contract_version":1,"id":"echo-provider","kind":"provider","version":"0.1.0","entry":"python3 providers/echo.py","domain_patterns":["*"],"enabled":true}"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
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
}
