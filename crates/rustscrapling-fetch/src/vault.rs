//! Production-grade local credential vault (§5.3).
//!
//! Uses `ring` AEAD (`CHACHA20_POLY1305`) with per-entry PBKDF2-HMAC-SHA256
//! (100,000 iterations), CSPRNG 16-byte salt and 12-byte nonce, AAD bound to
//! `(scope, key_id)`, and `Zeroizing` key material. Credentials never leave the
//! local machine; telemetry is disabled by default; every operation is recorded
//! in an append-only audit log without secret values.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

const PBKDF2_ITERATIONS: u32 = 100_000;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultConfig {
    pub vault_path: PathBuf,
    pub audit_log_path: Option<PathBuf>,
    /// Telemetry is strictly disabled by default (§5.3).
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
    pub destination: Option<String>,
    pub action: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct EncryptedEntry {
    salt_b64: String,
    nonce_b64: String,
    ciphertext_b64: String,
    iterations: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredVault {
    schema_version: u32,
    cipher: String,
    entries: BTreeMap<String, EncryptedEntry>,
}

impl Default for StoredVault {
    fn default() -> Self {
        Self {
            schema_version: 2,
            cipher: "chacha20-poly1305+pbkdf2-hmac-sha256".to_string(),
            entries: BTreeMap::new(),
        }
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn entry_key(scope: &str, key_id: &str) -> String {
    format!("{scope}::{key_id}")
}

fn entry_aad(scope: &str, key_id: &str) -> Vec<u8> {
    format!("rustscrapling-vault-v2\0{scope}\0{key_id}").into_bytes()
}

fn derive_key(passphrase: &[u8], salt: &[u8], iterations: u32) -> Zeroizing<[u8; KEY_LEN]> {
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    let iters = NonZeroU32::new(iterations.max(1)).expect("non-zero iterations");
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        salt,
        passphrase,
        &mut *key,
    );
    key
}

fn encrypt_secret(
    passphrase: &[u8],
    scope: &str,
    key_id: &str,
    plaintext: &[u8],
) -> Result<EncryptedEntry, String> {
    let rng = SystemRandom::new();
    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    rng.fill(&mut salt)
        .map_err(|_| "CSPRNG salt generation failed")?;
    rng.fill(&mut nonce_bytes)
        .map_err(|_| "CSPRNG nonce generation failed")?;

    let key_bytes = derive_key(passphrase, &salt, PBKDF2_ITERATIONS);
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &*key_bytes)
        .map_err(|_| "initializing AEAD key failed")?;
    let sealing_key = LessSafeKey::new(unbound);

    let mut in_out = plaintext.to_vec();
    let aad = entry_aad(scope, key_id);
    sealing_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(&aad),
            &mut in_out,
        )
        .map_err(|_| "AEAD encryption failed")?;

    Ok(EncryptedEntry {
        salt_b64: B64.encode(salt),
        nonce_b64: B64.encode(nonce_bytes),
        ciphertext_b64: B64.encode(&in_out),
        iterations: PBKDF2_ITERATIONS,
    })
}

fn decrypt_secret(
    passphrase: &[u8],
    scope: &str,
    key_id: &str,
    entry: &EncryptedEntry,
) -> Result<Zeroizing<Vec<u8>>, String> {
    let salt = B64
        .decode(&entry.salt_b64)
        .map_err(|e| format!("invalid salt base64: {e}"))?;
    let nonce_vec = B64
        .decode(&entry.nonce_b64)
        .map_err(|e| format!("invalid nonce base64: {e}"))?;
    let nonce_arr: [u8; NONCE_LEN] = nonce_vec
        .try_into()
        .map_err(|_| "invalid nonce length".to_string())?;
    let mut ciphertext = B64
        .decode(&entry.ciphertext_b64)
        .map_err(|e| format!("invalid ciphertext base64: {e}"))?;

    let key_bytes = derive_key(passphrase, &salt, entry.iterations);
    let unbound = UnboundKey::new(&CHACHA20_POLY1305, &*key_bytes)
        .map_err(|_| "initializing AEAD key failed")?;
    let opening_key = LessSafeKey::new(unbound);
    let aad = entry_aad(scope, key_id);

    let plaintext = opening_key
        .open_in_place(
            Nonce::assume_unique_for_key(nonce_arr),
            Aad::from(&aad),
            &mut ciphertext,
        )
        .map_err(|_| {
            "AEAD decryption failed (wrong passphrase, tampered data, or scope mismatch)"
                .to_string()
        })?;
    Ok(Zeroizing::new(plaintext.to_vec()))
}

#[cfg(unix)]
fn restrict_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_file_permissions(_path: &Path) {}

pub struct LocalVault {
    config: VaultConfig,
}

impl LocalVault {
    pub fn new(config: VaultConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &VaultConfig {
        &self.config
    }

    fn load_store(&self) -> Result<StoredVault, String> {
        if !self.config.vault_path.exists() {
            return Ok(StoredVault::default());
        }
        let raw = std::fs::read_to_string(&self.config.vault_path)
            .map_err(|e| format!("reading vault {}: {e}", self.config.vault_path.display()))?;
        serde_json::from_str(&raw)
            .map_err(|e| format!("parsing vault {}: {e}", self.config.vault_path.display()))
    }

    fn save_store(&self, store: &StoredVault) -> Result<(), String> {
        if let Some(parent) = self.config.vault_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating vault directory: {e}"))?;
            }
        }
        let json =
            serde_json::to_string_pretty(store).map_err(|e| format!("serializing vault: {e}"))?;
        std::fs::write(&self.config.vault_path, json)
            .map_err(|e| format!("writing vault {}: {e}", self.config.vault_path.display()))?;
        restrict_file_permissions(&self.config.vault_path);
        Ok(())
    }

    fn record_audit(
        &self,
        scope: &str,
        key_id: &str,
        destination: Option<&str>,
        action: &str,
    ) -> Result<(), String> {
        let Some(path) = &self.config.audit_log_path else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating vault audit directory: {e}"))?;
            }
        }
        let rec = VaultAuditRecord {
            timestamp_unix_ms: now_unix_ms(),
            key_id: key_id.to_string(),
            scope: scope.to_string(),
            destination: destination.map(str::to_string),
            action: action.to_string(),
        };
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("opening vault audit log: {e}"))?;
        let line = serde_json::to_string(&rec).map_err(|e| format!("serializing audit: {e}"))?;
        writeln!(f, "{line}").map_err(|e| format!("writing vault audit log: {e}"))?;
        restrict_file_permissions(path);
        Ok(())
    }

    /// Store an AEAD-encrypted credential scoped to `scope` (domain or service name).
    pub fn set_secret(
        &self,
        passphrase: &[u8],
        scope: &str,
        key_id: &str,
        secret: &str,
    ) -> Result<(), String> {
        if passphrase.is_empty() {
            return Err("vault passphrase cannot be empty".into());
        }
        let mut store = self.load_store()?;
        let encrypted = encrypt_secret(passphrase, scope, key_id, secret.as_bytes())?;
        store.entries.insert(entry_key(scope, key_id), encrypted);
        self.save_store(&store)?;
        self.record_audit(scope, key_id, None, "set")?;
        Ok(())
    }

    /// Retrieve and authenticate a credential for `scope`, logging `destination` to audit log.
    pub fn get_secret(
        &self,
        passphrase: &[u8],
        scope: &str,
        key_id: &str,
        destination: Option<&str>,
    ) -> Result<Option<String>, String> {
        let store = self.load_store()?;
        let Some(entry) = store.entries.get(&entry_key(scope, key_id)) else {
            return Ok(None);
        };
        let plain = decrypt_secret(passphrase, scope, key_id, entry)?;
        let text = String::from_utf8(plain.to_vec())
            .map_err(|_| "decrypted vault entry is not valid UTF-8".to_string())?;
        self.record_audit(scope, key_id, destination, "get")?;
        Ok(Some(text))
    }

    /// Delete a credential from the vault.
    pub fn delete_secret(&self, scope: &str, key_id: &str) -> Result<bool, String> {
        let mut store = self.load_store()?;
        let removed = store.entries.remove(&entry_key(scope, key_id)).is_some();
        if removed {
            self.save_store(&store)?;
            self.record_audit(scope, key_id, None, "delete")?;
        }
        Ok(removed)
    }

    /// List `(scope, key_id)` pairs stored in the vault (never returns secret values).
    pub fn list_keys(&self) -> Result<Vec<(String, String)>, String> {
        let store = self.load_store()?;
        let mut out = Vec::new();
        for k in store.entries.keys() {
            if let Some((scope, key_id)) = k.split_once("::") {
                out.push((scope.to_string(), key_id.to_string()));
            }
        }
        Ok(out)
    }

    /// Read audit log records.
    pub fn read_audit_log(&self) -> Result<Vec<VaultAuditRecord>, String> {
        let Some(path) = &self.config.audit_log_path else {
            return Ok(Vec::new());
        };
        if !path.exists() {
            return Ok(Vec::new());
        }
        let raw =
            std::fs::read_to_string(path).map_err(|e| format!("reading vault audit log: {e}"))?;
        let mut out = Vec::new();
        for line in raw.lines() {
            let t = line.trim();
            if !t.is_empty() {
                out.push(
                    serde_json::from_str(t)
                        .map_err(|e| format!("parsing vault audit record: {e}"))?,
                );
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aead_vault_encrypts_authenticates_and_audits_without_leaking() {
        let dir = std::env::temp_dir().join("rustscrapling_neon_aead_vault_test");
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = VaultConfig {
            vault_path: dir.join("vault.json"),
            audit_log_path: Some(dir.join("audit.jsonl")),
            telemetry_enabled: false,
        };
        let vault = LocalVault::new(cfg);
        assert!(!vault.config().telemetry_enabled);

        let pass = b"strong-local-passphrase-2026";
        let secret = "sk-live-secret-token-9999";
        vault
            .set_secret(pass, "api.search.example", "api_key", secret)
            .unwrap();

        // Vault file on disk must not contain plaintext secret
        let raw_disk = std::fs::read_to_string(dir.join("vault.json")).unwrap();
        assert!(!raw_disk.contains(secret));

        // Valid decryption succeeds
        let got = vault
            .get_secret(
                pass,
                "api.search.example",
                "api_key",
                Some("https://api.search.example/v1"),
            )
            .unwrap();
        assert_eq!(got.as_deref(), Some(secret));

        // Wrong passphrase must fail AEAD authentication
        assert!(vault
            .get_secret(b"wrong-passphrase", "api.search.example", "api_key", None)
            .is_err());

        // Cross-scope lookup must not return the secret
        assert_eq!(
            vault
                .get_secret(pass, "evil.example", "api_key", None)
                .unwrap(),
            None
        );

        // Audit log must record access and never contain secret
        let audit_raw = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
        assert!(!audit_raw.contains(secret));
        let records = vault.read_audit_log().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(
            records[1].destination.as_deref(),
            Some("https://api.search.example/v1")
        );

        assert!(vault
            .delete_secret("api.search.example", "api_key")
            .unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
