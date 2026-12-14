//! Upstream `PlaywrightConfig.init_script`.
//!
//! `_browsers/_validators.py` validates the option while the config is built
//! (the path exists, is a file, is absolute) and `_browsers/_base.py` hands it
//! to Playwright's context (`ctx.add_init_script(path=config.init_script)`), so
//! every new document of the session runs the file before its own scripts.
//! Playwright reaches the browser as
//! [`INIT_SCRIPT_CDP_METHOD`](crate::INIT_SCRIPT_CDP_METHOD), which is what
//! [`BrowserClient::open_page`](crate::BrowserClient::open_page) sends once per
//! page before the caller can navigate it.
//!
//! Validation messages are upstream's, so a caller that ports a script and a
//! path gets the same text back.

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use crate::BrowserError;

/// The CDP command Playwright's `context.addInitScript` sends: its `source` is
/// run in every new document of the page, before the document's own scripts.
/// Obscura v0.2.7 implements it too
/// (`crates/obscura-cdp/src/domains/page.rs`, `addScriptToEvaluateOnNewDocument`).
pub const INIT_SCRIPT_CDP_METHOD: &str = "Page.addScriptToEvaluateOnNewDocument";

/// A JavaScript file that passed upstream's validation (`_is_invalid_file_path`)
/// and has been read into memory.
///
/// Pre-serializes the CDP `params` JSON (`{"source":...}`) once at construction
/// time so registering the script on every opened page avoids intermediate
/// `serde_json::Value` maps and repeated JS string escaping.
#[derive(Clone, Debug)]
pub struct InitScript {
    source: Arc<str>,
    cdp_params_json: Arc<str>,
}

impl PartialEq for InitScript {
    fn eq(&self, other: &Self) -> bool {
        self.source == other.source
    }
}

impl Eq for InitScript {}

fn encode_cdp_params_json(source: &str) -> Arc<str> {
    let mut buf = String::with_capacity(source.len() + 16);
    buf.push_str(r#"{"source":"#);
    // `serde_json::to_string` on `&str` always succeeds and emits a valid
    // JSON string literal with exact escaping.
    let escaped = serde_json::to_string(source).unwrap_or_else(|_| "\"\"".to_owned());
    buf.push_str(&escaped);
    buf.push('}');
    Arc::from(buf)
}

impl InitScript {
    /// Validate `path` the way upstream `PlaywrightConfig.__post_init__` does
    /// and read the file. Nothing is registered on a browser here: a client
    /// takes the script at launch and applies it to each page it opens.
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, InitScriptError> {
        let path = path.as_ref();
        let shown = path.display().to_string();
        // Order and wording follow `_is_invalid_file_path`.
        if !path.exists() {
            return Err(InitScriptError::NotFound { path: shown });
        }
        if !path.is_file() {
            return Err(InitScriptError::NotAFile { path: shown });
        }
        if !path.is_absolute() {
            return Err(InitScriptError::NotAbsolute { path: shown });
        }
        let source =
            std::fs::read_to_string(path).map_err(|error| InitScriptError::Unreadable {
                path: shown.clone(),
                reason: error.to_string(),
            })?;
        Ok(Self::from_source(source))
    }

    /// Build a script from source the caller already holds. Callers that take a
    /// path from a user go through [`Self::from_path`] instead, so the same
    /// validation runs.
    pub fn from_source(source: impl Into<String>) -> Self {
        let source = source.into();
        let cdp_params_json = encode_cdp_params_json(&source);
        Self {
            source: Arc::from(source),
            cdp_params_json,
        }
    }

    /// The JavaScript registered in every new document.
    #[inline]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Pre-serialized CDP `params` JSON (`{"source":"..."}`) for fast-path
    /// `Page.addScriptToEvaluateOnNewDocument` framing without per-page
    /// re-escaping or `serde_json::Value` heap allocations.
    #[inline]
    pub(crate) fn cdp_params_json(&self) -> &str {
        &self.cdp_params_json
    }
}

/// Why an `init_script` path was refused. The first three are upstream's
/// `ValueError` cases; `Unreadable` is the file being valid but unreadable,
/// which Playwright reports when it reads the script.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InitScriptError {
    NotFound { path: String },
    NotAFile { path: String },
    NotAbsolute { path: String },
    Unreadable { path: String, reason: String },
}

impl fmt::Display for InitScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound { path } => write!(f, "Init script path not found: {path}"),
            Self::NotAFile { path } => write!(f, "Init script is not a file: {path}"),
            Self::NotAbsolute { path } => write!(f, "Init script is not an absolute path: {path}"),
            Self::Unreadable { path, reason } => {
                write!(f, "Init script could not be read: {path}: {reason}")
            }
        }
    }
}

impl std::error::Error for InitScriptError {}

impl From<InitScriptError> for BrowserError {
    fn from(error: InitScriptError) -> Self {
        Self::InvalidArgument(error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A private directory per test, so parallel tests never share a file.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-init-script-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_readable_absolute_file_is_the_script_source() {
        let dir = scratch("read");
        let path = dir.join("probe.js");
        std::fs::write(&path, "window.__init = 1;\n").unwrap();
        let script = InitScript::from_path(&path).expect("valid path");
        assert_eq!(script.source(), "window.__init = 1;\n");
        let parsed: serde_json::Value = serde_json::from_str(script.cdp_params_json()).unwrap();
        assert_eq!(parsed["source"], "window.__init = 1;\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Upstream `_is_invalid_file_path`: `Init script path not found: {value}`.
    #[test]
    fn a_missing_path_names_itself() {
        let dir = scratch("missing");
        let path = dir.join("absent.js");
        let error = InitScript::from_path(&path).expect_err("missing path");
        assert_eq!(
            error.to_string(),
            format!("Init script path not found: {}", path.display())
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Upstream `_is_invalid_file_path`: `Init script is not a file: {value}`.
    #[test]
    fn a_directory_is_not_a_script() {
        let dir = scratch("directory");
        let path = dir.join("folder");
        std::fs::create_dir_all(&path).unwrap();
        let error = InitScript::from_path(&path).expect_err("directory");
        assert_eq!(
            error.to_string(),
            format!("Init script is not a file: {}", path.display())
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Upstream `_is_invalid_file_path`: `Init script is not an absolute path`.
    /// Cargo runs a package's unit tests with the package root as the working
    /// directory, so its own manifest is an existing relative path.
    #[test]
    fn a_relative_path_is_refused_even_when_it_exists() {
        let error = InitScript::from_path("Cargo.toml").expect_err("relative path");
        assert_eq!(
            error.to_string(),
            "Init script is not an absolute path: Cargo.toml"
        );
    }

    #[test]
    fn an_unreadable_file_is_reported_not_ignored() {
        let dir = scratch("unreadable");
        let path = dir.join("binary.js");
        // Not UTF-8: the source cannot be registered as a string.
        std::fs::write(&path, [0xff, 0xfe, 0xfd]).unwrap();
        let error = InitScript::from_path(&path).expect_err("invalid UTF-8");
        assert!(
            error.to_string().starts_with(&format!(
                "Init script could not be read: {}",
                path.display()
            )),
            "{error}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A refused path is an argument error, so the MCP executor and the CLI
    /// report `invalid_arguments` rather than a browser failure.
    #[test]
    fn a_refused_path_is_an_invalid_argument() {
        let error: BrowserError = InitScriptError::NotFound {
            path: "/nope.js".into(),
        }
        .into();
        assert!(
            matches!(error, BrowserError::InvalidArgument(_)),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "invalid browser argument: Init script path not found: /nope.js"
        );
    }
}
