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

/// Render the bundled `SKILL.md` guide (full or `--compact` low-token form).
pub fn render_skill_md(compact: bool) -> String {
    let ver = env!("CARGO_PKG_VERSION");
    if compact {
        return format!(
            "# RustScrapling (`rscr`) v{ver} — Research-First Web & X CLI\n\
1. Web research: `rscr research \"<q>\" --max-urls 6 --md` (uses `$RUSTXNG_ENDPOINT`; fetches & ranks cited Markdown).\n\
2. X research (no login, auto-uses `$RUSTXNG_ENDPOINT`):\n\
   - Bulk (20-50 posts): `rscr x search \"<q>\" --broad --posts-only --limit 25 --sort likes --md --max-chars 4000` (`--from @u`, `--since/--until YYYY-MM-DD`, `--lang ja`, `--exclude w`, `--min-likes N`).\n\
   - Profile/thread/trends: `rscr x profile <handle> --md`; `rscr x read <url> --unroll --md`; `rscr x comments <url> --md`; `rscr x trends --md`.\n\
3. Batch drill-down: `printf '%s\\n' U1 U2 | rscr auto --stdin --query \"<terms>\" --md --max-chars 1500`.\n\
4. Long docs: `rscr auto <URL> --query \"<terms>\" --md` or `--outline --md` -> `--section s1,s2 --md`.\n\
5. Discipline: ALWAYS use `--md` & `--max-chars N` (`-o FILE`); NEVER pipe `| head`/`tail`/`grep`/`jq` or Python to merge/trim; never re-fetch a URL. Schema: `rscr <cmd> --help-json`."
        );
    }

    format!(
        "---\n\
name: rustscrapling\n\
version: {ver}\n\
aliases: [rscr]\n\
description: Research-first Rust web acquisition, provenance extraction, adaptive relocation, and AI research CLI.\n\
---\n\
\n\
# RustScrapling CLI (v{ver})\n\
\n\
Both `rustscrapling` and the short alias `rscr` behave identically.\n\
\n\
## Research-First AI Workflow\n\
1. **Topic research (preferred)**: `rscr research \"<query>\" --provider-url <RUSTXNG_URL> --max-urls 6 --md` — searches, fetches in parallel, deduplicates, ranks relevant passages, and prints cited Markdown plus additional un-fetched hits in one command (also reads `$RUSTXNG_ENDPOINT`). Run 2-3 focused queries instead of manually fetching and parsing search JSON.\n\
2. **Batch drill-down**: `printf '%s\\n' U1 U2 | rscr auto --stdin --query \"<2-4 terms>\" --md --max-chars 1500` — fetch and filter multiple URLs in one turn instead of single-URL loops or `| grep` re-fetches.\n\
3. **Structured navigation**: `rscr auto <URL> --query \"<2-4 terms>\" --md` for focused passages, or `--outline --md` followed by `--section <slug1,slug2> --md` for long docs/RFCs.\n\
4. **Search JSON & link discovery**: `rscr auto <SEARCH_URL> --md --max-chars 2000` auto-formats RustXNG/SearXNG JSON as numbered Markdown links; `--fields url,markdown,links --max-chars 3000` returns content + links in one fetch.\n\
\n\
## Core Acquisition & Shorthands\n\
- `rscr <URL> --md` (shorthand for `rustscrapling auto <URL> --format md`)\n\
- `rscr auto <URL> -o page.json --max-chars 4000` (save full JSON, print compact receipt)\n\
- `rscr get <URL> --format md|json` (HTTP only, fastest)\n\
- `rscr fetch <URL> --md` (headless browser: Obscura by default, Chrome for WAF challenges)\n\
- `rscr scrape <URL>` (Firecrawl v1 `/scrape`-compatible JSON)\n\
- `rscr md <HTML_FILE|URL> --md` (strips invisible prompt-injection text automatically)\n\
\n\
## X (Twitter) Login-Free Research\n\
- `rscr x search \"<query>\" --broad --posts-only --limit 30 --sort likes --md` (5-leg parallel RustXNG fan-out, 30-min disk hydration cache, skips dead public Nitter mirrors when `$RUSTXNG_ENDPOINT` is set; auto-enables `--broad` when `--limit > 10`)\n\
- Filters: `--from @handle`, `--since YYYY-MM-DD`, `--until YYYY-MM-DD`, `--lang <code>`, `--exclude <word>`, `--min-likes <N>`, `--sort relevance|recent|likes|views`\n\
- `rscr x profile <handle> --md` (FxEmbed profile metadata + hydrated local search timeline)\n\
- `rscr x read <url|id> --unroll --md` (fast single-call `/2/thread` unroll with cycle-safe parent-walk fallback; 4-tier fallback including `vxtwitter`)\n\
- `rscr x comments <url|id> --count 20 --md` (cursor-paginated conversation replies)\n\
- `rscr x trends --limit 20 --md` (current X trending topics via FxEmbed v2)\n\
\n\
## Crawl, Provenance & Research\n\
- `rscr research \"<query>\" --provider-url <RUSTXNG_URL> --max-urls 6 --max-chars-per-url 1200 --md`\n\
- `rscr research \"<query>\" --preset jp-news --provider-url <RUSTXNG_URL> --md` (Japanese news preset: `ja-JP`, `general,news`, primary-source preference, 25s timeout)\n\
- `rscr research \"<query>\" --use-brain --md` (opt-in local brain: serve fresh cache offline, fetch missing/stale live)\n\
- `rscr brain search \"<query>\" [--domain <d>] [--include-stale] --md|--json` (local BM25 search)\n\
- `rscr brain stats` / `rscr brain purge --domain <d>|--topic <t>|--all` / `rscr brain index <file|url>`\n\
- `rscr research \"<query>\" --expand --provider-url <RUSTXNG_URL> --max-urls 8 --md`\n\
- `rscr verify \"<claim>\" --provider-url <RUSTXNG_URL> --md`\n\
- `rscr research \"<query>\" --provider-url <RUSTXNG_URL> --warc <out.warc.gz>`\n\
- `printf '%s\\n' U1 U2 ... | rscr dossier --stdin --max-tokens 4000 --md`\n\
- `rscr crawl <spec.toml> -o pages.jsonl --warc <out.warc.gz>`\n\
- `rscr replay <file.warc.gz> --format md|jsonl`\n\
- `rscr ledger watch|sync|diff|log|verify ...` (Semantic Web-Git tracker with adaptive healing & SHA-256 provenance)\n\
- `rscr official <edgar|egov|worldbank|edinet|estat> ... --md|--csv` (primary official filings, laws, stats)\n\
\n\
## Adaptive Selection & Calibration\n\
- `rscr select <HTML> --css <SEL> --id <ID> --auto-save`\n\
- `rscr relocate <HTML> --id <ID> --report --min-confidence 0.5 --audit-log audit.jsonl`\n\
\n\
## Auth, Sessions, Learning & Integration\n\
- `rscr auth login|add|status|list|remove|logout`\n\
- `rscr daemon start|stop|status` and `rscr session open|list|close`\n\
- `rscr learning export|import|stats`\n\
- `rscr vault add|set|list|status|remove|delete` (`--vault-profile` read-only) and `rscr plugin list|run`\n\
- `rscr adapter learn --har <file.har>` and `rscr adapter list|show|check|run|remove` (HAR-to-API compiler with secret isolation & drift fallback)\n\
- `rscr app learn|fetch|list|check|remove` (opt-in mobile app client adapters with vault secret isolation)\n\
- `rscr mcp` (16 upstream-compatible tools over stdio or `--http`)\n\
- `rscr <cmd> --help-json` (pretty-printed machine-readable schema, exit codes & error kinds)\n\
- `rscr skills get --compact` (minimal low-token prompt version)\n\
\n\
## Structured Errors & Exit Codes\n\
Errors emit `schema_version: 1` JSON on stderr with `retryable`, `suggested_action`, and optional secret-free `suggested_command`.\n\
Exit codes: `0` ok, `1` other, `2` invalid arguments/request, `3` transient/retryable, `4` blocked/WAF, `5` auth/login required, `6` empty/insufficient render."
    )
}
