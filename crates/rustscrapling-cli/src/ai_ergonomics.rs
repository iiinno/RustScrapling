//! AI-Ergonomics CLI entry helpers (#244):
//! - URL direct shorthand (`rscr https://example.com` -> `auto https://example.com`)
//! - High-frequency flag shorthands (`--md` -> `--format md`, `-o` -> `--out`)
//! - Machine-readable self-description (`--help-json` and `<subcommand> --help-json`)
//! - Compact / full bundled `SKILL.md` rendering (`skills get [--compact]`)

use std::ffi::OsString;
use std::io::IsTerminal;

use serde_json::{json, Value};

/// Canonical CLI subcommands used for fuzzy typo recovery (`did_you_mean_subcommand`).
pub const KNOWN_CLI_SUBCOMMANDS: &[&str] = &[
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
    "brain",
    "verify",
    "map",
    "dossier",
    "ledger",
    "crawl",
    "replay",
    "media",
    "social",
    "official",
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
    "adapter",
    "app",
    "install",
    "doctor",
    "persona",
    "x",
];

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

// ---------------------------------------------------------------------------
// Interactive TTY vs pipe color policy (`NO_COLOR` / `CLICOLOR_FORCE` / TTY)
// ---------------------------------------------------------------------------

/// Resolved interactivity and ANSI color capability for stdout and stderr.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalPolicy {
    pub stdout_is_tty: bool,
    pub stderr_is_tty: bool,
    pub color_stdout: bool,
    pub color_stderr: bool,
}

/// Pure, deterministic color policy evaluator following `no-color.org` and
/// `CLICOLOR_FORCE` conventions:
/// 1. Any non-empty `NO_COLOR` unconditionally disables ANSI color.
/// 2. Otherwise any non-empty `CLICOLOR_FORCE` != `"0"` enables ANSI color.
/// 3. Otherwise `TERM=dumb` disables ANSI color.
/// 4. Otherwise ANSI color is enabled if and only if the stream is a TTY.
pub fn resolve_color_enabled(
    is_tty: bool,
    no_color: Option<&str>,
    clicolor_force: Option<&str>,
    term: Option<&str>,
) -> bool {
    if no_color.is_some_and(|v| !v.is_empty()) {
        return false;
    }
    if clicolor_force.is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    if term.is_some_and(|v| v.eq_ignore_ascii_case("dumb")) {
        return false;
    }
    is_tty
}

/// Inspect current process environment and terminal descriptors for stdout/stderr.
#[allow(dead_code)]
pub fn detect_terminal_policy() -> TerminalPolicy {
    let no_color = std::env::var("NO_COLOR").ok();
    let clicolor_force = std::env::var("CLICOLOR_FORCE").ok();
    let term = std::env::var("TERM").ok();
    let stdout_is_tty = std::io::stdout().is_terminal();
    let stderr_is_tty = std::io::stderr().is_terminal();
    TerminalPolicy {
        stdout_is_tty,
        stderr_is_tty,
        color_stdout: resolve_color_enabled(
            stdout_is_tty,
            no_color.as_deref(),
            clicolor_force.as_deref(),
            term.as_deref(),
        ),
        color_stderr: resolve_color_enabled(
            stderr_is_tty,
            no_color.as_deref(),
            clicolor_force.as_deref(),
            term.as_deref(),
        ),
    }
}

/// Returns `true` if ANSI styling should be emitted on stdout.
#[allow(dead_code)]
pub fn should_color_stdout() -> bool {
    detect_terminal_policy().color_stdout
}

/// Returns `true` if ANSI styling should be emitted on stderr.
pub fn should_color_stderr() -> bool {
    detect_terminal_policy().color_stderr
}

fn wrap_ansi(text: &str, code: &str, use_color: bool) -> String {
    if use_color {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_owned()
    }
}

pub fn style_bold(text: &str, use_color: bool) -> String {
    wrap_ansi(text, "1", use_color)
}

pub fn style_dim(text: &str, use_color: bool) -> String {
    wrap_ansi(text, "2", use_color)
}

pub fn style_green(text: &str, use_color: bool) -> String {
    wrap_ansi(text, "32", use_color)
}

pub fn style_yellow(text: &str, use_color: bool) -> String {
    wrap_ansi(text, "33", use_color)
}

pub fn style_red(text: &str, use_color: bool) -> String {
    wrap_ansi(text, "31", use_color)
}

pub fn style_cyan(text: &str, use_color: bool) -> String {
    wrap_ansi(text, "36", use_color)
}

// ---------------------------------------------------------------------------
// Fuzzy subcommand / flag / hint matcher (Damerau-Levenshtein distance <= 2)
// ---------------------------------------------------------------------------

/// Optimal String Alignment (restricted Damerau-Levenshtein) edit distance
/// over Unicode scalar values. Counts insertions, deletions, substitutions,
/// and adjacent character transpositions as distance 1 each.
pub fn damerau_levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let n = a_chars.len();
    let m = b_chars.len();
    if n == 0 {
        return m;
    }
    if m == 0 {
        return n;
    }

    let stride = m + 1;
    let mut dp = vec![0usize; (n + 1) * stride];
    for i in 0..=n {
        dp[i * stride] = i;
    }
    for (j, cell) in dp.iter_mut().enumerate().take(m + 1) {
        *cell = j;
    }

    for i in 1..=n {
        for j in 1..=m {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let deletion = dp[(i - 1) * stride + j] + 1;
            let insertion = dp[i * stride + (j - 1)] + 1;
            let substitution = dp[(i - 1) * stride + (j - 1)] + cost;
            let mut best = deletion.min(insertion).min(substitution);

            if i > 1
                && j > 1
                && a_chars[i - 1] == b_chars[j - 2]
                && a_chars[i - 2] == b_chars[j - 1]
            {
                let transposition = dp[(i - 2) * stride + (j - 2)] + 1;
                best = best.min(transposition);
            }
            dp[i * stride + j] = best;
        }
    }
    dp[n * stride + m]
}

fn shared_prefix_len(a: &str, b: &str) -> usize {
    a.chars()
        .zip(b.chars())
        .take_while(|(ca, cb)| ca == cb)
        .count()
}

/// Find the closest candidate within Damerau-Levenshtein distance <= 2
/// (or <= 1 for 1-2 character inputs to avoid noisy false matches).
///
/// Comparison is case-insensitive; ties break by longer shared prefix, then
/// lexicographically for deterministic suggestions.
pub fn did_you_mean<'a>(input: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let needle = input.trim().to_ascii_lowercase();
    let needle_len = needle.chars().count();
    if needle_len == 0 {
        return None;
    }
    let max_dist = if needle_len <= 2 { 1 } else { 2 };

    let mut best: Option<(&'a str, usize, usize)> = None;
    for &candidate in candidates {
        let cand_lower = candidate.to_ascii_lowercase();
        let dist = damerau_levenshtein(&needle, &cand_lower);
        if dist > max_dist {
            continue;
        }
        let prefix = shared_prefix_len(&needle, &cand_lower);
        let replace = match best {
            None => true,
            Some((prev_cand, prev_dist, prev_prefix)) => {
                dist < prev_dist
                    || (dist == prev_dist && prefix > prev_prefix)
                    || (dist == prev_dist && prefix == prev_prefix && candidate < prev_cand)
            }
        };
        if replace {
            best = Some((candidate, dist, prefix));
        }
    }
    best.map(|(cand, _, _)| cand)
}

/// Suggest the closest known CLI subcommand for a mistyped token.
pub fn did_you_mean_subcommand(input: &str) -> Option<&'static str> {
    did_you_mean(input, KNOWN_CLI_SUBCOMMANDS)
}

/// Format a concise `"Did you mean \`<candidate>\`?"` hint when a fuzzy match exists.
#[allow(dead_code)]
pub fn format_did_you_mean_hint(input: &str, candidates: &[&str]) -> Option<String> {
    did_you_mean(input, candidates).map(|matched| format!("Did you mean `{matched}`?"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_policy_respects_no_color_clicolor_force_dumb_term_and_tty() {
        // Piped (non-TTY) with no overrides => 100% machine-clean (no ANSI).
        assert!(!resolve_color_enabled(
            false,
            None,
            None,
            Some("xterm-256color")
        ));
        // Interactive TTY with no overrides => color enabled.
        assert!(resolve_color_enabled(
            true,
            None,
            None,
            Some("xterm-256color")
        ));
        // NO_COLOR disables color even on interactive TTY or with CLICOLOR_FORCE=1.
        assert!(!resolve_color_enabled(
            true,
            Some("1"),
            None,
            Some("xterm-256color")
        ));
        assert!(!resolve_color_enabled(
            true,
            Some("true"),
            Some("1"),
            Some("xterm-256color")
        ));
        // Empty NO_COLOR has no effect per no-color.org specification.
        assert!(resolve_color_enabled(
            true,
            Some(""),
            None,
            Some("xterm-256color")
        ));
        // CLICOLOR_FORCE=1 enables color even when piped.
        assert!(resolve_color_enabled(
            false,
            None,
            Some("1"),
            Some("xterm-256color")
        ));
        // CLICOLOR_FORCE=0 does not force color when piped.
        assert!(!resolve_color_enabled(
            false,
            None,
            Some("0"),
            Some("xterm-256color")
        ));
        // TERM=dumb disables color on TTY unless CLICOLOR_FORCE overrides it.
        assert!(!resolve_color_enabled(true, None, None, Some("dumb")));
        assert!(resolve_color_enabled(false, None, Some("1"), Some("dumb")));
    }

    #[test]
    fn ansi_style_helpers_emit_plain_text_when_color_disabled() {
        assert_eq!(style_bold("ok", false), "ok");
        assert_eq!(style_dim("hint", false), "hint");
        assert_eq!(style_green("8/8", false), "8/8");
        assert_eq!(style_yellow("warn", false), "warn");
        assert_eq!(style_red("err", false), "err");
        assert_eq!(style_cyan("cmd", false), "cmd");

        assert!(style_green("8/8", true).starts_with("\x1b[32m"));
        assert!(style_green("8/8", true).ends_with("\x1b[0m"));
        assert!(!style_red("err", false).contains('\x1b'));
    }

    #[test]
    fn damerau_levenshtein_handles_transpositions_and_unicode() {
        assert_eq!(damerau_levenshtein("fetch", "fetch"), 0);
        // Adjacent transposition is distance 1, not 2.
        assert_eq!(damerau_levenshtein("fethc", "fetch"), 1);
        assert_eq!(damerau_levenshtein("staelth", "stealth"), 1);
        assert_eq!(damerau_levenshtein("auot", "auto"), 1);
        // Insertion / deletion / substitution.
        assert_eq!(damerau_levenshtein("doctr", "doctor"), 1);
        assert_eq!(damerau_levenshtein("instll", "install"), 1);
        assert_eq!(damerau_levenshtein("resaerch", "research"), 1);
        // Unicode safety.
        assert_eq!(damerau_levenshtein("日本語", "日本誤"), 1);
    }

    #[test]
    fn did_you_mean_subcommand_recovers_common_typos_and_rejects_distant_words() {
        for (typo, expected) in [
            ("fethc", "fetch"),
            ("staelth", "stealth"),
            ("resaerch", "research"),
            ("doctr", "doctor"),
            ("instll", "install"),
            ("auot", "auto"),
            ("extarct", "extract"),
            ("verfiy", "verify"),
            ("FETCH", "fetch"),
        ] {
            assert_eq!(did_you_mean_subcommand(typo), Some(expected), "typo={typo}");
        }

        // Distance > 2 returns None.
        assert_eq!(did_you_mean_subcommand("completely-unknown"), None);
        assert_eq!(did_you_mean_subcommand("zzzzz"), None);
        assert_eq!(did_you_mean_subcommand(""), None);

        assert_eq!(
            format_did_you_mean_hint("fethc", KNOWN_CLI_SUBCOMMANDS),
            Some("Did you mean `fetch`?".to_owned())
        );
    }
}
