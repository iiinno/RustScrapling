//! CLI flags and helpers for the bundled extensions (D-060, D-062, #106).
//!
//! Playbooks, `--profile low-load|reliability|research` and proxy rotation are
//! standard; `--limitbreak` adds only the `speed` profile and challenge hooks.

use std::sync::Arc;

use clap::{Args, ValueEnum};
use rustscrapling_daemon::LimitBreakInfo;
use rustscrapling_fetch::{
    LimitBreakConfig, LimitBreakProfile, LimitBreakReceipt, LimitBreakRuntime,
};
use serde_json::{json, Value};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum CliLimitBreakProfile {
    Speed,
    Reliability,
    #[value(name = "low-load")]
    LowLoad,
    Research,
}

impl From<CliLimitBreakProfile> for LimitBreakProfile {
    fn from(value: CliLimitBreakProfile) -> Self {
        match value {
            CliLimitBreakProfile::Speed => Self::Speed,
            CliLimitBreakProfile::Reliability => Self::Reliability,
            CliLimitBreakProfile::LowLoad => Self::LowLoad,
            CliLimitBreakProfile::Research => Self::Research,
        }
    }
}

#[derive(Clone, Debug, Default, Args)]
pub struct LimitBreakArgs {
    /// Enable LimitBreak: the robots.txt-ignoring `speed` profile and challenge-solver hooks (off by default; or set RUSTSCRAPLING_LIMITBREAK=1).
    #[arg(long)]
    pub limitbreak: bool,
    /// Tuning profile: low-load, reliability or research; `speed` also needs --limitbreak.
    #[arg(long, value_enum, value_name = "PROFILE")]
    pub profile: Option<CliLimitBreakProfile>,
}

fn typed_error(kind: &str, message: &str, hint: &str) -> String {
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "message": message,
            "hint": hint,
        }
    })
    .to_string()
}

impl LimitBreakArgs {
    /// Resolve CLI flags and environment variables into the extensions
    /// runtime. Always `Some` unless a flag is invalid: the bundled playbooks
    /// are standard (D-062).
    pub fn resolve(&self) -> Result<Option<Arc<LimitBreakRuntime>>, String> {
        let cfg =
            LimitBreakConfig::from_flags_and_env(self.limitbreak, self.profile.map(Into::into))
                .map_err(|e| {
                    typed_error(
                        "invalid_arguments",
                        &e.to_string(),
                        "Use --profile low-load|reliability|research, or add --limitbreak (RUSTSCRAPLING_LIMITBREAK=1) for --profile speed",
                    )
                })?;
        let runtime = LimitBreakRuntime::load(cfg).map_err(|e| {
            let kind = match e {
                rustscrapling_fetch::LimitBreakError::Proxy(_) => "proxy",
                rustscrapling_fetch::LimitBreakError::ChallengeHook(_) => "plugin",
                _ => "invalid_arguments",
            };
            typed_error(
                kind,
                &e.to_string(),
                "Check the playbooks, profiles, proxy list and private state file permissions",
            )
        })?;
        Ok(Some(Arc::new(runtime)))
    }
}

pub fn daemon_info(runtime: Option<&LimitBreakRuntime>) -> LimitBreakInfo {
    match runtime {
        Some(lb) => LimitBreakInfo {
            enabled: lb.limitbreak_enabled(),
            profile: lb.profile().map(|p| p.as_str().to_owned()),
        },
        None => LimitBreakInfo::default(),
    }
}

pub fn receipt_json(
    runtime: Option<&LimitBreakRuntime>,
    url: &str,
    html: &str,
) -> Result<Value, String> {
    let receipt = match runtime {
        Some(lb) => lb.extract_for_url(url, html).map_err(|e| {
            typed_error(
                "invalid_arguments",
                &e.to_string(),
                "Check the matched playbook's extract_selectors",
            )
        })?,
        None => LimitBreakReceipt::disabled(),
    };
    serde_json::to_value(receipt).map_err(|e| {
        typed_error(
            "internal",
            &format!("serializing limitbreak receipt: {e}"),
            "Report this as a RustScrapling bug",
        )
    })
}

pub fn status_json(runtime: Option<&LimitBreakRuntime>) -> Value {
    match runtime {
        Some(lb) => json!({
            "enabled": lb.limitbreak_enabled(),
            "profile": lb.profile().map(|p| p.as_str()),
        }),
        None => json!({
            "enabled": false,
            "profile": null,
        }),
    }
}
