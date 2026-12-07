//! Official short CLI alias `rscr` for `rustscrapling` (#239).
//!
//! Dispatches directly to the sibling `rustscrapling` binary (falling back to
//! `PATH` lookup) using `exec` on Unix so PID, signals, TTY, stdio (including
//! `mcp`), and exit codes match `rustscrapling` identically without doubling
//! binary size or compile time.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const CANONICAL_BIN: &str = if cfg!(windows) {
    "rustscrapling.exe"
} else {
    "rustscrapling"
};

fn resolve_target() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(CANONICAL_BIN);
            if sibling.is_file() && sibling != exe {
                return sibling;
            }
        }
    }
    PathBuf::from(CANONICAL_BIN)
}

fn main() -> ExitCode {
    let target = resolve_target();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new(&target);
        if let Some(arg0) = std::env::args_os().next() {
            cmd.arg0(arg0);
        }
        let err = cmd.args(&args).exec();
        let payload = serde_json::json!({
            "schema_version": 1,
            "error": {
                "kind": "io",
                "message": format!("rscr could not exec {}: {err}", target.display()),
                "hint": "Ensure `rustscrapling` is installed alongside `rscr` or on PATH",
            }
        });
        eprintln!("{payload}");
        ExitCode::from(127)
    }

    #[cfg(not(unix))]
    {
        match Command::new(&target).args(&args).status() {
            Ok(status) => match status.code() {
                Some(code) => ExitCode::from((code & 0xff) as u8),
                None => ExitCode::FAILURE,
            },
            Err(err) => {
                let payload = serde_json::json!({
                    "schema_version": 1,
                    "error": {
                        "kind": "io",
                        "message": format!("rscr could not run {}: {err}", target.display()),
                        "hint": "Ensure `rustscrapling` is installed alongside `rscr` or on PATH",
                    }
                });
                eprintln!("{payload}");
                ExitCode::from(127)
            }
        }
    }
}
