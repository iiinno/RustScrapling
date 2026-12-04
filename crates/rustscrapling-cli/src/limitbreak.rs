//! CLI flags and helpers for opt-in LimitBreak mode (D-060, #106).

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
    /// Enable bundled LimitBreak extensions (disabled by default; or set RUSTSCRAPLING_LIMITBREAK=1).
    #[arg(long)]
    pub limitbreak: bool,
    /// Select a LimitBreak profile (speed, reliability, low-load, research); requires --limitbreak or RUSTSCRAPLING_LIMITBREAK=1.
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
    /// Resolve CLI flags and environment variables into an optional runtime.
    /// Returns `Ok(None)` without disk I/O or allocations when disabled.
    pub fn resolve(&self) -> Result<Option<Arc<LimitBreakRuntime>>, String> {
        let Some(cfg) =
            LimitBreakConfig::from_flags_and_env(self.limitbreak, self.profile.map(Into::into))
                .map_err(|e| {
                    typed_error(
                        "invalid_arguments",
                        &e.to_string(),
                        "Pass --limitbreak (or set RUSTSCRAPLING_LIMITBREAK=1) with --profile speed|reliability|low-load|research",
                    )
                })?
        else {
            return Ok(None);
        };
        let runtime = LimitBreakRuntime::load(cfg).map_err(|e| {
            let kind = match e {
                rustscrapling_fetch::LimitBreakError::Proxy(_) => "proxy",
                rustscrapling_fetch::LimitBreakError::ChallengeHook(_) => "plugin",
                _ => "invalid_arguments",
            };
            typed_error(
                kind,
                &e.to_string(),
                "Check LimitBreak configuration, playbooks, and private state file permissions",
            )
        })?;
        Ok(Some(Arc::new(runtime)))
    }
}

pub fn daemon_info(runtime: Option<&LimitBreakRuntime>) -> LimitBreakInfo {
    match runtime {
        Some(lb) => LimitBreakInfo {
            enabled: true,
            profile: Some(lb.profile().as_str().to_owned()),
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
            "enabled": true,
            "profile": lb.profile().as_str(),
        }),
        None => json!({
            "enabled": false,
            "profile": null,
        }),
    }
}
