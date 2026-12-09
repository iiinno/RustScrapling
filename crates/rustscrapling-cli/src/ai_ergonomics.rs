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
    "replay",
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

    let supports_md = FORMAT_COMMANDS.contains(&subcmd);
    let mut has_explicit_format = false;
    let mut has_md_flag = false;
    for arg in staged.iter().skip(2) {
        let Some(s) = arg.to_str() else { continue };
        if s == "--" {
            break;
        }
        if s == "--format" || s.starts_with("--format=") {
            has_explicit_format = true;
        } else if s == "--md" {
            has_md_flag = true;
        }
    }
    if supports_md && has_md_flag && has_explicit_format {
        return Err("--md cannot be combined with --format".to_owned());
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
        if supports_md && s == "--md" {
            out.push(OsString::from("--format"));
            out.push(OsString::from("md"));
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
        "md" | "extract" | "scrape" | "select" | "similar" | "relocate" | "selector-gen" => {
            "extract"
        }
        "research" | "crawl" | "replay" => "crawl_and_research",
        "auth" | "daemon" | "session" | "network" | "learning" => "auth_daemon_sessions",
        "mcp" | "skills" | "shell" | "plugin" | "vault" => "ai_and_integration",
        "install" | "doctor" | "help" => "setup",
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

/// Render the bundled `SKILL.md` guide (full or `--compact` low-token form).
pub fn render_skill_md(compact: bool) -> String {
    let ver = env!("CARGO_PKG_VERSION");
    if compact {
        return format!(
            "# RustScrapling (`rscr`) v{ver}\n\
Fetch: `rscr auto <URL> --md` (HTTP->browser fallback; avoid `fetch` unless JS required).\n\
Content+links (1 fetch): `rscr auto <URL> --fields url,markdown,links --max-chars 3000` (or `url,links`; never guess 404s).\n\
Long pages/RFCs: `--query \"<terms>\" --md` (matching passages+headings in 1 turn) or `--outline --md` -> `--section <id1,id2> --md`.\n\
Large tables: `-o FILE` (saves file + compact JSON receipt with `lines` & `preview`).\n\
Batch: `printf '%s\\n' U1 U2 | rscr auto --stdin --query \"<2-4 terms>\" --md --max-chars 1500` (batch follow-ups instead of single-URL loops; also `--outline`/`--section`).\n\
Research: `rscr research \"<query>\" --provider-url <URL> --max-urls N --md` (search+fetch+dedup+cited Markdown; uses `$RUSTXNG_ENDPOINT`).\n\
Flags: `--md`, `--query Q`, `--fields url,status,markdown,links`, `--max-chars N`, `--wrap-untrusted`. Schema: `rscr <cmd> --help-json`."
        );
    }

    format!(
        "---\n\
name: rustscrapling\n\
version: {ver}\n\
aliases: [rscr]\n\
description: High-performance Rust web acquisition, provenance extraction, adaptive relocation, and AI research CLI.\n\
---\n\
\n\
# RustScrapling CLI (v{ver})\n\
\n\
Both `rustscrapling` and the short alias `rscr` behave identically. **When in doubt, start with `auto` (or pass a URL directly).**\n\
\n\
## Core Acquisition & Shorthands\n\
- `rscr <URL> --md` (shorthand for `rustscrapling auto <URL> --format md`)\n\
- `rscr auto <URL> -o page.json --max-chars 4000` (save full JSON, print compact receipt)\n\
- `rscr get <URL> --format md|json` (HTTP only, fastest)\n\
- `rscr fetch <URL> --md` (headless browser: Obscura by default, Chrome for WAF challenges)\n\
- `rscr scrape <URL>` (Firecrawl v1 `/scrape`-compatible JSON)\n\
- `rscr md <HTML_FILE|URL> --md` (strips invisible prompt-injection text automatically)\n\
\n\
## Crawl, Provenance & Research\n\
- `rscr research \"<query>\" --provider-url <RUSTXNG_URL> --warc <out.warc.gz>`\n\
- `rscr crawl <spec.toml> -o pages.jsonl --warc <out.warc.gz>`\n\
- `rscr replay <file.warc.gz> --format md|jsonl`\n\
\n\
## Adaptive Selection & Calibration\n\
- `rscr select <HTML> --css <SEL> --id <ID> --auto-save`\n\
- `rscr relocate <HTML> --id <ID> --report --min-confidence 0.5 --audit-log audit.jsonl`\n\
\n\
## Auth, Sessions, Learning & Integration\n\
- `rscr auth login|add|status|list|remove|logout`\n\
- `rscr daemon start|stop|status` and `rscr session open|list|close`\n\
- `rscr learning export|import|stats`\n\
- `rscr vault set|list|delete` and `rscr plugin list|run`\n\
- `rscr mcp` (16 upstream-compatible tools over stdio or `--http`)\n\
- `rscr --help-json` (machine-readable schema for all commands, exit codes & error kinds)\n\
- `rscr skills get --compact` (minimal low-token prompt version)\n\
\n\
## Structured Errors & Exit Codes\n\
Errors emit `schema_version: 1` JSON on stderr with `retryable`, `suggested_action`, and optional secret-free `suggested_command`.\n\
Exit codes: `0` ok, `1` other, `2` invalid arguments/request, `3` transient/retryable, `4` blocked/WAF, `5` auth/login required, `6` empty/insufficient render."
    )
}
