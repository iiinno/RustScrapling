//! The `rustscrapling` command line tool (14-command acquisition surface).

mod adapter;
mod admin_cmds;
mod ai_ergonomics;
mod auth;
mod auth_cdp;
mod batch_explain;
mod browser_adapter;
mod cli_args;
mod crawler;
mod curl;
mod daemon;
mod distill;
mod doctor_bench;
mod domain_ledger;
mod error_meta;
mod extract;
mod fetch_handler;
mod install;
mod limitbreak;
mod logging;
mod map;
mod mcp_cmd;
mod media_download;
mod network;
mod open_browser;
mod output_controls;
mod persona_cmd;
mod policy;
mod profile_inherit;
mod research;
mod research_filters;
mod select_cmd;
mod sessions;
mod shell;
mod skills_bundle;
mod sources_common;
mod sources_media;
mod sources_official;
mod sources_reddit;
mod sources_social;
mod sources_x;
#[cfg(test)]
mod tear_pbt_tests;
mod vault;

use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use cli_args::{
    AutoMethod, AutoTier, Cli, Command, CrawlAction, CrawlCommand, PlaybookAction, SkillsAction,
    SourceAction,
};

fn dispatch_auto(
    urls: Vec<String>,
    method: AutoMethod,
    tier: AutoTier,
    batch: batch_explain::BatchArgs,
    explain: batch_explain::ExplainArgs,
    options: network::RequestOptions,
    no_input: bool,
) -> Result<(), String> {
    if method != AutoMethod::Get {
        if batch.stdin || urls.len() != 1 {
            return Err(format!(
                "--method {} requires exactly one URL target",
                method.as_str()
            ));
        }
        return network::run_request(method.as_str(), &urls[0], &options);
    }
    if tier == AutoTier::Auto
        && !batch.stdin
        && !explain.explain
        && urls.len() == 1
        && !urls[0].contains("://")
    {
        return network::run_markdown(&urls[0], &options);
    }
    match tier {
        AutoTier::Auto => batch_explain::dispatch_get_or_auto(
            batch_explain::BatchMode::Auto,
            urls,
            batch,
            explain,
            &options,
            no_input,
        ),
        AutoTier::Http => batch_explain::dispatch_get_or_auto(
            batch_explain::BatchMode::Get,
            urls,
            batch,
            explain,
            &options,
            no_input,
        ),
        AutoTier::Browser => {
            if batch.stdin || urls.len() != 1 {
                return Err("--tier browser requires exactly one URL target".into());
            }
            batch_explain::dispatch_browser_command(
                batch_explain::ExplainCommand::Fetch,
                &urls[0],
                explain,
                &options,
            )
        }
        AutoTier::Stealth => {
            if batch.stdin || urls.len() != 1 {
                return Err("--tier stealth requires exactly one URL target".into());
            }
            batch_explain::dispatch_browser_command(
                batch_explain::ExplainCommand::Stealth,
                &urls[0],
                explain,
                &options,
            )
        }
    }
}

fn dispatch_crawl(cmd: CrawlCommand) -> Result<(), String> {
    match cmd.action {
        Some(CrawlAction::Run(args)) => crawler::run(args),
        Some(CrawlAction::Map(args)) => map::run(args),
        Some(CrawlAction::Replay {
            warc,
            query,
            format,
        }) => admin_cmds::run_replay(warc, query, format),
        None => {
            let spec = cmd.spec.ok_or_else(|| {
                "crawl requires a TOML spec path or subcommand (`run`, `map`, `replay`)".to_string()
            })?;
            crawler::run(crawler::CrawlArgs {
                spec,
                out: cmd.out,
                markdown: cmd.markdown,
                format: cmd.format,
                warc: cmd.warc,
                quiet: cmd.quiet,
                limitbreak: cmd.limitbreak,
            })
        }
    }
}

fn run(raw_args: Vec<std::ffi::OsString>) -> Result<(), String> {
    let args = ai_ergonomics::preprocess_args(raw_args)?;
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(err) => {
            if args.get(1).and_then(|s| s.to_str()) == Some("extract")
                && !matches!(
                    err.kind(),
                    clap::error::ErrorKind::DisplayHelp
                        | clap::error::ErrorKind::DisplayVersion
                        | clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                )
            {
                return Err(extract::format_parse_error(&err, &args));
            }
            err.exit();
        }
    };
    install::set_no_input(cli.no_input);
    if !matches!(
        cli.command,
        Command::Daemon(_) | Command::Mcp(_) | Command::Skills { .. }
    ) {
        install::maybe_run_startup_auto_update(cli.no_input, cli.no_auto_update);
    }
    if !matches!(cli.command, Command::Skills { .. }) {
        // A one-shot command that died before its drop could remove a throwaway
        // Chrome profile leaves it behind; reclaiming at startup keeps repeated
        // command runs from accumulating them.
        rustscrapling_daemon::sweep_stale_profiles();
    }
    match cli.command {
        Command::Auto {
            urls,
            method,
            tier,
            batch,
            explain,
            options,
        } => dispatch_auto(urls, method, tier, batch, explain, options, cli.no_input),
        Command::Research(args) => research::run(args),
        Command::Crawl(cmd) => dispatch_crawl(cmd),
        Command::Source { action } => match action {
            SourceAction::X(args) => sources_x::run(args),
            SourceAction::Reddit(args) => sources_reddit::run(args),
            SourceAction::Social(args) => sources_social::run(args),
            SourceAction::Media(args) => sources_media::run(args),
            SourceAction::Images(args) => media_download::run(args),
            SourceAction::Official(args) => sources_official::run(args),
        },
        Command::Select(cmd) => select_cmd::run_dom_command(cmd),
        Command::Extract(args) => extract::run(args),
        Command::Playbook { action } => match action {
            PlaybookAction::Distill(args) => distill::run(args),
            PlaybookAction::Adapter(args) => adapter::run(args, cli.no_input),
            PlaybookAction::List { dir } => admin_cmds::run_plugin_list(dir),
            PlaybookAction::Run {
                dir,
                plugin_id,
                action,
                payload,
            } => admin_cmds::run_plugin_invoke(dir, plugin_id, action, payload),
        },
        Command::Auth { action } => auth::run(action, cli.no_input),
        Command::Daemon(args) => daemon::run(args),
        Command::Mcp(args) => mcp_cmd::run_mcp(args),
        Command::Skills { action } => admin_cmds::run_skills(action),
        Command::Install(args) => install::run(args),
        Command::Doctor(args) => doctor_bench::run_doctor_command(args),
        Command::Shell(args) => {
            batch_explain::guard_no_input_shell(cli.no_input, args.code.is_some())?;
            shell::run(args)
        }
    }
}

/// Fast-path dispatch for `skills get` / `skills print` so agent bootstrap calls
/// like `rscr skills get --compact` skip clap command-tree construction, stale
/// profile sweeping, and update checks. Returns `None` for any flag/help/error
/// form that should fall back to clap.
fn try_fast_skills_get(rest: &[std::ffi::OsString]) -> Option<Result<(), String>> {
    let mut compact = false;
    let mut name: Option<String> = None;
    for arg in rest {
        let s = arg.to_str()?;
        match s {
            "--compact" => compact = true,
            "--no-input" | "--no-auto-update" => {}
            _ if s.starts_with('-') => return None,
            _ => {
                if name.is_some() {
                    return None;
                }
                name = Some(s.to_owned());
            }
        }
    }
    Some(admin_cmds::run_skills(SkillsAction::Get { name, compact }))
}

/// Zero-clap fast path for `--version` / `-V` and `skills get [--compact]`.
fn try_fast_dispatch(raw_args: &[std::ffi::OsString]) -> Option<Result<(), String>> {
    let tail = raw_args.get(1..)?;
    match tail {
        [flag] if flag == "--version" || flag == "-V" => {
            println!("rustscrapling {}", env!("CARGO_PKG_VERSION"));
            Some(Ok(()))
        }
        [sub, action, rest @ ..] if sub == "skills" && (action == "get" || action == "print") => {
            try_fast_skills_get(rest)
        }
        _ => None,
    }
}

/// Upstream `scrapling` and `scrapling extract` are click groups: invoking one
/// without its subcommand prints the group's help and exits 0. clap exits 2
/// with a usage error instead, so both bare invocations are answered here
/// before parsing.
fn print_help_for_bare_invocation(raw_args: &[std::ffi::OsString]) -> bool {
    let tail = raw_args.get(1..).unwrap_or(&[]);
    let is_bare_root = tail.is_empty();
    let is_bare_extract = matches!(tail, [name] if name.to_str() == Some("extract"));
    if !is_bare_root && !is_bare_extract {
        return false;
    }
    let mut command = Cli::command();
    let printed = if is_bare_root {
        command.print_help().is_ok()
    } else {
        command
            .find_subcommand_mut("extract")
            .is_some_and(|extract| extract.print_help().is_ok())
    };
    if printed {
        println!();
    }
    printed
}

fn main() -> ExitCode {
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(res) = try_fast_dispatch(&raw_args) {
        return match res {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                let (rendered, exit_code) = error_meta::format_cli_error(&e, &raw_args);
                eprintln!("{rendered}");
                exit_code
            }
        };
    }
    if raw_args.last().and_then(|s| s.to_str()) == Some("--help-json")
        && ai_ergonomics::maybe_print_help_json(&raw_args, &Cli::command())
    {
        return ExitCode::SUCCESS;
    }
    if print_help_for_bare_invocation(&raw_args) {
        return ExitCode::SUCCESS;
    }
    match run(raw_args.clone()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let (rendered, exit_code) = error_meta::format_cli_error(&e, &raw_args);
            eprintln!("{rendered}");
            exit_code
        }
    }
}
