//! Regression tests for grouped, task-oriented `--help` UX (#238).

use std::process::Command;

#[test]
fn root_help_is_grouped_task_oriented_and_free_of_internal_spec_refs() {
    let bin = env!("CARGO_BIN_EXE_rustscrapling");
    for args in [&["--help"][..], &["-h"][..], &[][..]] {
        let out = Command::new(bin)
            .args(args)
            .output()
            .expect("spawn rustscrapling");
        assert!(
            out.status.success(),
            "args={args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);

        for heading in [
            "Usage:",
            "Start here:",
            "Fetch (recommended default: auto):",
            "Extract & Select",
            "Crawl & Research:",
            "Auth, Daemon & Sessions:",
            "AI & Integration:",
            "Setup & Diagnostics:",
            "AI agent defaults:",
        ] {
            assert!(
                stdout.contains(heading),
                "missing heading {heading:?} for args={args:?}:\n{stdout}"
            );
        }

        // Every subcommand must be discoverable in the grouped root help.
        for cmd in [
            "auto",
            "get",
            "fetch",
            "stealth",
            "post",
            "put",
            "delete",
            "md",
            "extract",
            "scrape",
            "select",
            "similar",
            "relocate",
            "selector-gen",
            "research",
            "crawl",
            "replay",
            "auth",
            "daemon",
            "session",
            "network",
            "learning",
            "mcp",
            "skills",
            "shell",
            "plugin",
            "vault",
            "install",
            "doctor",
            "help",
        ] {
            assert!(
                stdout.contains(&format!("  {cmd}")),
                "missing subcommand {cmd:?} in root help"
            );
        }

        // Internal spec section markers and stale dev notes must not appear in root help.
        assert!(!stdout.contains('§'), "root help must not contain § refs");
        assert!(
            !stdout.contains("stage 3"),
            "root help must not contain stale stage 3 note"
        );
        assert!(
            !stdout.contains("#122"),
            "root help must not contain internal issue refs"
        );
    }

    // Spot-check subcommand --help no longer prints internal § or stale stage 3 notes.
    for sub in [
        "skills", "scrape", "learning", "vault", "plugin", "select", "auth",
    ] {
        let out = Command::new(bin)
            .args([sub, "--help"])
            .output()
            .expect("spawn subcommand help");
        assert!(out.status.success(), "sub={sub}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains('§'),
            "{sub} --help leaked § ref:\n{stdout}"
        );
        assert!(
            !stdout.contains("stage 3"),
            "{sub} --help leaked stale stage 3 note:\n{stdout}"
        );
    }
}
