//! Playwright-compatible browser storage state.
//!
//! Upstream `save_state`/`load_state` call Playwright's
//! `context.storage_state(path, indexed_db=True)` and
//! `context.set_storage_state(path)`, so a state file is the Playwright JSON
//! `{cookies: [...], origins: [{origin, localStorage, indexedDB}]}` with
//! camelCase field names (pinned upstream
//! `tests/fetchers/test_session_state.py::_check_json`, `scrapling/engines/_browsers/_base.py:67`
//! and `:76`). This module reads and writes exactly that shape and still
//! accepts the Rust-only files older builds wrote
//! (`{version, cookies, origins: [{origin, local_storage}]}`).
//!
//! D-035 keeps the safety side of the old format: a state file is credentials,
//! so a read is limited to a regular 4 MiB file with `O_NOFOLLOW` and a write
//! is `create_new` + 0600. Parsing is strict: unknown keys are refused instead
//! of dropped, because a silently ignored `sessionStorage` or IndexedDB field
//! would look like a successful restore. Playwright's encoded IndexedDB values
//! (`keyEncoded`/`valueEncoded`, produced for `Date`, `Map`, `Blob`, ...) are a
//! typed refusal; this build can only restore JSON-representable values and
//! says so instead of writing a lossy file.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::transport::BrowserError;

/// Upstream writes a plain JSON file; the CDP path caps it at 4 MiB.
pub const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_STATE_COOKIES: usize = 4096;
/// A state file may carry many origins; a save never records more than this.
pub const MAX_STATE_ORIGINS: usize = 64;
pub const MAX_ORIGIN_BYTES: usize = 2048;
pub const MAX_LOCAL_STORAGE_ITEMS: usize = 4096;
pub const MAX_LOCAL_STORAGE_NAME_BYTES: usize = 65_536;
pub const MAX_INDEXED_DB_DATABASES: usize = 64;
pub const MAX_INDEXED_DB_STORES: usize = 256;
pub const MAX_INDEXED_DB_RECORDS: usize = 4096;

/// Playwright stores values it cannot express as JSON as `{v: ...}`, `{d: ...}`
/// and similar entries under these field names.
pub const ENCODED_INDEXED_DB: &str =
    "IndexedDB state uses Playwright's encoded values, which this build cannot restore";

/// Playwright's `storage_state` JSON. Field names and the missing `version`
/// match upstream; `indexedDB` is omitted when it is empty (Playwright accepts
/// a missing field and `[]` would assert that the browser has no databases).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct BrowserState {
    pub cookies: Vec<Value>,
    #[serde(rename = "origins", skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<BrowserOriginState>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserOriginState {
    pub origin: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_storage: Vec<LocalStorageItem>,
    /// Playwright `OriginState.indexedDB`: databases, object stores and records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub indexed_db: Vec<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalStorageItem {
    pub name: String,
    pub value: String,
}

/// One origin prepared for a restore: canonical origin and the storage to
/// write. Validation happens before any cookie or storage is touched.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RestoreOrigin {
    pub(crate) origin: String,
    pub(crate) local_storage: Vec<LocalStorageItem>,
    pub(crate) indexed_db: Vec<Value>,
}

fn invalid_json() -> BrowserError {
    BrowserError::InvalidArgument("invalid browser state JSON".into())
}

fn invalid_origin() -> BrowserError {
    BrowserError::InvalidArgument("invalid browser state origin".into())
}

fn too_large(what: &str) -> BrowserError {
    BrowserError::InvalidArgument(format!("{what} limit exceeded in browser state"))
}

/// Parse a Playwright or legacy Rust state file.
pub fn parse_state(bytes: &[u8]) -> Result<BrowserState, BrowserError> {
    if bytes.len() > MAX_STATE_BYTES {
        return Err(BrowserError::InvalidArgument(
            "browser state exceeds 4 MiB".into(),
        ));
    }
    let data: Value = serde_json::from_slice(bytes).map_err(|_| invalid_json())?;
    parse_state_value(&data)
}

fn parse_state_value(data: &Value) -> Result<BrowserState, BrowserError> {
    let object = data.as_object().ok_or_else(invalid_json)?;
    for key in object.keys() {
        if !matches!(key.as_str(), "cookies" | "origins" | "version") {
            return Err(invalid_json());
        }
    }
    // `version` exists only in the Rust-only files this build wrote before the
    // format became Playwright-compatible; anything else is not ours.
    if let Some(version) = object.get("version") {
        let version = version.as_u64().ok_or_else(invalid_json)?;
        if !matches!(version, 1 | 2) {
            return Err(BrowserError::InvalidArgument(
                "unsupported browser state version".into(),
            ));
        }
    }
    let cookies = match object.get("cookies") {
        None => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return Err(invalid_json()),
    };
    let origins = match object.get("origins") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > MAX_STATE_ORIGINS {
                return Err(too_large("browser state origin"));
            }
            items
                .iter()
                .map(parse_origin)
                .collect::<Result<Vec<_>, _>>()?
        }
        Some(_) => return Err(invalid_json()),
    };
    let state = BrowserState { cookies, origins };
    validate_state(&state)?;
    Ok(state)
}

fn parse_origin(value: &Value) -> Result<BrowserOriginState, BrowserError> {
    let object = value.as_object().ok_or_else(invalid_json)?;
    for key in object.keys() {
        if !matches!(
            key.as_str(),
            "origin" | "localStorage" | "local_storage" | "indexedDB" | "indexed_db"
        ) {
            return Err(invalid_json());
        }
    }
    let origin = object
        .get("origin")
        .and_then(Value::as_str)
        .ok_or_else(invalid_json)?;
    if origin.is_empty() || origin.len() > MAX_ORIGIN_BYTES || origin.chars().any(char::is_control)
    {
        return Err(invalid_origin());
    }
    // Playwright writes `localStorage`/`indexedDB`; older Rust files used
    // `local_storage`. Both spellings of one field at once is a mistake.
    let local_storage = match (object.get("localStorage"), object.get("local_storage")) {
        (Some(_), Some(_)) => return Err(invalid_json()),
        (Some(items), None) | (None, Some(items)) => parse_local_storage(items)?,
        (None, None) => Vec::new(),
    };
    let indexed_db = match (object.get("indexedDB"), object.get("indexed_db")) {
        (Some(_), Some(_)) => return Err(invalid_json()),
        (Some(databases), None) | (None, Some(databases)) => parse_indexed_db(databases)?,
        (None, None) => Vec::new(),
    };
    Ok(BrowserOriginState {
        origin: origin.to_owned(),
        local_storage,
        indexed_db,
    })
}

fn parse_local_storage(value: &Value) -> Result<Vec<LocalStorageItem>, BrowserError> {
    let items = value.as_array().ok_or_else(invalid_json)?;
    if items.len() > MAX_LOCAL_STORAGE_ITEMS {
        return Err(too_large("localStorage item"));
    }
    let mut parsed = Vec::with_capacity(items.len());
    for item in items {
        let object = item.as_object().ok_or_else(invalid_json)?;
        if object.len() != 2 || !object.contains_key("name") || !object.contains_key("value") {
            return Err(invalid_json());
        }
        let name = object["name"].as_str().ok_or_else(invalid_json)?;
        let value = object["value"].as_str().ok_or_else(invalid_json)?;
        if name.len() > MAX_LOCAL_STORAGE_NAME_BYTES {
            return Err(too_large("localStorage item"));
        }
        parsed.push(LocalStorageItem {
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }
    Ok(parsed)
}

/// Check Playwright's `indexedDB` structure without interpreting the values:
/// this build restores JSON-representable records only, so an encoded value is
/// a typed refusal rather than a silent drop.
fn parse_indexed_db(value: &Value) -> Result<Vec<Value>, BrowserError> {
    let databases = value.as_array().ok_or_else(invalid_json)?;
    if databases.len() > MAX_INDEXED_DB_DATABASES {
        return Err(too_large("IndexedDB database"));
    }
    for database in databases {
        let database = database.as_object().ok_or_else(invalid_json)?;
        if !keys_within(database, &["name", "version", "stores"]) {
            return Err(invalid_json());
        }
        database
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty() && name.len() <= 1024)
            .ok_or_else(invalid_json)?;
        database
            .get("version")
            .and_then(Value::as_u64)
            .filter(|version| *version > 0)
            .ok_or_else(invalid_json)?;
        let stores = database
            .get("stores")
            .and_then(Value::as_array)
            .ok_or_else(invalid_json)?;
        if stores.len() > MAX_INDEXED_DB_STORES {
            return Err(too_large("IndexedDB object store"));
        }
        for store in stores {
            let store = store.as_object().ok_or_else(invalid_json)?;
            if !keys_within(
                store,
                &[
                    "name",
                    "autoIncrement",
                    "keyPath",
                    "keyPathArray",
                    "records",
                    "indexes",
                ],
            ) {
                return Err(invalid_json());
            }
            store
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(invalid_json)?;
            if let Some(auto_increment) = store.get("autoIncrement") {
                auto_increment.as_bool().ok_or_else(invalid_json)?;
            }
            check_key_path(store)?;
            let records = store
                .get("records")
                .and_then(Value::as_array)
                .ok_or_else(invalid_json)?;
            if records.len() > MAX_INDEXED_DB_RECORDS {
                return Err(too_large("IndexedDB record"));
            }
            for record in records {
                let record = record.as_object().ok_or_else(invalid_json)?;
                if record.contains_key("keyEncoded") || record.contains_key("valueEncoded") {
                    return Err(BrowserError::InvalidArgument(ENCODED_INDEXED_DB.into()));
                }
                if !keys_within(record, &["key", "value"]) || !record.contains_key("value") {
                    return Err(invalid_json());
                }
            }
            let indexes = match store.get("indexes") {
                None => continue,
                Some(Value::Array(indexes)) => indexes,
                Some(_) => return Err(invalid_json()),
            };
            if indexes.len() > MAX_INDEXED_DB_STORES {
                return Err(too_large("IndexedDB index"));
            }
            for index in indexes {
                let index = index.as_object().ok_or_else(invalid_json)?;
                if !keys_within(
                    index,
                    &["name", "keyPath", "keyPathArray", "multiEntry", "unique"],
                ) {
                    return Err(invalid_json());
                }
                index
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(invalid_json)?;
                // JSON drops `undefined`, so a compound index key arrives as
                // `keyPathArray` alone; at least one of the two is mandatory.
                if index.get("keyPath").is_none() && index.get("keyPathArray").is_none() {
                    return Err(invalid_json());
                }
                check_key_path(index)?;
                for flag in ["multiEntry", "unique"] {
                    if let Some(flag) = index.get(flag) {
                        flag.as_bool().ok_or_else(invalid_json)?;
                    }
                }
            }
        }
    }
    Ok(databases.clone())
}

fn keys_within(object: &serde_json::Map<String, Value>, allowed: &[&str]) -> bool {
    object.keys().all(|key| allowed.contains(&key.as_str()))
}

/// A store has either a string `keyPath`, a compound `keyPathArray`, or neither
/// (out-of-line keys). Playwright's collect never sets both.
fn check_key_path(store: &serde_json::Map<String, Value>) -> Result<(), BrowserError> {
    if store.contains_key("keyPath") && store.contains_key("keyPathArray") {
        return Err(invalid_json());
    }
    if store.get("keyPath").is_some_and(|path| !path.is_string()) {
        return Err(invalid_json());
    }
    if let Some(paths) = store.get("keyPathArray") {
        let paths = paths.as_array().ok_or_else(invalid_json)?;
        if !paths.iter().all(Value::is_string) {
            return Err(invalid_json());
        }
    }
    Ok(())
}

fn check_state_size(state: &BrowserState) -> Result<(), BrowserError> {
    let length = serde_json::to_vec(state).map_err(|_| invalid_json())?.len();
    if length > MAX_STATE_BYTES {
        return Err(BrowserError::InvalidArgument(
            "browser state exceeds 4 MiB".into(),
        ));
    }
    Ok(())
}

/// The limits upstream itself enforces at runtime (4096 cookies) plus the
/// bounds this build keeps for its own writes and before a restore mutates
/// anything.
pub fn validate_state(state: &BrowserState) -> Result<(), BrowserError> {
    if state.cookies.len() > MAX_STATE_COOKIES {
        return Err(too_large("cookie"));
    }
    if state.origins.len() > MAX_STATE_ORIGINS {
        return Err(too_large("browser state origin"));
    }
    for origin in &state.origins {
        if origin.origin.is_empty() || origin.origin.len() > MAX_ORIGIN_BYTES {
            return Err(invalid_origin());
        }
        if origin.local_storage.len() > MAX_LOCAL_STORAGE_ITEMS {
            return Err(too_large("localStorage item"));
        }
        for item in &origin.local_storage {
            if item.name.len() > MAX_LOCAL_STORAGE_NAME_BYTES {
                return Err(too_large("localStorage item"));
            }
        }
        if !origin.indexed_db.is_empty() {
            parse_indexed_db(&Value::Array(origin.indexed_db.clone()))?;
        }
    }
    check_state_size(state)
}

/// A restore target must be a canonical HTTP(S) origin: writing another
/// scheme's storage would need a different CDP storage key, and a URL with a
/// path or query is not an origin at all. The string is normalized, so a
/// trailing slash in a hand-written file addresses the same storage.
pub fn canonical_origin(origin: &str) -> Result<String, BrowserError> {
    if origin.is_empty() || origin.len() > MAX_ORIGIN_BYTES || origin.chars().any(char::is_control)
    {
        return Err(invalid_origin());
    }
    let parsed = url::Url::parse(origin).map_err(|_| invalid_origin())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(invalid_origin());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(invalid_origin());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(invalid_origin());
    }
    if !matches!(parsed.path(), "" | "/") {
        return Err(invalid_origin());
    }
    Ok(parsed.origin().ascii_serialization())
}

/// Validate every origin and resolve duplicates before the caller mutates
/// cookies or storage, so a malformed file cannot half-apply.
pub(crate) fn prepare_restore(state: &BrowserState) -> Result<Vec<RestoreOrigin>, BrowserError> {
    validate_state(state)?;
    let mut prepared: Vec<RestoreOrigin> = Vec::with_capacity(state.origins.len());
    for origin in &state.origins {
        let canonical = canonical_origin(&origin.origin)?;
        if prepared.iter().any(|entry| entry.origin == canonical) {
            return Err(BrowserError::InvalidArgument(
                "duplicate browser state origin".into(),
            ));
        }
        prepared.push(RestoreOrigin {
            origin: canonical,
            local_storage: origin.local_storage.clone(),
            indexed_db: origin.indexed_db.clone(),
        });
    }
    Ok(prepared)
}

/// Read a state file with the protections D-035 keeps: a regular file under
/// 4 MiB, opened with `O_NOFOLLOW` so a swapped-in symlink is refused.
pub async fn read_state_file(path: &Path) -> Result<BrowserState, BrowserError> {
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|error| BrowserError::Io(error.to_string()))?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_STATE_BYTES as u64 {
        return Err(BrowserError::InvalidArgument(
            "state must be a regular file under 4 MiB".into(),
        ));
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc_o_nofollow());
    }
    let file = options
        .open(path)
        .await
        .map_err(|error| BrowserError::Io(error.to_string()))?;
    if !file
        .metadata()
        .await
        .map_err(|error| BrowserError::Io(error.to_string()))?
        .is_file()
    {
        return Err(BrowserError::InvalidArgument(
            "state must be a regular file under 4 MiB".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_STATE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| BrowserError::Io(error.to_string()))?;
    parse_state(&bytes)
}

/// Write a state file with the same protections: a new private file only
/// (`create_new` refuses to overwrite or follow a symlink into existing
/// credentials), 0600 on Unix and at most 4 MiB.
pub async fn write_state_file(path: &Path, state: &BrowserState) -> Result<(), BrowserError> {
    validate_state(state)?;
    let json =
        serde_json::to_vec_pretty(state).map_err(|error| BrowserError::Io(error.to_string()))?;
    if json.len() > MAX_STATE_BYTES {
        return Err(BrowserError::InvalidArgument(
            "browser state exceeds 4 MiB".into(),
        ));
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .await
        .map_err(|error| BrowserError::Io(error.to_string()))?;
    let written = async {
        file.write_all(&json).await?;
        file.sync_all().await
    }
    .await;
    if let Err(error) = written {
        let _ = tokio::fs::remove_file(path).await;
        return Err(BrowserError::Io(error.to_string()));
    }
    Ok(())
}

/// `O_NOFOLLOW` without a libc dependency (Linux, Android, macOS, BSDs).
#[cfg(unix)]
fn libc_o_nofollow() -> i32 {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        0o400000
    } else {
        0x0100
    }
}

/// Collect this origin's IndexedDB in Playwright's shape. Values that JSON
/// cannot represent (Date, Map, Set, Blob, typed arrays, cycles, ...) make the
/// script return an error instead of dropping or mangling them.
pub(crate) const INDEXED_DB_COLLECT_SCRIPT: &str = r#"async function() {
    const LIMITS = { databases: 64, stores: 256, records: 4096 };
    const isPlain = value => {
        if (value === null || typeof value !== 'object') return true;
        const proto = Object.getPrototypeOf(value);
        return proto === Object.prototype || proto === null;
    };
    const safe = (value, seen, depth) => {
        if (depth > 32) return false;
        if (value === null) return true;
        const kind = typeof value;
        if (kind === 'string' || kind === 'boolean') return true;
        if (kind === 'number') return Number.isFinite(value) && !Object.is(value, -0);
        if (kind !== 'object') return false;
        if (seen.has(value)) return false;
        seen.add(value);
        let ok = true;
        if (Array.isArray(value)) {
            for (const item of value) { if (!safe(item, seen, depth + 1)) { ok = false; break; } }
        } else if (isPlain(value)) {
            for (const key of Object.keys(value)) { if (!safe(value[key], seen, depth + 1)) { ok = false; break; } }
        } else { ok = false; }
        seen.delete(value);
        return ok;
    };
    const request = (source, result) => new Promise((resolve, reject) => {
        const outcome = source();
        outcome.onsuccess = () => resolve(result(outcome.result));
        outcome.onerror = () => reject(outcome.error);
    });
    const opened = [];
    try {
        const infos = await indexedDB.databases();
        if (infos.length > LIMITS.databases) throw new Error('too many databases');
        const databases = [];
        for (const info of infos.slice().sort((left, right) => (left.name < right.name ? -1 : left.name > right.name ? 1 : 0))) {
            if (!info.name || !info.version) throw new Error('database name or version is unset');
            const db = await request(() => indexedDB.open(info.name), result => result);
            opened.push(db);
            const names = [...db.objectStoreNames];
            if (names.length > LIMITS.stores) throw new Error('too many object stores');
            if (names.length === 0) { databases.push({name: info.name, version: info.version, stores: []}); continue; }
            const transaction = db.transaction(names, 'readonly');
            const stores = await Promise.all(names.map(async name => {
                const store = transaction.objectStore(name);
                const keys = await request(() => store.getAllKeys(), result => result);
                if (keys.length > LIMITS.records) throw new Error('too many records');
                const records = await Promise.all(keys.map(async key => {
                    const record = {};
                    if (store.keyPath === null) {
                        if (!safe(key, new Set(), 0)) throw new Error('key is not JSON-representable');
                        record.key = key;
                    }
                    const value = await request(() => store.get(key), result => result);
                    if (!safe(value, new Set(), 0)) throw new Error('value is not JSON-representable');
                    record.value = value;
                    return record;
                }));
                const indexes = [...store.indexNames].map(name => {
                    const index = store.index(name);
                    const entry = {name: index.name, multiEntry: index.multiEntry, unique: index.unique};
                    if (typeof index.keyPath === 'string') entry.keyPath = index.keyPath;
                    else entry.keyPathArray = index.keyPath;
                    return entry;
                });
                const entry = {name, records, indexes, autoIncrement: store.autoIncrement};
                if (typeof store.keyPath === 'string') entry.keyPath = store.keyPath;
                else if (Array.isArray(store.keyPath)) entry.keyPathArray = store.keyPath;
                return entry;
            }));
            databases.push({name: info.name, version: info.version, stores});
        }
        return {databases};
    } catch (error) {
        return {error: 'Unable to serialize IndexedDB: ' + (error && error.message ? error.message : String(error))};
    } finally {
        for (const db of opened) { try { db.close(); } catch (error) { /* already closed */ } }
    }
}"#;

/// Replace this origin's IndexedDB with Playwright's snapshot.
pub(crate) const INDEXED_DB_RESTORE_SCRIPT: &str = r#"async function(databases) {
    try {
        for (const info of await indexedDB.databases()) {
            if (!info.name) continue;
            const deletion = indexedDB.deleteDatabase(info.name);
            await new Promise((resolve, reject) => {
                deletion.onsuccess = () => resolve(undefined);
                deletion.onerror = () => reject(deletion.error);
                deletion.onblocked = () => reject(new Error('database ' + info.name + ' is still open'));
            });
        }
        for (const info of databases) {
            const open = indexedDB.open(info.name, info.version);
            open.onupgradeneeded = () => {
                const db = open.result;
                for (const store of info.stores) {
                    const options = {autoIncrement: store.autoIncrement};
                    if (store.keyPathArray !== undefined) options.keyPath = store.keyPathArray;
                    else if (store.keyPath !== undefined) options.keyPath = store.keyPath;
                    const objectStore = db.createObjectStore(store.name, options);
                    for (const index of store.indexes || []) {
                        const path = index.keyPathArray !== undefined ? index.keyPathArray : index.keyPath;
                        objectStore.createIndex(index.name, path, {multiEntry: index.multiEntry, unique: index.unique});
                    }
                }
            };
            const db = await new Promise((resolve, reject) => {
                open.onsuccess = () => resolve(open.result);
                open.onerror = () => reject(open.error);
                open.onblocked = () => reject(new Error('database ' + info.name + ' is blocked'));
            });
            if (db.objectStoreNames.length === 0) { db.close(); continue; }
            const names = [...db.objectStoreNames];
            const transaction = db.transaction(names, 'readwrite');
            await Promise.all(names.map(name => {
                const snapshot = info.stores.find(store => store.name === name);
                const objectStore = transaction.objectStore(name);
                return Promise.all((snapshot ? snapshot.records : []).map(record => {
                    const added = record.key === undefined
                        ? objectStore.add(record.value)
                        : objectStore.add(record.value, record.key);
                    return new Promise((resolve, reject) => {
                        added.onsuccess = () => resolve(undefined);
                        added.onerror = () => reject(added.error);
                    });
                }));
            }));
            db.close();
        }
        return null;
    } catch (error) {
        return 'Unable to restore IndexedDB: ' + (error && error.message ? error.message : String(error));
    }
}"#;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("rs-state-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn invalid(result: Result<BrowserState, BrowserError>) -> String {
        match result {
            Err(BrowserError::InvalidArgument(message)) => message,
            other => panic!("expected InvalidArgument, got {other:?}"),
        }
    }

    /// The exact shape pinned upstream writes for
    /// `test_sync_state_round_trip` (`_check_json`), including an empty
    /// `indexedDB` array and no `version`.
    fn upstream_file() -> Value {
        json!({
            "cookies": [{
                "name": "login", "value": "saved", "domain": "state.test", "path": "/",
                "expires": -1, "httpOnly": false, "secure": false, "sameSite": "Lax"
            }],
            "origins": [{
                "origin": "http://state.test",
                "localStorage": [{"name": "login", "value": "saved"}],
                "indexedDB": [{
                    "name": "auth", "version": 1, "stores": [{
                        "name": "tokens",
                        "records": [{"value": {"id": 1, "value": "saved"}}],
                        "indexes": [],
                        "autoIncrement": false,
                        "keyPath": "id"
                    }]
                }]
            }]
        })
    }

    #[test]
    fn a_playwright_file_is_read_field_for_field() {
        let state = parse_state(upstream_file().to_string().as_bytes()).unwrap();
        assert_eq!(state.cookies.len(), 1);
        assert_eq!(state.origins.len(), 1);
        let origin = &state.origins[0];
        assert_eq!(origin.origin, "http://state.test");
        assert_eq!(
            origin.local_storage,
            vec![LocalStorageItem {
                name: "login".into(),
                value: "saved".into()
            }]
        );
        assert_eq!(origin.indexed_db[0]["name"], json!("auth"));
        assert_eq!(
            origin.indexed_db[0]["stores"][0]["records"][0]["value"]["value"],
            json!("saved")
        );
    }

    #[test]
    fn a_written_file_is_the_playwright_shape_and_round_trips() {
        let state = parse_state(upstream_file().to_string().as_bytes()).unwrap();
        let json = serde_json::to_value(&state).unwrap();
        // No Rust-only `version`, camelCase `localStorage`/`indexedDB`.
        assert!(json.get("version").is_none());
        let origin = &json["origins"][0];
        assert_eq!(origin["localStorage"][0]["name"], json!("login"));
        assert_eq!(origin["indexedDB"][0]["stores"][0]["name"], json!("tokens"));
        // An empty IndexedDB snapshot is omitted rather than written as `[]`:
        // `[]` would tell a Playwright restore that the origin has no databases.
        let without = BrowserState {
            cookies: vec![],
            origins: vec![BrowserOriginState {
                origin: "https://a.test".into(),
                local_storage: vec![],
                indexed_db: vec![],
            }],
        };
        let written = serde_json::to_value(&without).unwrap();
        assert!(written["origins"][0].get("indexedDB").is_none());
        assert_eq!(
            parse_state(written.to_string().as_bytes()).unwrap(),
            without
        );
    }

    #[test]
    fn legacy_rust_files_are_still_read() {
        for (name, body) in [
            (
                "v1",
                r#"{"version":1,"cookies":[{"name":"a","value":"b"}]}"#,
            ),
            (
                "v2",
                r#"{"version":2,"cookies":[],"origins":[{"origin":"https://a.test","local_storage":[{"name":"k","value":"v"}]}]}"#,
            ),
        ] {
            let state = parse_state(body.as_bytes()).unwrap();
            assert_eq!(state.cookies.len(), usize::from(name == "v1"), "{name}");
            if name == "v2" {
                assert_eq!(state.origins[0].local_storage[0].value, "v");
            }
        }
        assert_eq!(
            invalid(parse_state(br#"{"version":3,"cookies":[]}"#)),
            "unsupported browser state version"
        );
    }

    #[test]
    fn an_encoded_indexed_db_value_is_refused_by_name() {
        let file = json!({"cookies": [], "origins": [{
            "origin": "https://a.test",
            "indexedDB": [{"name": "auth", "version": 1, "stores": [{
                "name": "tokens",
                "records": [{"value": json!({"d": "1970-01-01T00:00:00.000Z"})}],
                "indexes": [],
                "autoIncrement": false
            }]}]
        }]});
        // A plain JSON value is accepted; the encoded form is not.
        assert!(parse_state(file.to_string().as_bytes()).is_ok());
        let mut encoded = file.clone();
        encoded["origins"][0]["indexedDB"][0]["stores"][0]["records"][0] =
            json!({"valueEncoded": {"d": "1970-01-01T00:00:00.000Z"}});
        assert_eq!(
            invalid(parse_state(encoded.to_string().as_bytes())),
            ENCODED_INDEXED_DB
        );
        let mut key_encoded = file;
        key_encoded["origins"][0]["indexedDB"][0]["stores"][0]["records"][0] =
            json!({"value": null, "keyEncoded": {"v": "undefined"}});
        assert_eq!(
            invalid(parse_state(key_encoded.to_string().as_bytes())),
            ENCODED_INDEXED_DB
        );
    }

    #[test]
    fn unknown_and_conflicting_fields_are_refused() {
        for body in [
            json!({"cookies": [], "sessionStorage": {}}),
            json!({"cookies": [], "origins": [{"origin": "https://a.test", "sessionStorage": []}]}),
            json!({"cookies": [], "origins": [{"origin": "https://a.test",
                "localStorage": [], "local_storage": []}]}),
            json!({"cookies": [], "origins": [{"origin": "https://a.test",
                "localStorage": [{"name": "k", "value": "v", "extra": 1}]}]}),
            json!({"cookies": {}, "origins": []}),
            json!({"origins": "nope"}),
            json!([1, 2, 3]),
        ] {
            assert_eq!(
                invalid(parse_state(body.to_string().as_bytes())),
                "invalid browser state JSON",
                "{body}"
            );
        }
    }

    #[test]
    fn restore_targets_must_be_canonical_http_origins() {
        assert_eq!(
            canonical_origin("https://a.test").unwrap(),
            "https://a.test"
        );
        assert_eq!(
            canonical_origin("https://a.test/").unwrap(),
            "https://a.test"
        );
        assert_eq!(
            canonical_origin("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            canonical_origin("http://a.test:80").unwrap(),
            "http://a.test"
        );
        for bad in [
            "https://a.test/path",
            "https://a.test/?q=1",
            "https://a.test/#f",
            "file:///etc/passwd",
            "data:text/html,hi",
            "javascript:alert(1)",
            "https://user:pw@a.test",
            "https://",
            "",
        ] {
            assert!(canonical_origin(bad).is_err(), "{bad}");
        }
        // Two spellings of one origin in one file would apply ambiguously.
        let duplicate = BrowserState {
            cookies: vec![],
            origins: vec![
                BrowserOriginState {
                    origin: "https://a.test".into(),
                    ..Default::default()
                },
                BrowserOriginState {
                    origin: "https://a.test/".into(),
                    ..Default::default()
                },
            ],
        };
        assert_eq!(
            prepare_restore(&duplicate).unwrap_err(),
            BrowserError::InvalidArgument("duplicate browser state origin".into())
        );
    }

    #[tokio::test]
    async fn malicious_state_files_are_refused() {
        let dir = dir("read");
        let valid = dir.join("ok.json");
        std::fs::write(
            &valid,
            r#"{"version":1,"cookies":[{"name":"a","value":"b"}]}"#,
        )
        .unwrap();
        assert_eq!(read_state_file(&valid).await.unwrap().cookies.len(), 1);

        // Oversized (sparse file, no 4 MiB write needed).
        let big = dir.join("big.json");
        std::fs::File::create(&big)
            .unwrap()
            .set_len(MAX_STATE_BYTES as u64 + 1)
            .unwrap();
        assert!(invalid(read_state_file(&big).await).contains("4 MiB"));
        // Deep nesting is a JSON error, not a stack overflow.
        let deep = dir.join("deep.json");
        std::fs::write(
            &deep,
            format!(
                r#"{{"version":1,"cookies":{}{}}}"#,
                "[".repeat(100_000),
                "]".repeat(100_000)
            ),
        )
        .unwrap();
        assert_eq!(
            invalid(read_state_file(&deep).await),
            "invalid browser state JSON"
        );
        // Wrong schema, garbage and an unknown IndexedDB field.
        for (name, body, message) in [
            (
                "schema.json",
                r#"{"version":"x","cookies":{}}"#,
                "invalid browser state JSON",
            ),
            (
                "garbage.json",
                "\u{0}not json",
                "invalid browser state JSON",
            ),
            (
                "idb.json",
                r#"{"version":2,"cookies":[],"indexedDB":[]}"#,
                "invalid browser state JSON",
            ),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            assert_eq!(invalid(read_state_file(&path).await), message, "{name}");
        }
        // Directories and symlinks (even to a valid state) are refused.
        assert!(invalid(read_state_file(&dir).await).contains("regular file"));
        #[cfg(unix)]
        {
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&valid, &link).unwrap();
            assert!(invalid(read_state_file(&link).await).contains("regular file"));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn state_writes_are_private_and_never_overwrite_or_follow_links() {
        let dir = dir("write");
        let state = BrowserState {
            cookies: vec![json!({"name":"sid","value":"secret"})],
            origins: Vec::new(),
        };
        let path = dir.join("s.json");
        write_state_file(&path, &state).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Existing file: refused, content unchanged.
        assert!(write_state_file(&path, &state).await.is_err());
        assert_eq!(read_state_file(&path).await.unwrap(), state);
        #[cfg(unix)]
        {
            // A dangling symlink pointing outside: refused, target not created.
            let target = dir.join("outside-target");
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(write_state_file(&link, &state).await.is_err());
            assert!(!target.exists());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
