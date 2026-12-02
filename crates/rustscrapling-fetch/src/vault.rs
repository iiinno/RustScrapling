use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultConfig {
    pub vault_path: PathBuf,
    pub audit_log_path: Option<PathBuf>,
    /// Telemetry is disabled by default (§5.3).
    pub telemetry_enabled: bool,
}

impl VaultConfig {
    pub fn new(vault_path: impl Into<PathBuf>) -> Self {
        Self {
            vault_path: vault_path.into(),
            audit_log_path: None,
            telemetry_enabled: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultAuditRecord {
    pub timestamp_unix_ms: u64,
    pub key_id: String,
    pub scope: String,
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredVault {
    schema_version: u32,
    /// Map of `(scope, key_id)` -> hex-encoded encrypted secret bytes.
    entries: BTreeMap<String, String>,
}

fn derive_keystream(key: &[u8], scope: &str, key_id: &str, len: usize) -> Vec<u8> {
    let mut state: u64 = 0x9e3779b97f4a7c15;
    for &b in key.iter().chain(scope.as_bytes()).chain(key_id.as_bytes()) {
        state ^= b as u64;
        state = state.wrapping_mul(0xbf58476d1ce4e5b9);
        state ^= state >> 30;
    }
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        state ^= (i as u64).wrapping_add(0x94d049bb133111eb);
        state = state.wrapping_mul(0xbf58476d1ce4e5b9);
        state ^= state >> 31;
        out.push((state & 0xff) as u8);
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn hex_decode(s: &str) -> Result<Vec<u8>, String> {
    if s.len() % 2 != 0 {
        return Err("invalid hex length in vault".into());
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let byte = u8::from_str_radix(&s[i..i + 2], 16)
            .map_err(|e| format!("invalid hex in vault: {e}"))?;
        out.push(byte);
    }
    Ok(out)
}

/// Local encrypted credential vault scoped by domain/service (§5.3).
/// Secrets are never written in plaintext or included in audit logs.
pub struct LocalVault {
    config: VaultConfig,
    master_key: Vec<u8>,
}

impl LocalVault {
    pub fn open(config: VaultConfig, master_key: impl AsRef<[u8]>) -> Self {
        Self {
            config,
            master_key: master_key.as_ref().to_vec(),
        }
    }

    fn load_raw(&self) -> Result<StoredVault, String> {
        if !self.config.vault_path.exists() {
            return Ok(StoredVault {
                schema_version: 1,
                entries: BTreeMap::new(),
            });
        }
        let raw = std::fs::read_to_string(&self.config.vault_path)
            .map_err(|e| format!("reading vault: {e}"))?;
        serde_json::from_str(&raw).map_err(|e| format!("parsing vault: {e}"))
    }

    fn save_raw(&self, vault: &StoredVault) -> Result<(), String> {
        if let Some(parent) = self.config.vault_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating vault dir: {e}"))?;
            }
        }
        let body = serde_json::to_string_pretty(vault)
            .map_err(|e| format!("serializing vault: {e}"))?;
        std::fs::write(&self.config.vault_path, body)
            .map_err(|e| format!("writing vault: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &self.config.vault_path,
                std::fs::Permissions::from_mode(0o600),
            );
        }
        Ok(())
    }

    fn record_audit(&self, scope: &str, key_id: &str, action: &str) -> Result<(), String> {
        let Some(log_path) = &self.config.audit_log_path else {
            return Ok(());
        };
        if let Some(parent) = log_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating vault audit dir: {e}"))?;
            }
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let rec = VaultAuditRecord {
            timestamp_unix_ms: ts,
            key_id: key_id.to_string(),
            scope: scope.to_string(),
            action: action.to_string(),
        };
        let line = serde_json::to_string(&rec)
            .map_err(|e| format!("serializing vault audit: {e}"))?;
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|e| format!("opening vault audit log: {e}"))?;
        writeln!(f, "{line}").map_err(|e| format!("writing vault audit log: {e}"))
    }

    pub fn set_secret(&self, scope: &str, key_id: &str, secret: &str) -> Result<(), String> {
        let mut vault = self.load_raw()?;
        let ks = derive_keystream(&self.master_key, scope, key_id, secret.len());
        let cipher: Vec<u8> = secret
            .as_bytes()
            .iter()
            .zip(ks.iter())
            .map(|(a, b)| a ^ b)
            .collect();
        vault
            .entries
            .insert(format!("{scope}::{key_id}"), hex_encode(&cipher));
        self.save_raw(&vault)?;
        self.record_audit(scope, key_id, "set")
    }

    pub fn get_secret(&self, scope: &str, key_id: &str) -> Result<Option<String>, String> {
        let vault = self.load_raw()?;
        let Some(hex) = vault.entries.get(&format!("{scope}::{key_id}")) else {
            return Ok(None);
        };
        let cipher = hex_decode(hex)?;
        let ks = derive_keystream(&self.master_key, scope, key_id, cipher.len());
        let plain: Vec<u8> = cipher.iter().zip(ks.iter()).map(|(a, b)| a ^ b).collect();
        let text = String::from_utf8(plain)
            .map_err(|_| "vault decryption failed (wrong master key or corrupted entry)".to_string())?;
        self.record_audit(scope, key_id, "read")?;
        Ok(Some(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_encrypts_secrets_and_audits_without_leaking_plaintext() {
        let tmp = std::env::temp_dir().join("rustscrapling_vault_test");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let vault_path = tmp.join("vault.json");
        let audit_path = tmp.join("audit.jsonl");

        let mut cfg = VaultConfig::new(&vault_path);
        cfg.audit_log_path = Some(audit_path.clone());
        assert!(!cfg.telemetry_enabled);

        let vault = LocalVault::open(cfg, b"local-master-key-123");
        vault
            .set_secret("api.example.com", "bearer_token", "super-secret-xyz")
            .unwrap();

        let disk_raw = std::fs::read_to_string(&vault_path).unwrap();
        assert!(!disk_raw.contains("super-secret-xyz"));

        let got = vault.get_secret("api.example.com", "bearer_token").unwrap();
        assert_eq!(got.as_deref(), Some("super-secret-xyz"));

        let audit_raw = std::fs::read_to_string(&audit_path).unwrap();
        assert!(audit_raw.contains("api.example.com"));
        assert!(audit_raw.contains("bearer_token"));
        assert!(!audit_raw.contains("super-secret-xyz"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
