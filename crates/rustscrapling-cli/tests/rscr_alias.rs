//! Regression tests for the official short CLI alias `rscr` (#239).

use std::path::Path;
use std::process::Command;

fn run_bin(bin: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(bin)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn {}: {e}", bin.display()));
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn rscr_binary_matches_rustscrapling_across_core_invocations() {
    let canonical = Path::new(env!("CARGO_BIN_EXE_rustscrapling"));
    let alias = Path::new(env!("CARGO_BIN_EXE_rscr"));

    let dir = std::env::temp_dir().join(format!("rscr-alias-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let html_path = dir.join("sample.html");
    std::fs::write(
        &html_path,
        "<!doctype html><html><body><main><article><h1>Alias Check</h1><p>Identical output verified.</p></article></main></body></html>",
    )
    .unwrap();
    let html = html_path.to_str().unwrap();

    let cases: &[&[&str]] = &[
        &["--version"],
        &["--help"],
        &[],
        &["no-such-command"],
        &["md", html, "--format", "json"],
        &["md", html, "--format", "md"],
        &["select", html, "--css", "h1::text", "--format", "text"],
        &["skills", "get"],
    ];

    let normalize_usage = |s: &str| s.replace("Usage: rscr ", "Usage: rustscrapling ");

    for args in cases {
        let a = run_bin(canonical, args);
        let b = run_bin(alias, args);
        assert_eq!(a.0, b.0, "exit code mismatch for args={args:?}");
        assert_eq!(
            normalize_usage(&a.1),
            normalize_usage(&b.1),
            "stdout mismatch for args={args:?}"
        );
        assert_eq!(
            normalize_usage(&a.2),
            normalize_usage(&b.2),
            "stderr mismatch for args={args:?}"
        );
    }

    #[cfg(unix)]
    {
        let symlink = dir.join("rscr");
        let _ = std::fs::remove_file(&symlink);
        std::os::unix::fs::symlink(canonical, &symlink).unwrap();
        for args in [
            &["--version"][..],
            &["--help"][..],
            &["md", html, "--format", "md"][..],
        ] {
            let bin_out = run_bin(alias, args);
            let sym_out = run_bin(&symlink, args);
            assert_eq!(
                bin_out, sym_out,
                "alias binary vs symlink mismatch for args={args:?}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn install_sh_has_valid_syntax_and_creates_rscr_symlink() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir.parent().unwrap().parent().unwrap();
    let install_sh = repo_root.join("scripts/install.sh");

    let syntax = Command::new("sh")
        .arg("-n")
        .arg(&install_sh)
        .output()
        .expect("run sh -n");
    assert!(
        syntax.status.success(),
        "install.sh syntax error: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    let script_body = std::fs::read_to_string(&install_sh).unwrap();
    assert!(
        script_body.contains("ln -s rustscrapling \"$directory/.rscr.new\""),
        "install.sh must install atomic rscr -> rustscrapling symlink"
    );
    assert!(
        script_body.contains("[ -e \"$directory/rscr\" ] && [ ! -L \"$directory/rscr\" ]"),
        "install.sh must avoid clobbering an existing non-symlink rscr file"
    );

    let install_ps1 = std::fs::read_to_string(repo_root.join("scripts/install.ps1")).unwrap();
    assert!(
        install_ps1.contains("rscr.exe"),
        "install.ps1 must install rscr.exe alias"
    );
}
