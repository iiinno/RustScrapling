//! AI-Ergonomics CLI entry helpers (#244):
//! - URL direct shorthand (`rscr https://example.com` -> `auto https://example.com`)
//! - High-frequency flag shorthands (`--md` -> `--format md`, `-o` -> `--out`)
//! - Machine-readable self-description (`--help-json` and `<subcommand> --help-json`)
//! - Compact / full bundled `SKILL.md` rendering (`skills get [--compact]`)

use std::ffi::OsString;

use serde_json::{json, Value};

const FORMAT_COMMANDS: &[&str] = &[
    "auto",
    "get",
    "fetch",
    "stealth",
    "post",
    "put",
    "delete",
    "md",
    "select",
    "similar",
    "relocate",
    "selector-gen",
    "research",
    "brain",
    "verify",
    "dossier",
    "replay",
    "media",
    "social",
    "official",
    "adapter",
];

const UPSTREAM_PASSTHROUGH_COMMANDS: &[&str] = &["extract", "shell"];

fn looks_like_http_url(arg: &str) -> bool {
    arg.starts_with("http://") || arg.starts_with("https://")
}

/// Normalize AI/human ergonomic shorthands before `clap` parses arguments.
///
/// - Leading `http://` or `https://` argument defaults to `auto <URL>`.
/// - `--md` expands to `--format md` on commands supporting `--format`
///   (returning an error if combined with an explicit `--format`).
/// - `-o` / `-o=<PATH>` expands to `--out` / `--out=<PATH>` outside upstream
///   passthrough groups (`extract`, `shell`).
/// - Arguments after `--` are never rewritten.
pub fn preprocess_args(raw: Vec<OsString>) -> Result<Vec<OsString>, String> {
    if raw.len() <= 1 {
        return Ok(raw);
    }

    let mut staged = Vec::with_capacity(raw.len() + 2);
    staged.push(raw[0].clone());

    let inserted_auto = raw[1].to_str().is_some_and(looks_like_http_url);
    if inserted_auto {
        staged.push(OsString::from("auto"));
    }
    staged.extend_from_slice(&raw[1..]);

    let subcmd = staged.get(1).and_then(|s| s.to_str()).unwrap_or("");
    if UPSTREAM_PASSTHROUGH_COMMANDS.contains(&subcmd) {
        return Ok(staged);
    }

    let supports_format_shorthand = FORMAT_COMMANDS.contains(&subcmd);
    let mut has_explicit_format = false;
    let mut shorthand_flags: Vec<&'static str> = Vec::new();
    for arg in staged.iter().skip(2) {
        let Some(s) = arg.to_str() else { continue };
        if s == "--" {
            break;
        }
        if s == "--format" || s.starts_with("--format=") {
            has_explicit_format = true;
        } else if let Some(flag) = match s {
            "--md" => Some("--md"),
            "--csv" => Some("--csv"),
            "--json" => Some("--json"),
            _ => None,
        } {
            if !shorthand_flags.contains(&flag) {
                shorthand_flags.push(flag);
            }
        }
    }
    if supports_format_shorthand {
        if shorthand_flags.len() > 1 {
            return Err(format!(
                "{} cannot be combined with {}",
                shorthand_flags[0], shorthand_flags[1]
            ));
        }
        if let Some(&flag) = shorthand_flags.first() {
            if has_explicit_format {
                return Err(format!("{flag} cannot be combined with --format"));
            }
        }
    }

    let mut out = Vec::with_capacity(staged.len() + 2);
    out.push(staged[0].clone());
    out.push(staged[1].clone());

    let mut after_double_dash = false;
    for arg in staged.into_iter().skip(2) {
        if after_double_dash {
            out.push(arg);
            continue;
        }
        let Some(s) = arg.to_str() else {
            out.push(arg);
            continue;
        };
        if s == "--" {
            after_double_dash = true;
            out.push(arg);
            continue;
        }
        if supports_format_shorthand && s == "--md" {
            out.push(OsString::from("--format"));
            out.push(OsString::from("md"));
            continue;
        }
        if supports_format_shorthand && s == "--csv" {
            out.push(OsString::from("--format"));
            out.push(OsString::from("csv"));
            continue;
        }
        if supports_format_shorthand && s == "--json" {
            out.push(OsString::from("--format"));
            out.push(OsString::from("json"));
            continue;
        }
        if s == "-o" {
            out.push(OsString::from("--out"));
            continue;
        }
        if let Some(val) = s.strip_prefix("-o=") {
            out.push(OsString::from(format!("--out={val}")));
            continue;
        }
        out.push(arg);
    }
    Ok(out)
}

fn command_group(name: &str) -> &'static str {
    match name {
        "auto" | "get" | "fetch" | "stealth" | "post" | "put" | "delete" => "fetch",
        "md" | "extract" | "scrape" | "select" | "similar" | "relocate" | "selector-gen"
        | "media" => "extract",
        "research" | "brain" | "verify" | "map" | "dossier" | "ledger" | "crawl" | "replay"
        | "social" | "official" => "crawl_and_research",
        "auth" | "daemon" | "session" | "network" | "learning" => "auth_daemon_sessions",
        "mcp" | "skills" | "shell" | "plugin" | "vault" | "adapter" | "app" => "ai_and_integration",
        "install" | "doctor" | "persona" | "help" => "setup",
        _ => "other",
    }
}

fn serialize_arg(arg: &clap::Arg) -> Value {
    let defaults: Vec<String> = arg
        .get_default_values()
        .iter()
        .map(|v| v.to_string_lossy().into_owned())
        .collect();
    let possible: Vec<String> = arg
        .get_possible_values()
        .into_iter()
        .map(|v| v.get_name().to_owned())
        .collect();
    json!({
        "id": arg.get_id().as_str(),
        "positional": arg.is_positional(),
        "long": arg.get_long(),
        "short": arg.get_short().map(|c| c.to_string()),
        "required": arg.is_required_set(),
        "defaults": defaults,
        "possible_values": possible,
        "help": arg.get_help().map(|h| h.to_string()),
    })
}

fn serialize_command(cmd: &clap::Command) -> Value {
    let args: Vec<Value> = cmd
        .get_arguments()
        .filter(|a| a.get_id().as_str() != "help" && a.get_id().as_str() != "version")
        .map(serialize_arg)
        .collect();
    let subcommands: Vec<String> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help")
        .map(|s| s.get_name().to_owned())
        .collect();
    json!({
        "name": cmd.get_name(),
        "group": command_group(cmd.get_name()),
        "about": cmd.get_about().map(|a| a.to_string()),
        "subcommands": subcommands,
        "args": args,
    })
}

fn error_kinds_catalog() -> Value {
    crate::error_meta::error_kinds_catalog()
}

/// Build the machine-readable CLI schema JSON (`schema_version: 1`).
pub fn build_help_json(root: &clap::Command) -> Value {
    let commands: Vec<Value> = root
        .get_subcommands()
        .filter(|s| s.get_name() != "help")
        .map(serialize_command)
        .collect();
    json!({
        "schema_version": 1,
        "name": root.get_name(),
        "aliases": ["rscr"],
        "version": env!("CARGO_PKG_VERSION"),
        "default_command": "auto",
        "url_shorthand": {
            "enabled": true,
            "example": "rscr https://example.com --md",
            "expands_to": "rscr auto https://example.com --format md"
        },
        "shorthands": {
            "--md": "--format md",
            "-o": "--out"
        },
        "output_formats": ["json", "ndjson", "md", "text", "html"],
        "groups": [
            {"id": "fetch", "label": "Fetch (recommended default: auto)"},
            {"id": "extract", "label": "Extract & Select"},
            {"id": "crawl_and_research", "label": "Crawl & Research"},
            {"id": "auth_daemon_sessions", "label": "Auth, Daemon & Sessions"},
            {"id": "ai_and_integration", "label": "AI & Integration"},
            {"id": "setup", "label": "Setup & Diagnostics"}
        ],
        "commands": commands,
        "exit_codes": crate::error_meta::exit_codes_catalog(),
        "error_kinds": error_kinds_catalog(),
    })
}

/// If invoked as `--help-json` or `<subcommand> --help-json`, print structured
/// schema JSON to stdout and return `true`.
pub fn maybe_print_help_json(raw: &[OsString], root: &clap::Command) -> bool {
    let tail: Vec<Option<&str>> = raw.iter().skip(1).map(|s| s.to_str()).collect();
    match tail.as_slice() {
        [Some("--help-json")] => {
            let payload = build_help_json(root);
            use std::io::Write as _;
            let text =
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            let _ = writeln!(std::io::stdout(), "{text}");
            true
        }
        [Some(sub), Some("--help-json")] => {
            let Some(found) = root.find_subcommand(sub) else {
                return false;
            };
            let payload = json!({
                "schema_version": 1,
                "name": root.get_name(),
                "aliases": ["rscr"],
                "version": env!("CARGO_PKG_VERSION"),
                "shorthands": {
                    "--md": "--format md",
                    "-o": "--out"
                },
                "command": serialize_command(found),
                "exit_codes": crate::error_meta::exit_codes_catalog(),
                "error_kinds": error_kinds_catalog(),
            });
            use std::io::Write as _;
            let text =
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
            let _ = writeln!(std::io::stdout(), "{text}");
            true
        }
        _ => false,
    }
}

/// Render the bundled default `SKILL.md` guide (full or `--compact` low-token form).
#[allow(dead_code)]
pub fn render_skill_md(compact: bool) -> String {
    crate::skills_bundle::render_skill(None, compact)
        .unwrap_or_default()
        .trim_end_matches('\n')
        .to_owned()
}
