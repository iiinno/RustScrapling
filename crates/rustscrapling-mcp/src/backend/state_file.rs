//! Where browser state files live and which filenames callers may address.

use std::path::PathBuf;

use super::BackendError;

/// State is a credential-bearing file. MCP callers can address only a safe
/// filename in a dedicated directory, never arbitrary host filesystem paths.
pub(super) fn state_file_path(name: &str) -> Result<PathBuf, BackendError> {
    let stem = name.strip_suffix(".json").ok_or_else(|| {
        BackendError::new("invalid_state_path", "State filename must end in .json")
    })?;
    if stem.is_empty()
        || stem.len() > 64
        || !stem
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(BackendError::new(
            "invalid_state_path",
            "Use a simple filename such as session.json (letters, digits, _ or -)",
        ));
    }
    let root = std::env::var_os("RUSTSCRAPLING_STATE_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_state_dir);
    if std::fs::symlink_metadata(&root).is_err() {
        std::fs::create_dir_all(&root)
            .map_err(|_| BackendError::new("state_io", "Cannot create browser state directory"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).map_err(
                |_| BackendError::new("state_io", "Cannot protect browser state directory"),
            )?;
        }
    }
    let metadata = std::fs::symlink_metadata(&root)
        .map_err(|_| BackendError::new("state_io", "Cannot inspect browser state directory"))?;
    if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() {
        return Err(BackendError::new(
            "invalid_state_path",
            "Browser state directory must not be a symlink",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(BackendError::new(
                "state_permissions",
                "Browser state directory must have private permissions (0700)",
            ));
        }
    }
    Ok(root.join(name))
}

fn default_state_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(data) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(data)
                .join("RustScrapling")
                .join("browser-states");
        }
    }
    #[cfg(unix)]
    {
        if let Some(data) = std::env::var_os("XDG_STATE_HOME") {
            return PathBuf::from(data)
                .join("rustscrapling")
                .join("browser-states");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".local/state/rustscrapling/browser-states");
        }
    }
    std::env::temp_dir().join("rustscrapling-browser-states")
}
