//! `rustscrapling install obscura`: unpack the pinned Obscura release into the
//! per-user browsers directory and record it, so that fetches find it without
//! `--obscura-path` or `RUSTSCRAPLING_OBSCURA_PATH`.
//!
//! Only the release pinned below is installed, and only after its size and
//! SHA-256 match. On the platform it is built for, the unpacked binary must
//! also answer `--version`; otherwise nothing is installed.

use std::io::{BufReader, Read};
use std::path::{Component, Path};
use std::time::Duration;

use rustscrapling_browser::installed::{
    browsers_dir, read_named_record, InstallRecord, OBSCURA_RECORD,
};
use serde_json::{json, Value};

use super::{
    copy_within, extract_file, fail, fetch, fetch_to_file, install_root, io_failure,
    missing_libraries, runtime, user_digest, verify_digest_and_size, write_record, Failure,
    InstallArgs, MAX_ARCHIVE_BYTES, MAX_EXTRACTED_BYTES, STREAM_BUF_BYTES,
};
#[cfg(test)]
use super::{extract, verify};

const VERSION: &str = "0.2.8";
const RELEASES: &str = "https://github.com/h4ckf0r0day/obscura/releases/download";

/// One archive of the pinned release: the `stealth` build the test suite uses.
struct Pin {
    platform: &'static str,
    asset: &'static str,
    sha256: &'static str,
    size: u64,
}

const PINS: &[Pin] = &[
    Pin {
        platform: "linux64",
        asset: "obscura-x86_64-linux-stealth.tar.gz",
        sha256: "d0238212da6f6951928826c992071d0cf77f6fd6f7061899758799dbbd25c245",
        size: 75_739_119,
    },
    Pin {
        platform: "linux-arm64",
        asset: "obscura-aarch64-linux-stealth.tar.gz",
        sha256: "667d7a11227ab740ade0cc8859cb0005bfd750b0c586212bed3fb9bca7518991",
        size: 73_471_171,
    },
    Pin {
        platform: "mac-x64",
        asset: "obscura-x86_64-macos-stealth.tar.gz",
        sha256: "2dd3e73023e6ecc94b5130834a0c06ee364c13ce8f46aea658ef325c3c8f3800",
        size: 73_461_554,
    },
    Pin {
        platform: "mac-arm64",
        asset: "obscura-aarch64-macos-stealth.tar.gz",
        sha256: "4ca40ef7bf9aac3b24646bc10f4e27df942bf269a2e7918e8ecf3ec9c84ed64b",
        size: 70_992_032,
    },
    Pin {
        platform: "win64",
        asset: "obscura-x86_64-windows-stealth.zip",
        sha256: "3943fb58ec44705a11049dc2366fec8b634edc4405b3a3970f060b45cd9137c7",
        size: 77_318_230,
    },
];

fn host_platform() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("linux64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("macos", "x86_64") => Some("mac-x64"),
        ("macos", "aarch64") => Some("mac-arm64"),
        ("windows", "x86_64") => Some("win64"),
        _ => None,
    }
}

fn executable_name(platform: &str) -> &'static str {
    if platform == "win64" {
        "obscura.exe"
    } else {
        "obscura"
    }
}

/// `RUSTSCRAPLING_OBSCURA_MIRROR` replaces the GitHub release download base.
/// The pinned checksum is still enforced, so a mirror cannot alter builds.
fn download_url(pin: &Pin) -> String {
    let mirror = std::env::var("RUSTSCRAPLING_OBSCURA_MIRROR").unwrap_or_default();
    let base = match mirror.trim_end_matches('/') {
        "" => RELEASES,
        mirror => mirror,
    };
    format!("{base}/v{VERSION}/{}", pin.asset)
}

/// The pin the arguments ask for. Options that cannot be honoured are refused.
fn select(args: &InstallArgs) -> Result<&'static Pin, Failure> {
    if args.allow_unpinned {
        return Err(fail(
            "invalid_arguments",
            "--allow-unpinned does not apply to obscura",
            "Only the pinned Obscura release is installed",
        ));
    }
    let version = args.version.strip_prefix('v').unwrap_or(&args.version);
    if version != "pinned" && version != VERSION {
        return Err(fail(
            "unsupported",
            format!(
                "this release pins Obscura {VERSION}; cannot install {}",
                args.version
            ),
            "Install another build yourself and set RUSTSCRAPLING_OBSCURA_PATH",
        ));
    }
    let platform = match &args.platform {
        Some(platform) => platform.as_str(),
        None => host_platform().ok_or_else(|| {
            fail(
                "unsupported",
                format!(
                    "Obscura {VERSION} has no build for {}/{}",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ),
                "Use Chrome (`rustscrapling install`) or set RUSTSCRAPLING_OBSCURA_PATH",
            )
        })?,
    };
    let pin = PINS
        .iter()
        .find(|pin| pin.platform == platform)
        .ok_or_else(|| {
            fail(
                "invalid_arguments",
                format!("unknown Obscura platform {platform}"),
                "Use linux64, linux-arm64, mac-x64, mac-arm64 or win64",
            )
        })?;
    if user_digest(args)?.is_some_and(|digest| digest != pin.sha256) {
        return Err(fail(
            "checksum",
            format!("--sha256 differs from the pinned digest for Obscura {VERSION}"),
            "Remove --sha256 or check the digest you were given",
        ));
    }
    Ok(pin)
}

/// A relative member path that stays inside the destination.
fn is_contained(path: &Path) -> bool {
    path.components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
}

/// Unpack a `.tar.gz` stream of plain files and directories, writing at most
/// `limit` bytes. Links and special files are refused.
fn extract_tar_gz_reader<R: Read>(
    reader: R,
    destination: &Path,
    limit: u64,
) -> Result<u64, Failure> {
    let damaged = |e: std::io::Error| {
        fail(
            "archive",
            e.to_string(),
            "The download is not a valid tar.gz archive",
        )
    };
    let mut budget = limit;
    let mut files = 0;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(reader));
    for entry in tar.entries().map_err(damaged)? {
        let mut entry = entry.map_err(damaged)?;
        let relative = entry.path().map_err(damaged)?.into_owned();
        if !is_contained(&relative) {
            return Err(fail(
                "archive",
                format!("unsafe path in archive: {}", relative.display()),
                "Refusing to extract outside the install directory",
            ));
        }
        let target = destination.join(&relative);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(&target).map_err(io_failure)?;
            continue;
        }
        if !kind.is_file() {
            return Err(fail(
                "archive",
                format!("unsupported entry in archive: {}", relative.display()),
                "Refusing to extract links and special files",
            ));
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io_failure)?;
        }
        let mut output = std::fs::File::create(&target).map_err(io_failure)?;
        copy_within(&mut entry, &mut output, &mut budget)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = entry.header().mode().map_err(damaged)?;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode & 0o755))
                .map_err(io_failure)?;
        }
        files += 1;
    }
    Ok(files)
}

/// Unpack a `.tar.gz` archive from disk via a buffered file reader (zero full-archive RAM buffering).
pub(super) fn extract_tar_gz_file(
    path: &Path,
    destination: &Path,
    limit: u64,
) -> Result<u64, Failure> {
    let file = std::fs::File::open(path).map_err(io_failure)?;
    extract_tar_gz_reader(
        BufReader::with_capacity(STREAM_BUF_BYTES, file),
        destination,
        limit,
    )
}

#[cfg(test)]
pub(super) fn extract_tar_gz(
    archive: &[u8],
    destination: &Path,
    limit: u64,
) -> Result<u64, Failure> {
    extract_tar_gz_reader(archive, destination, limit)
}

/// `obscura --version`, which must succeed before the build is activated.
fn smoke(executable: &Path) -> Result<String, Failure> {
    let unusable = |reason: String| {
        let missing = missing_libraries(executable);
        let libraries = if missing.is_empty() {
            String::new()
        } else {
            format!("; missing libraries: {}", missing.join(", "))
        };
        fail(
            "unusable",
            format!("the unpacked Obscura does not run: {reason}{libraries}"),
            "Nothing was installed. The Linux build needs glibc 2.35 or newer",
        )
    };
    let output = std::process::Command::new(executable)
        .arg("--version")
        .output()
        .map_err(|e| unusable(e.to_string()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(unusable(format!(
            "`--version` {} {}",
            output.status,
            stderr.lines().next().unwrap_or_default()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

struct Placed {
    sha256: String,
    files: u64,
    /// `None` when the build is for another platform and was not run.
    reported_version: Option<String>,
}

/// Verify `archive`, unpack it through a staging directory and move it to
/// `directory`. Every failure removes the staging directory and leaves an
/// existing installation as it was.
#[cfg(test)]
fn place(archive: &[u8], pin: &Pin, root: &Path, directory: &Path) -> Result<Placed, Failure> {
    let sha256 = verify(archive, Some(pin.sha256), Some(pin.size))?;
    let staging = root.join(format!(".rustscrapling-install-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let result = (|| {
        std::fs::create_dir_all(&staging).map_err(io_failure)?;
        let files = if pin.asset.ends_with(".zip") {
            extract(archive, &staging, MAX_EXTRACTED_BYTES)?
        } else {
            extract_tar_gz(archive, &staging, MAX_EXTRACTED_BYTES)?
        };
        let executable = staging.join(executable_name(pin.platform));
        if !executable.is_file() {
            return Err(fail(
                "archive",
                format!("archive does not contain {}", executable_name(pin.platform)),
                "Nothing was installed",
            ));
        }
        let reported_version = if host_platform() == Some(pin.platform) {
            Some(smoke(&executable)?)
        } else {
            None
        };
        if directory.exists() {
            std::fs::remove_dir_all(directory).map_err(io_failure)?;
        }
        std::fs::rename(&staging, directory).map_err(io_failure)?;
        Ok(Placed {
            sha256,
            files,
            reported_version,
        })
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
}

fn side_effects(directory: &Path, root: &Path) -> Value {
    json!({
        "writes": [directory.to_string_lossy(), root.join(OBSCURA_RECORD).to_string_lossy()],
        "temporary": [root.join(".rustscrapling-install-*").to_string_lossy()],
        "network": ["github.com and its release asset host (archive download)"],
        "permissions": "current user only; no root, no system packages, no PATH or registry changes",
        "cleanup_on_failure": "staging directory is removed",
        "uninstall": format!("delete {}", directory.to_string_lossy()),
    })
}

pub(super) fn run(args: InstallArgs) -> Result<(), Failure> {
    let pin = select(&args)?;
    let root = install_root(&args)?;
    let directory = root.join(format!("obscura-{VERSION}-{}", pin.platform));
    let executable = directory.join(executable_name(pin.platform));
    let url = download_url(pin);
    if args.dry_run {
        println!(
            "{}",
            json!({"schema_version":1,"dry_run":true,"product":"obscura","version":VERSION,
                "platform":pin.platform,"url":url,"sha256":pin.sha256,"checksum_source":"pinned",
                "size":pin.size,"directory":directory.to_string_lossy(),
                "executable":executable.to_string_lossy(),
                "side_effects":side_effects(&directory, &root)})
        );
        return Ok(());
    }
    // Only a build for this host is activated; another platform's is unpacked.
    let runs_here = host_platform() == Some(pin.platform);
    if !args.force
        && executable.is_file()
        && read_named_record(&root, OBSCURA_RECORD)
            .is_some_and(|record| record.executable == executable)
    {
        println!(
            "{}",
            json!({"schema_version":1,"status":"already_installed","product":"obscura",
                "version":VERSION,"executable":executable.to_string_lossy(),
                "hint":"Pass --force to reinstall"})
        );
        return Ok(());
    }
    std::fs::create_dir_all(&root).map_err(io_failure)?;
    let archive_path = root.join(format!(
        ".rustscrapling-obscura-archive-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&archive_path);
    eprintln!("Downloading {url}");
    let placed_result = (|| -> Result<Placed, Failure> {
        let (streamed_digest, streamed_size) = runtime()?.block_on(fetch_to_file(
            &url,
            &archive_path,
            Duration::from_secs(900),
            MAX_ARCHIVE_BYTES,
        ))?;
        place_file_verified(
            &archive_path,
            &streamed_digest,
            streamed_size,
            pin.platform,
            pin.asset,
            pin.sha256,
            Some(pin.size),
            &root,
            &directory,
        )
    })();
    let _ = std::fs::remove_file(&archive_path);
    let placed = placed_result?;
    if runs_here {
        write_record(
            &root,
            OBSCURA_RECORD,
            &InstallRecord {
                product: "obscura".into(),
                version: VERSION.into(),
                platform: pin.platform.into(),
                url,
                sha256: placed.sha256.clone(),
                checksum_source: "pinned".into(),
                directory: directory.clone(),
                executable: executable.clone(),
            },
        )?;
    }
    let default_root = browsers_dir().and_then(|dir| std::path::absolute(dir).ok());
    let discovered = runs_here && default_root.as_ref() == Some(&root);
    let hint = if !runs_here {
        Some("Built for another platform: unpacked, not run and not activated")
    } else if !discovered {
        Some("Not the default browsers directory: set RUSTSCRAPLING_BROWSERS_PATH to it, or pass --obscura-path")
    } else {
        None
    };
    println!(
        "{}",
        json!({"schema_version":1,"status": if runs_here { "installed" } else { "unpacked" },
            "product":"obscura","version":VERSION,"platform":pin.platform,
            "sha256":placed.sha256,"checksum_source":"pinned","files":placed.files,
            "executable":executable.to_string_lossy(),
            "reported_version":placed.reported_version,
            "discovered_by_default":discovered,"hint":hint,
            "side_effects":side_effects(&directory, &root)})
    );
    Ok(())
}

/// Policy controlling on-demand Obscura auto-installation (Issue #379).
#[derive(Clone, Debug, Default)]
pub(crate) struct AutoInstallPolicy {
    pub no_input_flag: bool,
    pub ci_env: Option<String>,
    pub no_auto_install_env: Option<String>,
    pub auto_install_env: Option<String>,
}

impl AutoInstallPolicy {
    pub(crate) fn from_env(no_input_flag: bool) -> Self {
        Self {
            no_input_flag,
            ci_env: std::env::var("CI").ok(),
            no_auto_install_env: std::env::var("RUSTSCRAPLING_NO_AUTO_INSTALL").ok(),
            auto_install_env: std::env::var("RUSTSCRAPLING_AUTO_INSTALL").ok(),
        }
    }

    pub(crate) fn is_allowed(&self) -> bool {
        if self.no_input_flag {
            return false;
        }
        if self
            .ci_env
            .as_deref()
            .is_some_and(super::auto_update::is_truthy)
        {
            return false;
        }
        if self
            .no_auto_install_env
            .as_deref()
            .is_some_and(super::auto_update::is_truthy)
        {
            return false;
        }
        if self
            .auto_install_env
            .as_deref()
            .is_some_and(super::auto_update::is_falsy)
        {
            return false;
        }
        true
    }
}

/// Configuration for on-demand Obscura auto-installation (injectable for tests).
#[derive(Clone, Debug)]
pub(crate) struct ObscuraAutoInstallConfig {
    pub browsers_dir: std::path::PathBuf,
    pub mirror_base_url: Option<String>,
    /// Optional `SHA256SUMS` URL override for mirror/test releases.
    /// When `None`, the compile-time pinned SHA-256 and byte size in `PINS` are enforced.
    pub sums_url: Option<String>,
    pub policy: AutoInstallPolicy,
    pub platform: Option<String>,
}

fn parse_obscura_sha256sums(text: &str, asset: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let digest = parts.next()?;
        let raw_name = parts.next()?;
        let name = raw_name.strip_prefix('*').unwrap_or(raw_name);
        if name != asset {
            continue;
        }
        let digest_lower = digest.to_ascii_lowercase();
        if digest_lower.len() == 64 && digest_lower.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(digest_lower);
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn place_file_verified(
    archive_path: &Path,
    actual_sha256: &str,
    actual_size: u64,
    platform: &str,
    asset: &str,
    expected_sha256: &str,
    expected_size: Option<u64>,
    root: &Path,
    directory: &Path,
) -> Result<Placed, Failure> {
    let sha256 = verify_digest_and_size(
        actual_sha256,
        actual_size,
        Some(expected_sha256),
        expected_size,
    )?;
    let staging = root.join(format!(".rustscrapling-install-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let result = (|| {
        std::fs::create_dir_all(&staging).map_err(io_failure)?;
        let files = if asset.ends_with(".zip") {
            extract_file(archive_path, &staging, MAX_EXTRACTED_BYTES)?
        } else {
            extract_tar_gz_file(archive_path, &staging, MAX_EXTRACTED_BYTES)?
        };
        let executable = staging.join(executable_name(platform));
        if !executable.is_file() {
            return Err(fail(
                "archive",
                format!("archive does not contain {}", executable_name(platform)),
                "Nothing was installed",
            ));
        }
        let reported_version = if host_platform() == Some(platform) {
            Some(smoke(&executable)?)
        } else {
            None
        };
        if directory.exists() {
            std::fs::remove_dir_all(directory).map_err(io_failure)?;
        }
        std::fs::rename(&staging, directory).map_err(io_failure)?;
        Ok(Placed {
            sha256,
            files,
            reported_version,
        })
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
}

/// Automatically install Obscura on demand when allowed by `config.policy`.
/// Never touches Chrome for Testing (which remains explicit).
pub(crate) async fn auto_install_obscura_with_config(
    config: &ObscuraAutoInstallConfig,
) -> Result<std::path::PathBuf, Failure> {
    if !config.policy.is_allowed() {
        return Err(fail(
            "browser_unavailable",
            "Obscura is not installed and automatic installation is disabled (--no-input, CI, or RUSTSCRAPLING_NO_AUTO_INSTALL)",
            "Run `rustscrapling install obscura` or pass --obscura-path, --chrome-path, or --cdp-url",
        ));
    }
    let platform = match config.platform.as_deref() {
        Some(p) => p,
        None => host_platform().ok_or_else(|| {
            fail(
                "unsupported",
                format!(
                    "Obscura {VERSION} has no build for {}/{}",
                    std::env::consts::OS,
                    std::env::consts::ARCH
                ),
                "Install Chrome (`rustscrapling install chrome`) or set RUSTSCRAPLING_OBSCURA_PATH",
            )
        })?,
    };
    let pin = PINS
        .iter()
        .find(|p| p.platform == platform)
        .ok_or_else(|| {
            fail(
                "unsupported",
                format!("unknown Obscura platform {platform}"),
                "Use linux64, linux-arm64, mac-x64, mac-arm64 or win64",
            )
        })?;

    let root = std::path::absolute(&config.browsers_dir).map_err(io_failure)?;
    let directory = root.join(format!("obscura-{VERSION}-{}", pin.platform));
    let executable = directory.join(executable_name(pin.platform));

    if executable.is_file()
        && read_named_record(&root, OBSCURA_RECORD)
            .is_some_and(|record| record.executable == executable)
    {
        return Ok(executable);
    }

    let base = config
        .mirror_base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty())
        .unwrap_or(RELEASES);
    let url = format!("{base}/v{VERSION}/{}", pin.asset);

    let (expected_sha256, expected_size, checksum_source) = if let Some(sums_url) = &config.sums_url
    {
        let sums_bytes = fetch(sums_url, Duration::from_secs(30), 1024 * 1024).await?;
        let sums_text = String::from_utf8(sums_bytes).map_err(|_| {
            fail(
                "parse",
                "Obscura SHA256SUMS is not valid UTF-8",
                "Check the Obscura release mirror",
            )
        })?;
        let digest = parse_obscura_sha256sums(&sums_text, pin.asset).ok_or_else(|| {
            fail(
                "not_found",
                format!("Obscura SHA256SUMS has no entry for {}", pin.asset),
                "Check the Obscura release mirror",
            )
        })?;
        (digest, None, "sha256sums")
    } else {
        (pin.sha256.to_owned(), Some(pin.size), "pinned")
    };

    std::fs::create_dir_all(&root).map_err(io_failure)?;
    static ARCHIVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = ARCHIVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let archive_path = root.join(format!(
        ".rustscrapling-obscura-auto-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&archive_path);
    eprintln!("Obscura not found; auto-installing Obscura v{VERSION} from {url}");
    let placed_result = async {
        let (streamed_digest, streamed_size) = fetch_to_file(
            &url,
            &archive_path,
            Duration::from_secs(900),
            MAX_ARCHIVE_BYTES,
        )
        .await?;
        place_file_verified(
            &archive_path,
            &streamed_digest,
            streamed_size,
            pin.platform,
            pin.asset,
            &expected_sha256,
            expected_size,
            &root,
            &directory,
        )
    }
    .await;
    let _ = std::fs::remove_file(&archive_path);
    let placed = placed_result?;

    write_record(
        &root,
        OBSCURA_RECORD,
        &InstallRecord {
            product: "obscura".into(),
            version: VERSION.into(),
            platform: pin.platform.into(),
            url,
            sha256: placed.sha256,
            checksum_source: checksum_source.into(),
            directory,
            executable: executable.clone(),
        },
    )?;
    eprintln!("Installed Obscura v{VERSION} to {}", executable.display());
    Ok(executable)
}

/// Production entry point for on-demand Obscura auto-installation.
pub(super) async fn auto_install_obscura(no_input: bool) -> Result<std::path::PathBuf, Failure> {
    let browsers_root = browsers_dir().ok_or_else(|| {
        fail(
            "invalid_arguments",
            "cannot determine the per-user browsers directory",
            "Set RUSTSCRAPLING_BROWSERS_PATH or run `rustscrapling install obscura --dir <DIR>`",
        )
    })?;
    let mirror = std::env::var("RUSTSCRAPLING_OBSCURA_MIRROR")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let config = ObscuraAutoInstallConfig {
        browsers_dir: browsers_root,
        mirror_base_url: mirror,
        sums_url: None,
        policy: AutoInstallPolicy::from_env(no_input),
        platform: None,
    };
    auto_install_obscura_with_config(&config).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::path::PathBuf;

    fn tar_gz(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        build(&mut builder);
        let tar = builder.into_inner().unwrap();
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&tar).unwrap();
        gzip.finish().unwrap()
    }

    fn header(kind: tar::EntryType, size: usize) -> tar::Header {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(size as u64);
        header.set_mode(0o755);
        header
    }

    fn files(entries: &[(&str, &[u8])]) -> Vec<u8> {
        tar_gz(|builder| {
            for (name, data) in entries {
                let mut header = header(tar::EntryType::Regular, data.len());
                builder.append_data(&mut header, name, *data).unwrap();
            }
        })
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rs-obscura-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A pin that matches `archive`, so `place` can be driven without the
    /// real release.
    fn pin_for(archive: &[u8], platform: &'static str, asset: &'static str) -> Pin {
        let digest: String = Sha256::digest(archive)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Pin {
            platform,
            asset,
            sha256: Box::leak(digest.into_boxed_str()),
            size: archive.len() as u64,
        }
    }

    #[test]
    fn every_platform_pins_one_release_archive() {
        for pin in PINS {
            assert_eq!(pin.sha256.len(), 64, "{}", pin.asset);
            assert!(pin.sha256.bytes().all(|b| b.is_ascii_hexdigit()));
            assert!(pin.size > 0 && pin.size < MAX_ARCHIVE_BYTES as u64);
            assert_eq!(pin.asset.ends_with(".zip"), pin.platform == "win64");
        }
        let platforms: std::collections::BTreeSet<_> =
            PINS.iter().map(|pin| pin.platform).collect();
        assert_eq!(platforms.len(), PINS.len());
    }

    #[test]
    fn tar_extraction_rejects_traversal_links_and_oversize() {
        let dir = scratch("tar");
        let inside = dir.join("inside");
        std::fs::create_dir_all(&inside).unwrap();

        let ok = files(&[("obscura", b"1234"), ("obscura-worker", b"5678")]);
        assert_eq!(extract_tar_gz(&ok, &inside, 8).ok(), Some(2));
        assert_eq!(
            extract_tar_gz(&ok, &inside, 7).err().map(|e| e.kind),
            Some("archive")
        );

        // `Builder` refuses `..`, so the name is written into the header.
        let traversal = tar_gz(|builder| {
            let mut header = header(tar::EntryType::Regular, 1);
            header.as_old_mut().name[..9].copy_from_slice(b"../escape");
            header.set_cksum();
            builder.append(&header, &b"x"[..]).unwrap();
        });
        let error = extract_tar_gz(&traversal, &inside, 64).err().unwrap();
        assert_eq!(error.kind, "archive");
        assert!(error.message.contains("unsafe path"), "{}", error.message);
        assert!(!dir.join("escape").exists());

        let link = tar_gz(|builder| {
            let mut header = header(tar::EntryType::Symlink, 0);
            builder
                .append_link(&mut header, "link", "/etc/passwd")
                .unwrap();
        });
        assert_eq!(
            extract_tar_gz(&link, &inside, 64).err().map(|e| e.kind),
            Some("archive")
        );
        assert!(std::fs::symlink_metadata(inside.join("link")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_checksum_mismatch_places_nothing() {
        let root = scratch("mismatch");
        let archive = files(&[("obscura", b"x")]);
        let mut pin = pin_for(&archive, "linux64", "obscura.tar.gz");
        pin.sha256 = PINS[0].sha256;
        let error = place(&archive, &pin, &root, &root.join("obscura"))
            .err()
            .unwrap();
        assert_eq!(error.kind, "checksum");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_zip_without_the_executable_places_nothing() {
        let root = scratch("zip");
        let mut buffer = std::io::Cursor::new(Vec::new());
        let mut zip = zip::ZipWriter::new(&mut buffer);
        zip.start_file("readme.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"no browser here").unwrap();
        zip.finish().unwrap();
        let archive = buffer.into_inner();
        let pin = pin_for(&archive, "win64", "obscura.zip");
        let error = place(&archive, &pin, &root, &root.join("obscura"))
            .err()
            .unwrap();
        assert_eq!(error.kind, "archive");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// One test, so no other thread forks while a script is being written.
    #[cfg(unix)]
    #[test]
    fn only_a_build_that_runs_replaces_the_installation() {
        let host = host_platform().expect("a supported test host");
        let root = scratch("smoke");
        let directory = root.join("obscura");

        let good = files(&[("obscura", b"#!/bin/sh\necho 'obscura 9.9.9'\n")]);
        let placed = place(
            &good,
            &pin_for(&good, host, "obscura.tar.gz"),
            &root,
            &directory,
        )
        .unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(placed.files, 1);
        assert_eq!(placed.reported_version.as_deref(), Some("obscura 9.9.9"));

        let broken = files(&[("obscura", b"#!/bin/sh\necho broken >&2\nexit 3\n")]);
        let error = place(
            &broken,
            &pin_for(&broken, host, "obscura.tar.gz"),
            &root,
            &directory,
        )
        .err()
        .unwrap();
        assert_eq!(error.kind, "unusable");
        assert!(error.message.contains("broken"), "{}", error.message);
        let kept = std::fs::read_to_string(directory.join("obscura")).unwrap();
        assert!(kept.contains("9.9.9"), "the working build is kept");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 1, "no staging");
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn spawn_mock_obscura_server(
        routes: std::collections::HashMap<String, Vec<u8>>,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_bg = std::sync::Arc::clone(&hits);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                if let Some(body) = routes.get(path) {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    let _ = stream.write_all(body).await;
                } else {
                    let _ = stream
                        .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                }
            }
        });
        (format!("http://{addr}"), hits, handle)
    }

    /// Criterion 1: Auto-install Obscura when missing succeeds (mock release + SHA256SUMS).
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_install_obscura_when_missing_succeeds_with_mock_release_and_sha256sums() {
        let host = host_platform().expect("supported test host");
        let pin = PINS.iter().find(|p| p.platform == host).unwrap();
        let root = scratch("auto-install-ok");

        let archive = files(&[("obscura", b"#!/bin/sh\necho 'obscura 0.2.8'\n")]);
        let digest: String = Sha256::digest(&archive)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let sums = format!("{digest}  {}\n", pin.asset);

        let mut routes = std::collections::HashMap::new();
        routes.insert(format!("/v{VERSION}/SHA256SUMS"), sums.into_bytes());
        routes.insert(format!("/v{VERSION}/{}", pin.asset), archive);
        let (base_url, hits, server) = spawn_mock_obscura_server(routes).await;

        let config = ObscuraAutoInstallConfig {
            browsers_dir: root.clone(),
            mirror_base_url: Some(base_url.clone()),
            sums_url: Some(format!("{base_url}/v{VERSION}/SHA256SUMS")),
            policy: AutoInstallPolicy::default(),
            platform: Some(host.to_owned()),
        };

        let installed_exe = auto_install_obscura_with_config(&config)
            .await
            .unwrap_or_else(|e| panic!("auto-install failed: {}", e.message));
        assert!(installed_exe.is_file());
        assert_eq!(smoke(&installed_exe).unwrap(), "obscura 0.2.8");
        let record = read_named_record(&root, OBSCURA_RECORD).expect("obscura.json written");
        assert_eq!(record.executable, installed_exe);
        assert_eq!(record.sha256, digest);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }

    /// Criterion 2: `--no-input` / CI / opt-out refuses auto-install and returns typed error
    /// with 0 network requests.
    #[cfg(unix)]
    #[tokio::test]
    async fn auto_install_obscura_refused_under_no_input_and_ci_with_typed_error() {
        let host = host_platform().expect("supported test host");
        let root = scratch("auto-install-refused");
        let (base_url, hits, server) =
            spawn_mock_obscura_server(std::collections::HashMap::new()).await;

        let disallowed_policies = [
            AutoInstallPolicy {
                no_input_flag: true,
                ..Default::default()
            },
            AutoInstallPolicy {
                ci_env: Some("true".to_owned()),
                ..Default::default()
            },
            AutoInstallPolicy {
                ci_env: Some("1".to_owned()),
                ..Default::default()
            },
            AutoInstallPolicy {
                no_auto_install_env: Some("1".to_owned()),
                ..Default::default()
            },
            AutoInstallPolicy {
                auto_install_env: Some("0".to_owned()),
                ..Default::default()
            },
        ];

        for policy in disallowed_policies {
            let config = ObscuraAutoInstallConfig {
                browsers_dir: root.clone(),
                mirror_base_url: Some(base_url.clone()),
                sums_url: Some(format!("{base_url}/v{VERSION}/SHA256SUMS")),
                policy,
                platform: Some(host.to_owned()),
            };
            let err = auto_install_obscura_with_config(&config)
                .await
                .expect_err("disallowed policy must refuse auto-install");
            assert_eq!(err.kind, "browser_unavailable");
            assert!(
                err.hint.contains("rustscrapling install obscura"),
                "{}",
                err.hint
            );
        }

        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "refused auto-install must make 0 network requests"
        );
        assert!(read_named_record(&root, OBSCURA_RECORD).is_none());

        server.abort();
        let _ = std::fs::remove_dir_all(root);
    }
}
