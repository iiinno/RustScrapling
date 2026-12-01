//! Fallback for browser engines without the CDP `DOMStorage` domain.
//!
//! Upstream `save_state` / `load_state` use Playwright's storage APIs. The
//! primary Rust path (`BrowserClient::save_state_for_page` and
//! `restore_state_for_page`) reads the first-party storage key from
//! `Storage.getStorageKeyForFrame` and then `DOMStorage.*`, and reaches other
//! origins through a page whose documents are served from this process.
//! Obscura v0.2.7 implements neither domain, but it does implement
//! `Runtime.evaluate`, so the active origin's `localStorage` can still be read
//! and replaced from page JavaScript while cookies keep using
//! `Storage.getCookies` / `Storage.setCookies`.
//!
//! `Runtime.enable` is never sent (docs/DECISIONS.md D-007); the JavaScript runs
//! in the page's utility world through `BrowserPage::evaluate_expression`.
//! State files are read and written by `rustscrapling_browser::state`, so both
//! paths share the 4 MiB, regular-file, no-symlink and format rules; this
//! fallback can only write the page's own origin, so it refuses a file with
//! more than one origin.

use rustscrapling_browser::{
    BrowserPage, LocalStorageItem, MAX_LOCAL_STORAGE_ITEMS, MAX_LOCAL_STORAGE_NAME_BYTES,
};
use serde_json::Value;

use crate::backend::BackendError;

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

/// Whether a CDP failure means "this engine has no storage domains" (Obscura
/// v0.2.7) rather than a real error. Only `rustscrapling-browser`'s own
/// messages and the CDP error object are matched, never a remote page.
pub(crate) fn storage_domain_unavailable(error: &rustscrapling_browser::BrowserError) -> bool {
    let rustscrapling_browser::BrowserError::Protocol(message) = error else {
        return false;
    };
    message.contains("missing storage key for main frame") || message.contains("DOMStorage")
}
