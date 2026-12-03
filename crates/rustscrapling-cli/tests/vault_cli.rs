//! `rustscrapling vault`: secrets travel through standard input or files,
//! never through argv, and land encrypted in an owner-only file.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

const SECRET: &str = "sk-live-cli-secret-4242";

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-vault-cli-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn vault(args: &[&str], stdin: &str, passphrase: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rustscrapling"));
    cmd.arg("vault")
        .args(args)
        .env_remove("RUSTSCRAPLING_VAULT_PASSPHRASE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(passphrase) = passphrase {
        cmd.env("RUSTSCRAPLING_VAULT_PASSPHRASE", passphrase);
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn a_secret_from_stdin_is_stored_encrypted_and_listed_by_name_only() {
    let dir = scratch("stdin");
    let path = dir.join("vault.json");
    let path = path.to_str().unwrap();
    let set = vault(
        &[
            "set",
            "--vault",
            path,
            "--scope",
            "api.example",
            "--key-id",
            "token",
        ],
        &format!("{SECRET}\n"),
        Some("cli-passphrase"),
    );
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    assert!(!String::from_utf8_lossy(&set.stdout).contains(SECRET));
    assert!(!std::fs::read_to_string(path).unwrap().contains(SECRET));

    let list = vault(&["list", "--vault", path], "", None);
    assert!(list.status.success());
    let listed = String::from_utf8_lossy(&list.stdout);
    assert!(
        listed.contains("api.example") && listed.contains("token"),
        "{listed}"
    );
    assert!(!listed.contains(SECRET));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn secrets_on_the_command_line_are_not_accepted() {
    let dir = scratch("argv");
    let path = dir.join("vault.json");
    let path = path.to_str().unwrap();
    for flag in ["--value", "--passphrase"] {
        let out = vault(
            &[
                "set", "--vault", path, "--scope", "s", "--key-id", "k", flag, SECRET,
            ],
            "",
            Some("cli-passphrase"),
        );
        assert!(!out.status.success(), "{flag} was accepted");
    }
    let missing = vault(
        &["set", "--vault", path, "--scope", "s", "--key-id", "k"],
        SECRET,
        None,
    );
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("RUSTSCRAPLING_VAULT_PASSPHRASE"));
    assert!(!std::path::Path::new(path).exists());
    let _ = std::fs::remove_dir_all(&dir);
}
