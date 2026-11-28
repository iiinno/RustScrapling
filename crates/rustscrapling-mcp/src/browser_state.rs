//! Fallback for browser engines without the CDP `DOMStorage` domain.
//!
//! Upstream `save_state` / `load_state` use Playwright's storage APIs. The
//! primary Rust path (`BrowserClient::save_state_file_for_page` and
//! `restore_state_file_for_page`) reads the first-party storage key from
//! `Storage.getStorageKeyForFrame` and then `DOMStorage.*`. Obscura v0.2.7
//! implements neither domain, but it does implement `Runtime.evaluate`, so the
//! active origin's `localStorage` can still be read and replaced from page
//! JavaScript while cookies keep using `Storage.getCookies` / `Storage.setCookies`.
//!
//! `Runtime.enable` is never sent (docs/DECISIONS.md D-007); the JavaScript runs
//! in the page's utility world through `BrowserPage::evaluate_expression`.
//! Files read and written here are the same Playwright-compatible JSON that
//! the primary path uses, with the same 4 MiB, regular-file, no-symlink and
//! no-IndexedDB rules.

use std::{
    io::{Read, Write},
    path::Path,
};

use rustscrapling_browser::{BrowserPage, BrowserState, LocalStorageItem};
use serde_json::Value;

use crate::backend::BackendError;

/// Upstream writes a plain JSON file; the CDP path caps it at 4 MiB.
const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOCAL_STORAGE_ITEMS: usize = 4096;
const MAX_LOCAL_STORAGE_NAME_BYTES: usize = 65_536;

/// Read the active top-level origin and its `localStorage` entries.
///
/// Returns `None` for a document without HTTP(S) storage (for example
/// `about:blank`), so the caller can report the same typed error the CDP path
/// produces.
pub(crate) async fn read_local_storage(
    page: &BrowserPage,
) -> Result<Option<(String, Vec<LocalStorageItem>)>, BackendError> {
    const SCRIPT: &str = r#"function() {
        const location = globalThis.location;
        if (!/^https?:$/.test(location.protocol)) return null;
        const storage = globalThis.localStorage;
        if (!storage) return null;
        const items = [];
        for (let index = 0; index < storage.length; index += 1) {
            const name = storage.key(index);
            if (name === null) continue;
            const value = storage.getItem(name);
            if (value !== null) items.push([name, value]);
        }
        items.sort((left, right) => (left[0] < right[0] ? -1 : left[0] > right[0] ? 1 : 0));
        return { origin: location.origin, items };
    }"#;
    let value = page.evaluate_expression(SCRIPT, None, true).await?;
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    let origin = object
        .get("origin")
        .and_then(Value::as_str)
        .filter(|origin| !origin.is_empty() && origin.len() <= 2048)
        .ok_or_else(|| BackendError::new("browser_protocol", "missing page origin"))?;
    let entries = object
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| BackendError::new("browser_protocol", "missing localStorage items"))?;
    if entries.len() > MAX_LOCAL_STORAGE_ITEMS {
        return Err(too_many_items());
    }
    let mut items = Vec::with_capacity(entries.len());
    for entry in entries {
        let pair = entry
            .as_array()
            .filter(|pair| pair.len() == 2)
            .ok_or_else(|| BackendError::new("browser_protocol", "invalid localStorage entry"))?;
        let name = pair[0]
            .as_str()
            .ok_or_else(|| BackendError::new("browser_protocol", "invalid localStorage name"))?;
        let value = pair[1]
            .as_str()
            .ok_or_else(|| BackendError::new("browser_protocol", "invalid localStorage value"))?;
        if name.len() > MAX_LOCAL_STORAGE_NAME_BYTES {
            return Err(too_many_items());
        }
        items.push(LocalStorageItem {
            name: name.to_owned(),
            value: value.to_owned(),
        });
    }
    Ok(Some((origin.to_owned(), items)))
}

/// The active document's origin, or `None` when it has no HTTP(S) storage
/// (`about:blank`, `file:`, `data:`).
pub(crate) async fn read_origin(page: &BrowserPage) -> Result<Option<String>, BackendError> {
    const SCRIPT: &str = r#"function() {
        const location = globalThis.location;
        if (!/^https?:$/.test(location.protocol)) return null;
        return location.origin;
    }"#;
    let value = page.evaluate_expression(SCRIPT, None, true).await?;
    Ok(value
        .as_str()
        .filter(|origin| !origin.is_empty() && origin.len() <= 2048)
        .map(str::to_owned))
}

/// Replace the active origin's `localStorage`, refusing a page that has already
/// navigated away from the saved origin.
pub(crate) async fn replace_local_storage(
    page: &BrowserPage,
    origin: &str,
    items: &[LocalStorageItem],
) -> Result<(), BackendError> {
    const SCRIPT: &str = r#"function(payload) {
        const location = globalThis.location;
        if (!/^https?:$/.test(location.protocol)) return "localStorage requires an HTTP(S) top-level page";
        if (!payload || location.origin !== payload.origin) {
            return "saved localStorage origin differs from the current page origin";
        }
        const storage = globalThis.localStorage;
        storage.clear();
        for (const entry of payload.items) storage.setItem(String(entry[0]), String(entry[1]));
        return null;
    }"#;
    let payload = serde_json::json!({
        "origin": origin,
        "items": items
            .iter()
            .map(|item| serde_json::json!([item.name, item.value]))
            .collect::<Vec<_>>(),
    });
    let outcome = page
        .evaluate_expression(SCRIPT, Some(&payload), true)
        .await?;
    match outcome.as_str() {
        // The script returns null on success and a message on refusal.
        None => Ok(()),
        Some(message) => Err(BackendError::new("invalid_arguments", message)),
    }
}

fn too_many_items() -> BackendError {
    BackendError::new("invalid_arguments", "localStorage item limit exceeded")
}

/// Validate and parse a Playwright-compatible state file, with the same rules
/// as `rustscrapling-browser`'s reader.
pub(crate) fn read_state(path: &Path) -> Result<BrowserState, BackendError> {
    let metadata = std::fs::symlink_metadata(path).map_err(state_io)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_STATE_BYTES as u64 {
        return Err(BackendError::new(
            "invalid_arguments",
            "state must be a regular file under 4 MiB",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc_o_nofollow());
    }
    let mut file = options.open(path).map_err(state_io)?;
    if !file.metadata().map_err(state_io)?.is_file() {
        return Err(BackendError::new(
            "invalid_arguments",
            "state must be a regular file under 4 MiB",
        ));
    }
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_STATE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(state_io)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(BackendError::new(
            "invalid_arguments",
            "browser state exceeds 4 MiB",
        ));
    }
    let data: Value = serde_json::from_slice(&bytes)
        .map_err(|_| BackendError::new("invalid_arguments", "invalid browser state JSON"))?;
    let indexed_db = data.get("indexedDB").is_some()
        || data.get("indexed_db").is_some()
        || data
            .get("origins")
            .and_then(Value::as_array)
            .is_some_and(|origins| {
                origins.iter().any(|origin| {
                    origin.get("indexedDB").is_some() || origin.get("indexed_db").is_some()
                })
            });
    if indexed_db {
        return Err(BackendError::new(
            "invalid_arguments",
            "IndexedDB state is unsupported",
        ));
    }
    serde_json::from_value(data)
        .map_err(|_| BackendError::new("invalid_arguments", "invalid browser state JSON"))
}

/// Write a state file with the same protections as the CDP path: a new private
/// file only (`create_new` refuses to follow a symlink or overwrite existing
/// credentials), 0600 on Unix and at most 4 MiB.
pub(crate) fn write_state(path: &Path, state: &BrowserState) -> Result<(), BackendError> {
    let json = serde_json::to_vec_pretty(state)
        .map_err(|error| BackendError::new("browser_io", error.to_string()))?;
    if json.len() > MAX_STATE_BYTES {
        return Err(BackendError::new(
            "invalid_arguments",
            "browser state exceeds 4 MiB",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(state_io)?;
    let written = file.write_all(&json).and_then(|()| file.sync_all());
    if let Err(error) = written {
        let _ = std::fs::remove_file(path);
        return Err(state_io(error));
    }
    Ok(())
}

fn state_io(error: std::io::Error) -> BackendError {
    BackendError::new("state_io", error.to_string())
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

/// Whether a CDP failure means "this engine has no storage domains" (Obscura
/// v0.2.7) rather than a real error. Only `rustscrapling-browser`'s own
/// messages and the CDP error object are matched, never a remote page.
pub(crate) fn storage_domain_unavailable(error: &rustscrapling_browser::BrowserError) -> bool {
    let rustscrapling_browser::BrowserError::Protocol(message) = error else {
        return false;
    };
    message.contains("missing storage key for main frame") || message.contains("DOMStorage")
}
