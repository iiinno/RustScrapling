//! Inline administrative and utility command handlers (`skills`, `scrape`, `replay`, `plugin`, `learning`).

use std::path::PathBuf;

use serde_json::json;

use crate::ai_ergonomics;
use crate::cli_args::{LearningAction, PluginAction, SkillsAction};
use crate::network;
use crate::policy;
use crate::research;

pub(crate) fn run_skills(action: SkillsAction) -> Result<(), String> {
    match action {
        SkillsAction::Get { compact } => {
            println!("{}", ai_ergonomics::render_skill_md(compact));
            Ok(())
        }
    }
}

pub(crate) fn run_scrape(
    url: String,
    only_main_content: bool,
    direct: bool,
    timeout: u64,
) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("creating runtime: {e}"))?;
    rt.block_on(async move {
        let mut options = rustscrapling_http::HttpOptions {
            direct,
            timeout: std::time::Duration::from_secs(timeout),
            ..Default::default()
        };
        policy::guard_http(&mut options);
        let http =
            rustscrapling_http::HttpClient::new(options).map_err(|e| format!("http init: {e}"))?;
        let resp = http
            .get(url.clone())
            .await
            .map_err(|e| format!("scrape failed: {e}"))?;
        // Validate bot checks, HTTP status, empty bodies, and charset
        // through the same shared gate as `get`/`fetch`/`auto` before
        // serializing output.
        let input = rustscrapling_fetch::ContentInput::from(&resp);
        let content_language = input.header("content-language").map(str::to_owned);
        let decoded = network::validate_and_extract(input, None)?;
        let extracted = match decoded.extracted {
            Some(page) => page,
            None => rustscrapling_extract::extract(
                &decoded.source,
                rustscrapling_extract::ExtractOptions {
                    page_url: Some(&resp.final_url),
                    query: None,
                    content_language: content_language.as_deref(),
                },
            )?,
        };
        let md = if only_main_content {
            extracted.markdown
        } else {
            rustscrapling_extract::markdown(&decoded.source)?
        };
        let payload = json!({
            "success": (200..300).contains(&resp.status),
            "data": {
                "markdown": md,
                "html": extracted.html,
                "metadata": {
                    "title": extracted.metadata.title,
                    "description": extracted.metadata.description,
                    "author": extracted.metadata.author,
                    "language": extracted.metadata.language,
                    "sourceURL": resp.final_url,
                    "statusCode": resp.status,
                }
            }
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| format!("serializing scrape JSON: {e}"))?
        );
        Ok(())
    })
}

pub(crate) fn run_replay(
    warc: PathBuf,
    query: Option<String>,
    format: research::ResearchFormat,
) -> Result<(), String> {
    // Decode each record the way the live fetch did, so replay of a
    // Shift_JIS page yields the same text instead of mojibake.
    let docs = rustscrapling_extract::replay_warc_provenance(&warc, query.as_deref(), |rec| {
        rustscrapling_fetch::ContentInput::new(
            rec.status,
            &rec.headers,
            &rec.body,
            rustscrapling_fetch::FetchTier::Http,
            &rec.target_uri,
        )
        .decode_source()
        .map_err(|e| format!("{}: {}: {}", rec.target_uri, e.kind.as_str(), e.message))
    })?;
    for doc in docs {
        match format {
            research::ResearchFormat::Jsonl => print!("{}", doc.to_jsonl()?),
            research::ResearchFormat::Md => println!("{}", doc.to_footnote_markdown()),
        }
    }
    Ok(())
}

pub(crate) fn run_plugin(action: PluginAction) -> Result<(), String> {
    match action {
        PluginAction::List { dir } => {
            let reg = match dir {
                Some(d) => rustscrapling_fetch::PluginRegistry::load_from_dir(&d)?,
                None => rustscrapling_fetch::PluginRegistry::discover_default()?,
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "schema_version": 1,
                    "plugins": reg.plugins,
                    "playbooks": reg.playbooks,
                }))
                .map_err(|e| format!("serializing plugin list: {e}"))?
            );
            Ok(())
        }
        PluginAction::Run {
            dir,
            plugin_id,
            action,
            payload,
        } => {
            let reg = match dir {
                Some(d) => rustscrapling_fetch::PluginRegistry::load_from_dir(&d)?,
                None => rustscrapling_fetch::PluginRegistry::discover_default()?,
            };
            let val: serde_json::Value =
                serde_json::from_str(&payload).map_err(|e| format!("invalid payload JSON: {e}"))?;
            let resp = reg.invoke_plugin(
                &plugin_id,
                &rustscrapling_fetch::PluginRequest::new(action, val),
            )?;
            println!(
                "{}",
                serde_json::to_string_pretty(&resp)
                    .map_err(|e| format!("serializing plugin response: {e}"))?
            );
            Ok(())
        }
    }
}

pub(crate) fn run_learning(action: LearningAction) -> Result<(), String> {
    match action {
        LearningAction::Export { db, out } => {
            let store = rustscrapling_fetch::LearningStore::open(&db)?;
            let json = store.export_json()?;
            if let Some(path) = out {
                std::fs::write(&path, &json)
                    .map_err(|e| format!("writing {}: {e}", path.display()))?;
            } else {
                println!("{json}");
            }
            Ok(())
        }
        LearningAction::Import { db, file } => {
            let raw = std::fs::read_to_string(&file)
                .map_err(|e| format!("reading {}: {e}", file.display()))?;
            let store = rustscrapling_fetch::LearningStore::open(&db)?;
            let count = store.import_json(&raw)?;
            println!(
                "{}",
                json!({"schema_version": 1, "imported_records": count})
            );
            Ok(())
        }
        LearningAction::Stats { db } => {
            let store = rustscrapling_fetch::LearningStore::open(&db)?;
            let mut report: serde_json::Value = serde_json::from_str(&store.export_json()?)
                .map_err(|e| format!("reading learning export: {e}"))?;
            // A daemon database also holds the daemon's own routes (#42).
            let routes = rustscrapling_daemon::learned_routes(&db)?;
            if !routes.is_empty() {
                report["daemon_routes"] = routes
                    .into_iter()
                    .map(|(host, tier, expires_in_s)| {
                        (host, json!({"tier": tier, "expires_in_s": expires_in_s}))
                    })
                    .collect::<serde_json::Map<_, _>>()
                    .into();
            }
            let bandit_arms = store.contextual_domain_summaries(
                &rustscrapling_fetch::learning::RewardConfig::default(),
            )?;
            if !bandit_arms.is_empty() {
                report["bandit_arms"] = serde_json::to_value(&bandit_arms)
                    .map_err(|e| format!("serializing bandit arm summaries: {e}"))?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&report)
                    .map_err(|e| format!("writing learning stats: {e}"))?
            );
            Ok(())
        }
    }
}
