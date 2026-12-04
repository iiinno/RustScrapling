//! Files that hold secrets (vault entries, session cookies, audit trails).
//!
//! Every file is created owner-only (`0600` on Unix) from the first byte, so
//! no other user can read it while it is being written, and replacements are
//! atomic: a crash leaves either the old or the new content, never a
//! truncated file.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// `O_NOFOLLOW` without a libc dependency (Linux, Android, macOS, BSDs).
#[cfg(unix)]
fn o_nofollow() -> i32 {
    if cfg!(any(target_os = "linux", target_os = "android")) {
        0o400000
    } else {
        0x0100
    }
}

fn private_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(o_nofollow());
    }
    options
}

fn refuse_symlink(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing symlink private file {}", path.display()))
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("inspecting {}: {err}", path.display())),
    }
}

fn ensure_parent(path: &Path) -> Result<(), String> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            let existed = parent.exists();
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating directory {}: {e}", parent.display()))?;
            #[cfg(unix)]
            if !existed {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Read `path` without following symlinks, returning `Ok(None)` when absent.
pub(crate) fn read_no_follow(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, String> {
    refuse_symlink(path)?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(o_nofollow());
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("opening {}: {err}", path.display())),
    };
    let meta = file
        .metadata()
        .map_err(|e| format!("inspecting {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let mut buf = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading {}: {e}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "{} exceeds maximum size of {max_bytes} bytes",
            path.display()
        ));
    }
    Ok(Some(buf))
}

/// A sibling path unique to this process and call, so concurrent writers never
/// share a temporary file.
fn temporary_sibling(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    path.with_file_name(name)
}

/// Replace `path` with `contents`, owner-only, atomically, refusing symlinks.
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), String> {
    refuse_symlink(path)?;
    ensure_parent(path)?;
    let temporary = temporary_sibling(path);
    let result = (|| {
        let mut file = private_options()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|e| format!("creating {}: {e}", temporary.display()))?;
        file.write_all(contents)
            .and_then(|()| file.sync_all())
            .map_err(|e| format!("writing {}: {e}", temporary.display()))?;
        refuse_symlink(path)?;
        std::fs::rename(&temporary, path).map_err(|e| format!("replacing {}: {e}", path.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Open `path` for appending, creating it owner-only.
pub(crate) fn open_append(path: &Path) -> Result<File, String> {
    refuse_symlink(path)?;
    ensure_parent(path)?;
    private_options()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("opening {}: {e}", path.display()))
}

/// Hold an exclusive advisory lock on `<path>.lock` until the guard drops, so
/// two processes cannot interleave a read-modify-write of `path`.
pub(crate) fn lock_exclusive(path: &Path) -> Result<File, String> {
    refuse_symlink(path)?;
    ensure_parent(path)?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let lock_path = path.with_file_name(name);
    refuse_symlink(&lock_path)?;
    let file = private_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| format!("opening lock {}: {e}", lock_path.display()))?;
    file.lock()
        .map_err(|e| format!("locking {}: {e}", lock_path.display()))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-private-file-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn replacement_is_owner_only_and_leaves_no_temporary_file() {
        let dir = scratch("atomic");
        let path = dir.join("secret.json");
        write_atomic(&path, b"first").unwrap();
        write_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("secret.json")]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn appended_files_are_owner_only() {
        let dir = scratch("append");
        let path = dir.join("audit.jsonl");
        writeln!(open_append(&path).unwrap(), "line").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
