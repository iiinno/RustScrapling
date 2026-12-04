//! `rustscrapling install obscura`: unpack the pinned Obscura release into the
//! per-user browsers directory and record it, so that fetches find it without
//! `--obscura-path` or `RUSTSCRAPLING_OBSCURA_PATH`.
//!
//! Only the release pinned below is installed, and only after its size and
//! SHA-256 match. On the platform it is built for, the unpacked binary must
//! also answer `--version`; otherwise nothing is installed.

use std::path::{Component, Path};
use std::time::Duration;

use rustscrapling_browser::installed::{
    browsers_dir, read_named_record, InstallRecord, OBSCURA_RECORD,
};
use serde_json::{json, Value};

use super::{
    copy_within, extract, fail, fetch, install_root, io_failure, missing_libraries, runtime,
    user_digest, verify, write_record, Failure, InstallArgs, MAX_ARCHIVE_BYTES,
    MAX_EXTRACTED_BYTES,
};

const VERSION: &str = "0.2.7";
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
        sha256: "1d6514beacef9fe75671f4bf7a66d3a7bceef9bde39f8156d1ca4a701eb1e216",
        size: 75_424_462,
    },
    Pin {
        platform: "linux-arm64",
        asset: "obscura-aarch64-linux-stealth.tar.gz",
        sha256: "f51167d7ae98be6c6327d3e7e015e74430e190ea6846589e3c131e10641a52b7",
        size: 73_185_137,
    },
    Pin {
        platform: "mac-x64",
        asset: "obscura-x86_64-macos-stealth.tar.gz",
        sha256: "62bd094388a1f97480fd06be349299e721a3488c216c86a2fce9367310594ec3",
        size: 73_143_771,
    },
    Pin {
        platform: "mac-arm64",
        asset: "obscura-aarch64-macos-stealth.tar.gz",
        sha256: "3b05ebcd4755a325be224992fad6a038d86f7e5ab483e4c781f14de06cab973f",
        size: 70_695_537,
    },
    Pin {
        platform: "win64",
        asset: "obscura-x86_64-windows-stealth.zip",
        sha256: "ffae5e71cfca0108709b57ad83ce7d6b588eff6a15a43093b0cf867dbd18c867",
        size: 77_011_421,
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

/// Unpack a `.tar.gz` of plain files and directories, writing at most `limit`
/// bytes. Links and special files are refused.
fn extract_tar_gz(archive: &[u8], destination: &Path, limit: u64) -> Result<u64, Failure> {
    let damaged = |e: std::io::Error| {
        fail(
            "archive",
            e.to_string(),
            "The download is not a valid tar.gz archive",
        )
    };
    let mut budget = limit;
    let mut files = 0;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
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
    eprintln!("Downloading {url}");
    let archive = runtime()?.block_on(fetch(&url, Duration::from_secs(900), MAX_ARCHIVE_BYTES))?;
    let placed = place(&archive, pin, &root, &directory)?;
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
}
