use crate::FetchTier;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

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
    pub schema_version: u32,
    pub id: String,
    pub kind: PluginKind,
    pub version: String,
    /// Executable path, command name, or relative playbook file.
    pub entry: String,
    #[serde(default)]
    pub domain_patterns: Vec<String>,
    #[serde(default)]
    pub enabled: bool,
}

/// Declarative per-site recipe loaded from a Playbook plugin (§5.1).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlaybookSpec {
    pub schema_version: u32,
    pub id: String,
    pub domain_pattern: String,
    #[serde(default)]
    pub preferred_tier: Option<FetchTier>,
    #[serde(default)]
    pub wait_selector: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub extract_selectors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    pub manifests: Vec<PluginManifest>,
    pub playbooks: Vec<PlaybookSpec>,
}

impl PluginRegistry {
    /// Load plugin manifests (`*.plugin.json`) and playbooks (`*.playbook.json`)
    /// from `dir`. Missing or empty directories return an empty registry so core
    /// behavior never fails when plugins are absent (§5.2).
    pub fn load_from_dir(dir: &Path) -> Result<Self, String> {
        let mut reg = Self::default();
        if !dir.exists() {
            return Ok(reg);
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("reading plugin directory {}: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("reading plugin dir entry: {e}"))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".plugin.json") {
                let raw = std::fs::read_to_string(&path)
                    .map_err(|e| format!("reading plugin manifest {}: {e}", path.display()))?;
                let manifest: PluginManifest = serde_json::from_str(&raw)
                    .map_err(|e| format!("parsing plugin manifest {}: {e}", path.display()))?;
                if manifest.schema_version != PLUGIN_CONTRACT_VERSION {
                    return Err(format!(
                        "unsupported plugin schema_version {} in {}",
                        manifest.schema_version,
                        path.display()
                    ));
                }
                if manifest.enabled {
                    reg.manifests.push(manifest);
                }
            } else if name.ends_with(".playbook.json") {
                let raw = std::fs::read_to_string(&path)
                    .map_err(|e| format!("reading playbook {}: {e}", path.display()))?;
                let pb: PlaybookSpec = serde_json::from_str(&raw)
                    .map_err(|e| format!("parsing playbook {}: {e}", path.display()))?;
                if pb.schema_version != PLUGIN_CONTRACT_VERSION {
                    return Err(format!(
                        "unsupported playbook schema_version {} in {}",
                        pb.schema_version,
                        path.display()
                    ));
                }
                reg.playbooks.push(pb);
            }
        }
        Ok(reg)
    }

    pub fn playbook_for_domain(&self, domain: &str) -> Option<&PlaybookSpec> {
        let d = domain.to_ascii_lowercase();
        self.playbooks.iter().find(|pb| {
            let pat = pb.domain_pattern.to_ascii_lowercase();
            d == pat || d.ends_with(&format!(".{pat}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_plugin_dir_returns_empty_registry() {
        let missing = std::env::temp_dir().join("rustscrapling_nonexistent_plugins_dir_xyz");
        let reg = PluginRegistry::load_from_dir(&missing).unwrap();
        assert!(reg.manifests.is_empty());
        assert!(reg.playbooks.is_empty());
    }

    #[test]
    fn loads_manifest_and_matches_playbook_domain() {
        let dir = std::env::temp_dir().join("rustscrapling_plugin_test_dir");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("search.plugin.json"),
            r#"{"schema_version":1,"id":"rustxng","kind":"provider","version":"0.1.0","entry":"rustxng-cli","enabled":true}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("docs.playbook.json"),
            r#"{"schema_version":1,"id":"docs_pb","domain_pattern":"docs.rs","preferred_tier":"http"}"#,
        )
        .unwrap();

        let reg = PluginRegistry::load_from_dir(&dir).unwrap();
        assert_eq!(reg.manifests.len(), 1);
        assert_eq!(reg.manifests[0].kind, PluginKind::Provider);
        assert!(reg.playbook_for_domain("sub.docs.rs").is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
