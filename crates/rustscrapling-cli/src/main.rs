//! The `rustscrapling` command line tool (Plan section 7.1).
//! Stage 2 adds the local selection commands: select, similar, relocate.
//! Fetching commands arrive with the fetch crates in later stages.

mod adapter;
mod admin_cmds;
mod ai_ergonomics;
mod app_client;
mod auth;
mod auth_cdp;
mod batch_explain;
mod brain;
mod browser_adapter;
mod cli_args;
mod crawler;
mod curl;
mod daemon;
mod distill;
mod doctor_bench;
mod dossier;
mod error_meta;
mod extract;
mod fetch_handler;
mod install;
mod ledger;
mod limitbreak;
mod logging;
mod map;
mod mcp_cmd;
mod media_download;
mod mission;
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
mod verify;

use std::process::ExitCode;

use clap::{CommandFactory, Parser};

use cli_args::{Cli, Command};

fn run() -> Result<(), String> {
    let args = ai_ergonomics::preprocess_args(std::env::args_os().collect())?;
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
    if !matches!(cli.command, Command::Daemon(_) | Command::Mcp(_)) {
        install::maybe_run_startup_auto_update(cli.no_input, cli.no_auto_update);
    }
    match cli.command {
        Command::Daemon(args) => daemon::run(args),
        Command::Session(args) => sessions::run_session(args),
        Command::Mcp(args) => mcp_cmd::run_mcp(args),
        Command::Network(args) => sessions::run_network(args),
        Command::Shell(args) => {
            batch_explain::guard_no_input_shell(cli.no_input, args.code.is_some())?;
            shell::run(args)
        }
        Command::Install(args) => install::run(args),
        Command::Doctor(args) => doctor_bench::run_doctor_command(args),
        Command::Persona(args) => persona_cmd::run(args),
        Command::Extract(args) => extract::run(args),
        Command::Get {
            urls,
            batch,
            explain,
            options,
        } => batch_explain::dispatch_get_or_auto(
            batch_explain::BatchMode::Get,
            urls,
            batch,
            explain,
            &options,
            cli.no_input,
        ),
        Command::Auto {
            urls,
            batch,
            explain,
            options,
        } => batch_explain::dispatch_get_or_auto(
            batch_explain::BatchMode::Auto,
            urls,
            batch,
            explain,
            &options,
            cli.no_input,
        ),
        Command::Fetch {
            url,
            explain,
            options,
        } => batch_explain::dispatch_browser_command(
            batch_explain::ExplainCommand::Fetch,
            &url,
            explain,
            &options,
        ),
        Command::Stealth {
            url,
            explain,
            options,
        } => batch_explain::dispatch_browser_command(
            batch_explain::ExplainCommand::Stealth,
            &url,
            explain,
            &options,
        ),
        Command::Post { url, options } => network::run_request("POST", &url, &options),
        Command::Put { url, options } => network::run_request("PUT", &url, &options),
        Command::Delete { url, options } => network::run_request("DELETE", &url, &options),
        Command::Md { target, options } => network::run_markdown(&target, &options),
        Command::Crawl(args) => crawler::run(args),
        Command::Skills { action } => admin_cmds::run_skills(action),
        Command::Scrape {
            url,
            only_main_content,
            direct,
            timeout,
        } => admin_cmds::run_scrape(url, only_main_content, direct, timeout),
        Command::Research(args) => research::run(args),
        Command::Brain(args) => brain::run_brain(args),
        Command::Verify(args) => verify::run(args, cli.no_input),
        Command::Map(args) => map::run(args),
        Command::Dossier(args) => dossier::run(args, cli.no_input),
        Command::Ledger { action } => ledger::run(action),
        Command::Mission(args) => mission::run(args),
        Command::X(args) => sources_x::run(args),
        Command::Reddit(args) => sources_reddit::run(args),
        Command::Social(args) => sources_social::run(args),
        Command::Media(args) => sources_media::run(args),
        Command::Images(args) => media_download::run(args),
        Command::Official(args) => sources_official::run(args),
        Command::Replay {
            warc,
            query,
            format,
        } => admin_cmds::run_replay(warc, query, format),
        Command::Vault { action } => vault::run(action, cli.no_input),
        Command::Distill(args) => distill::run(args),
        Command::Adapter(args) => adapter::run(args, cli.no_input),
        Command::App(args) => app_client::run_app(args),
        Command::Plugin { action } => admin_cmds::run_plugin(action),
        Command::Auth { action } => auth::run(action, cli.no_input),
        Command::Learning { action } => admin_cmds::run_learning(action),
        cmd @ (Command::SelectorGen { .. }
        | Command::Select { .. }
        | Command::Similar { .. }
        | Command::Relocate { .. }) => select_cmd::run_dom_command(cmd),
    }
}

/// Upstream `scrapling` and `scrapling extract` are click groups: invoking one
/// without its subcommand prints the group's help and exits 0. clap exits 2
/// with a usage error instead, so both bare invocations are answered here
/// before parsing.
fn print_help_for_bare_invocation() -> bool {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut command = Cli::command();
    let printed = match args.as_slice() {
        [] => command.print_help().is_ok(),
        [name] if name.to_str() == Some("extract") => command
            .find_subcommand_mut("extract")
            .is_some_and(|extract| extract.print_help().is_ok()),
        _ => false,
    };
    if printed {
        println!();
    }
    printed
}

fn main() -> ExitCode {
    // A one-shot command that died before its drop could remove a throwaway
    // Chrome profile leaves it behind; reclaiming at startup keeps repeated
    // command runs from accumulating them.
    rustscrapling_daemon::sweep_stale_profiles();
    let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if ai_ergonomics::maybe_print_help_json(&raw_args, &Cli::command()) {
        return ExitCode::SUCCESS;
    }
    if print_help_for_bare_invocation() {
        return ExitCode::SUCCESS;
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let (rendered, exit_code) = error_meta::format_cli_error(&e, &raw_args);
            eprintln!("{rendered}");
            exit_code
        }
    }
}
