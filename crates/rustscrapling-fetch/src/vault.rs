//! Local credential vault (§5.3).
//!
//! Uses `ring` AEAD (`CHACHA20_POLY1305`) with per-entry PBKDF2-HMAC-SHA256
//! (600,000 iterations, the OWASP 2023 figure), a CSPRNG 16-byte salt and
//! 12-byte nonce, AAD bound to `(scope, key_id)`, and `Zeroizing` key
//! material. The vault and its audit log are owner-only files; the vault is
//! replaced atomically under an advisory lock, and every entry is sealed with
//! the same passphrase. The audit log records operations without secret
//! values. Nothing is sent anywhere: the vault has no network code.

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Write;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

use crate::private_file;

const PBKDF2_ITERATIONS: u32 = 600_000;
/// Entries written before the iteration count was raised still open, but a
/// file cannot lower the work factor below this or demand an unbounded one.
const MIN_PBKDF2_ITERATIONS: u32 = 100_000;
const MAX_PBKDF2_ITERATIONS: u32 = 10_000_000;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VaultConfig {
    pub vault_path: PathBuf,
    pub audit_log_path: Option<PathBuf>,
}

impl VaultConfig {
    pub fn new(vault_path: impl Into<PathBuf>) -> Self {
        Self {
            vault_path: vault_path.into(),
            audit_log_path: None,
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

/// Entries are stored under `scope::key_id`; a scope containing `::` would
/// collide with another `(scope, key_id)` pair, so names are checked first.
fn validate_names(scope: &str, key_id: &str) -> Result<(), String> {
    for (what, value) in [("scope", scope), ("key_id", key_id)] {
        if value.trim().is_empty() {
            return Err(format!("vault {what} cannot be empty"));
        }
        if value.chars().any(char::is_control) {
            return Err(format!("vault {what} cannot contain control characters"));
        }
    }
    if scope.contains("::") {
        return Err("vault scope cannot contain `::`".into());
    }
    Ok(())
}

fn entry_key(scope: &str, key_id: &str) -> String {
    format!("{scope}::{key_id}")
}

fn entry_aad(scope: &str, key_id: &str) -> Vec<u8> {
    format!("rustscrapling-vault-v2\0{scope}\0{key_id}").into_bytes()
}

fn derive_key(
    passphrase: &[u8],
    salt: &[u8],
    iterations: u32,
) -> Result<Zeroizing<[u8; KEY_LEN]>, String> {
    if !(MIN_PBKDF2_ITERATIONS..=MAX_PBKDF2_ITERATIONS).contains(&iterations) {
        return Err(format!(
            "vault entry asks for {iterations} PBKDF2 iterations; \
             accepted range is {MIN_PBKDF2_ITERATIONS}..={MAX_PBKDF2_ITERATIONS}"
        ));
    }
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    let iters = NonZeroU32::new(iterations).expect("checked above");
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        salt,
        passphrase,
        &mut *key,
    );
    Ok(key)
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

    let key_bytes = derive_key(passphrase, &salt, PBKDF2_ITERATIONS)?;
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

    let key_bytes = derive_key(passphrase, &salt, entry.iterations)?;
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
        let json =
            serde_json::to_string_pretty(store).map_err(|e| format!("serializing vault: {e}"))?;
        private_file::write_atomic(&self.config.vault_path, json.as_bytes())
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
        let rec = VaultAuditRecord {
            timestamp_unix_ms: now_unix_ms(),
            key_id: key_id.to_string(),
            scope: scope.to_string(),
            destination: destination.map(str::to_string),
            action: action.to_string(),
        };
        let mut f = private_file::open_append(path)?;
        let line = serde_json::to_string(&rec).map_err(|e| format!("serializing audit: {e}"))?;
        writeln!(f, "{line}").map_err(|e| format!("writing vault audit log: {e}"))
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
        validate_names(scope, key_id)?;
        let _lock = private_file::lock_exclusive(&self.config.vault_path)?;
        let mut store = self.load_store()?;
        // One passphrase per vault: opening any existing entry proves the
        // caller holds it, so a typo cannot seal entries nobody can open
        // together.
        if let Some((stored_key, entry)) = store.entries.iter().next() {
            let (stored_scope, stored_id) = stored_key
                .split_once("::")
                .ok_or_else(|| format!("malformed vault entry name {stored_key:?}"))?;
            decrypt_secret(passphrase, stored_scope, stored_id, entry).map_err(|_| {
                "the passphrase does not open the existing vault entries".to_string()
            })?;
        }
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
        validate_names(scope, key_id)?;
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
        validate_names(scope, key_id)?;
        let _lock = private_file::lock_exclusive(&self.config.vault_path)?;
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

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rustscrapling-vault-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn vault_in(dir: &std::path::Path) -> LocalVault {
        LocalVault::new(VaultConfig {
            vault_path: dir.join("vault.json"),
            audit_log_path: Some(dir.join("audit.jsonl")),
        })
    }

    #[test]
    fn aead_vault_encrypts_authenticates_and_audits_without_leaking() {
        let dir = scratch("roundtrip");
        let vault = vault_in(&dir);
        let pass = b"strong-local-passphrase-2026";
        let secret = "sk-live-secret-token-9999";
        vault
            .set_secret(pass, "api.search.example", "api_key", secret)
            .unwrap();

        let raw_disk = std::fs::read_to_string(dir.join("vault.json")).unwrap();
        assert!(!raw_disk.contains(secret));
        assert!(raw_disk.contains("\"iterations\": 600000"), "{raw_disk}");

        let got = vault
            .get_secret(
                pass,
                "api.search.example",
                "api_key",
                Some("https://api.search.example/v1"),
            )
            .unwrap();
        assert_eq!(got.as_deref(), Some(secret));
        assert!(vault
            .get_secret(b"wrong-passphrase", "api.search.example", "api_key", None)
            .is_err());
        assert_eq!(
            vault
                .get_secret(pass, "evil.example", "api_key", None)
                .unwrap(),
            None
        );

        let audit_raw = std::fs::read_to_string(dir.join("audit.jsonl")).unwrap();
        assert!(!audit_raw.contains(secret));
        let records = vault.read_audit_log().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(
            records[1].destination.as_deref(),
            Some("https://api.search.example/v1")
        );

        assert_eq!(
            vault.list_keys().unwrap(),
            vec![("api.search.example".to_string(), "api_key".to_string())]
        );
        assert!(vault
            .delete_secret("api.search.example", "api_key")
            .unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["vault.json", "audit.jsonl"] {
                let mode = std::fs::metadata(dir.join(name))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "{name}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_passphrase_cannot_join_an_existing_vault() {
        let dir = scratch("passphrase");
        let vault = vault_in(&dir);
        vault.set_secret(b"first", "a.example", "k", "v").unwrap();
        let error = vault
            .set_secret(b"second", "b.example", "k", "v")
            .unwrap_err();
        assert!(error.contains("does not open"), "{error}");
        vault.set_secret(b"first", "b.example", "k", "v").unwrap();
        assert_eq!(vault.list_keys().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_that_would_collide_or_hide_are_refused() {
        let dir = scratch("names");
        let vault = vault_in(&dir);
        for (scope, key) in [("a::b", "c"), ("", "k"), ("s", " "), ("s", "k\n")] {
            assert!(
                vault.set_secret(b"p", scope, key, "v").is_err(),
                "{scope:?} {key:?}"
            );
        }
        assert!(!dir.join("vault.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_cannot_lower_or_inflate_the_work_factor() {
        let dir = scratch("iterations");
        let vault = vault_in(&dir);
        vault.set_secret(b"p", "a.example", "k", "v").unwrap();
        let path = dir.join("vault.json");
        let raw = std::fs::read_to_string(&path).unwrap();
        for forged in ["1", "4294967295"] {
            std::fs::write(
                &path,
                raw.replace(
                    "\"iterations\": 600000",
                    &format!("\"iterations\": {forged}"),
                ),
            )
            .unwrap();
            let error = vault.get_secret(b"p", "a.example", "k", None).unwrap_err();
            assert!(error.contains("PBKDF2 iterations"), "{error}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
