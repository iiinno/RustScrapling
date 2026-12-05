//! Bundled extensions runtime: profiles, indexed playbooks, native Rust weighted
//! proxy rotation, and on-demand challenge hooks (D-060, D-062, issues #47,
//! #48, #106).
//!
//! Playbooks, the `low-load` / `reliability` / `research` profiles and proxy
//! rotation over a user-supplied pool are standard features (D-062). Only the
//! features that override a site's wishes stay behind LimitBreak
//! (`--limitbreak` / `RUSTSCRAPLING_LIMITBREAK=1`): the `speed` profile, which
//! ignores robots.txt, and `challenge_hook` plugins, which call an external
//! challenge solver. Without LimitBreak those plugins are never loaded.

use crate::plugins::{PlaybookSpec, PluginManifest, PluginRegistry, PluginRequest};
use crate::private_file;
use crate::{FetchError, FetchErrorKind, FetchTier};
use rustscrapling_dom::html5_backend::{parse_html, Html5Options};
use rustscrapling_select::css::css;
use rustscrapling_select::Selection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

pub const LIMITBREAK_ENV: &str = "RUSTSCRAPLING_LIMITBREAK";
pub const LIMITBREAK_PROFILE_ENV: &str = "RUSTSCRAPLING_LIMITBREAK_PROFILE";
pub const LIMITBREAK_DIR_ENV: &str = "RUSTSCRAPLING_LIMITBREAK_DIR";
/// Standard name for the proxy pool rotated by [`WeightedProxyRotator`] (D-062).
pub const PROXIES_ENV: &str = "RUSTSCRAPLING_PROXIES";
pub const LIMITBREAK_PROXIES_ENV: &str = "RUSTSCRAPLING_LIMITBREAK_PROXIES";
pub const LIMITBREAK_PROXIES_FALLBACK_ENV: &str = "LIMITBREAK_PROXIES";
pub const LIMITBREAK_PROXY_STATE_ENV: &str = "LIMITBREAK_PROXY_STATE";

const MAX_PROXY_STATE_BYTES: u64 = 4 * 1024 * 1024;
const COOLDOWN_FAILURE_THRESHOLD: u64 = 3;
const COOLDOWN_SECONDS: f64 = 60.0;

const BUNDLED_PROFILE_SPEED: &str =
    include_str!("../../../extensions/limitbreak/profiles/speed.toml");
const BUNDLED_PROFILE_RELIABILITY: &str =
    include_str!("../../../extensions/limitbreak/profiles/reliability.toml");
const BUNDLED_PROFILE_LOW_LOAD: &str =
    include_str!("../../../extensions/limitbreak/profiles/low-load.toml");
const BUNDLED_PROFILE_RESEARCH: &str =
    include_str!("../../../extensions/limitbreak/profiles/rustxng-research.toml");

const BUNDLED_PLAYBOOK_DOCS_RS: &str =
    include_str!("../../../extensions/limitbreak/playbooks/docs-rs.playbook.json");
const BUNDLED_PLAYBOOK_GITHUB_REPO: &str =
    include_str!("../../../extensions/limitbreak/playbooks/github-repo.playbook.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LimitBreakProfile {
    Speed,
    Reliability,
    LowLoad,
    Research,
}

impl LimitBreakProfile {
    pub fn parse(raw: &str) -> Result<Self, LimitBreakError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "speed" => Ok(Self::Speed),
            "reliability" => Ok(Self::Reliability),
            "low-load" | "low_load" => Ok(Self::LowLoad),
            "research" | "rustxng-research" => Ok(Self::Research),
            other => Err(LimitBreakError::InvalidProfile(format!(
                "unknown LimitBreak profile '{other}' (expected speed, reliability, low-load, or research)"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Speed => "speed",
            Self::Reliability => "reliability",
            Self::LowLoad => "low-load",
            Self::Research => "research",
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            Self::Speed => "speed.toml",
            Self::Reliability => "reliability.toml",
            Self::LowLoad => "low-load.toml",
            Self::Research => "rustxng-research.toml",
        }
    }

    fn bundled_toml(self) -> &'static str {
        match self {
            Self::Speed => BUNDLED_PROFILE_SPEED,
            Self::Reliability => BUNDLED_PROFILE_RELIABILITY,
            Self::LowLoad => BUNDLED_PROFILE_LOW_LOAD,
            Self::Research => BUNDLED_PROFILE_RESEARCH,
        }
    }
}

impl std::fmt::Display for LimitBreakProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileSpec {
    #[serde(default)]
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub delay_ms: Option<u64>,
    #[serde(default)]
    pub obey_robots: Option<bool>,
    #[serde(default)]
    pub auto_throttle: Option<bool>,
    #[serde(default)]
    pub max_blocked_retries: Option<u32>,
    #[serde(default)]
    pub max_urls: Option<usize>,
    #[serde(default)]
    pub tier: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub timeout: Option<u64>,
}

impl ProfileSpec {
    pub fn load_bundled(profile: LimitBreakProfile) -> Result<Self, LimitBreakError> {
        toml::from_str(profile.bundled_toml()).map_err(|e| {
            LimitBreakError::Config(format!("parsing bundled profile {}: {e}", profile.as_str()))
        })
    }

    pub fn load_with_override(
        profile: LimitBreakProfile,
        override_dir: Option<&Path>,
    ) -> Result<Self, LimitBreakError> {
        if let Some(dir) = override_dir {
            let candidate = dir.join("profiles").join(profile.file_name());
            if candidate.is_file() {
                let raw = std::fs::read_to_string(&candidate).map_err(|e| {
                    LimitBreakError::Config(format!("reading {}: {e}", candidate.display()))
                })?;
                return toml::from_str(&raw).map_err(|e| {
                    LimitBreakError::Config(format!("parsing {}: {e}", candidate.display()))
                });
            }
        }
        Self::load_bundled(profile)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitBreakError {
    InvalidSwitch(String),
    InvalidProfile(String),
    Config(String),
    Playbook(String),
    Proxy(String),
    ChallengeHook(String),
}

impl std::fmt::Display for LimitBreakError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidSwitch(msg)
            | Self::InvalidProfile(msg)
            | Self::Config(msg)
            | Self::Playbook(msg)
            | Self::Proxy(msg)
            | Self::ChallengeHook(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for LimitBreakError {}

impl From<LimitBreakError> for FetchError {
    fn from(err: LimitBreakError) -> Self {
        match err {
            LimitBreakError::InvalidSwitch(message)
            | LimitBreakError::InvalidProfile(message)
            | LimitBreakError::Config(message)
            | LimitBreakError::Playbook(message) => FetchError::new(
                FetchErrorKind::InvalidRequest,
                message,
                "Check --limitbreak, --profile, and LimitBreak extension files",
            ),
            LimitBreakError::Proxy(message) => FetchError::new(
                FetchErrorKind::Proxy,
                message,
                "Check LimitBreak proxy list and private proxy state file permissions",
            ),
            LimitBreakError::ChallengeHook(message) => FetchError::new(
                FetchErrorKind::Plugin,
                message,
                "Check the configured challenge_hook plugin and its credentials",
            ),
        }
    }
}

/// Public status summary emitted in JSON outputs and daemon status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitBreakStatus {
    pub enabled: bool,
    pub profile: Option<LimitBreakProfile>,
}

impl LimitBreakStatus {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            profile: None,
        }
    }

    pub fn enabled(profile: LimitBreakProfile) -> Self {
        Self {
            enabled: true,
            profile: Some(profile),
        }
    }
}

/// Per-response JSON receipt emitted under the `"limitbreak"` key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LimitBreakReceipt {
    pub enabled: bool,
    pub profile: Option<LimitBreakProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extracted: Option<BTreeMap<String, String>>,
}

impl LimitBreakReceipt {
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            profile: None,
            playbook: None,
            extracted: None,
        }
    }

    pub fn new(
        status: LimitBreakStatus,
        playbook: Option<String>,
        extracted: BTreeMap<String, String>,
    ) -> Self {
        Self {
            enabled: status.enabled,
            profile: status.profile,
            playbook,
            extracted: if extracted.is_empty() {
                None
            } else {
                Some(extracted)
            },
        }
    }
}

/// Parse `RUSTSCRAPLING_LIMITBREAK` strictly so typos never silently disable or
/// enable the mode.
pub fn parse_env_switch(raw: Option<&str>) -> Result<bool, LimitBreakError> {
    match raw.map(str::trim) {
        None | Some("") => Ok(false),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "0" | "false" | "no" | "off" => Ok(false),
            "1" | "true" | "yes" | "on" => Ok(true),
            other => Err(LimitBreakError::InvalidSwitch(format!(
                "invalid {LIMITBREAK_ENV} value '{other}' (expected 0/1/true/false/on/off)"
            ))),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitBreakConfig {
    /// LimitBreak itself: the `speed` profile and `challenge_hook` plugins.
    pub limitbreak: bool,
    /// Tuning profile; `None` keeps the built-in defaults.
    pub profile: Option<LimitBreakProfile>,
    /// Set only when the caller explicitly chose a profile (CLI `--profile` or
    /// `RUSTSCRAPLING_LIMITBREAK_PROFILE`). `speed`'s `obey_robots = false` is
    /// honoured only when `explicit_profile == Some(LimitBreakProfile::Speed)`.
    pub explicit_profile: Option<LimitBreakProfile>,
    pub extra_dir: Option<PathBuf>,
    pub proxies: Vec<String>,
    pub proxy_state_path: Option<PathBuf>,
    pub load_default_plugin_dirs: bool,
}

impl LimitBreakConfig {
    /// Resolve configuration from CLI flags and environment variables.
    ///
    /// Always succeeds with a configuration unless a flag or variable is
    /// invalid: playbooks, tuning profiles and proxy rotation are standard
    /// (D-062). `--profile speed` ignores robots.txt and is refused unless
    /// LimitBreak is on.
    pub fn from_flags_and_env(
        cli_limitbreak: bool,
        cli_profile: Option<LimitBreakProfile>,
    ) -> Result<Self, LimitBreakError> {
        let env_raw = std::env::var(LIMITBREAK_ENV).ok();
        let env_enabled = parse_env_switch(env_raw.as_deref())?;
        let limitbreak = cli_limitbreak || env_enabled;
        let env_profile = match std::env::var(LIMITBREAK_PROFILE_ENV) {
            Ok(raw) if !raw.trim().is_empty() => Some(LimitBreakProfile::parse(&raw)?),
            _ => None,
        };
        let explicit_profile = cli_profile.or(env_profile);
        let profile = effective_profile(limitbreak, explicit_profile)?;
        let extra_dir = std::env::var(LIMITBREAK_DIR_ENV)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let proxies = parse_env_proxies();
        let proxy_state_path = if proxies.is_empty() {
            None
        } else {
            Some(default_proxy_state_path()?)
        };
        Ok(Self {
            limitbreak,
            profile,
            explicit_profile,
            extra_dir,
            proxies,
            proxy_state_path,
            load_default_plugin_dirs: true,
        })
    }
}

/// The tuning profile a run uses (D-062).
///
/// `speed` ignores robots.txt, so it is refused unless LimitBreak is on. The
/// other profiles are standard. Turning LimitBreak on without a profile keeps
/// its historical `reliability` default (D-060); a standard run without one
/// changes no tuning.
pub fn effective_profile(
    limitbreak: bool,
    explicit: Option<LimitBreakProfile>,
) -> Result<Option<LimitBreakProfile>, LimitBreakError> {
    if explicit == Some(LimitBreakProfile::Speed) && !limitbreak {
        return Err(LimitBreakError::InvalidProfile(
            "--profile speed ignores robots.txt and requires --limitbreak or RUSTSCRAPLING_LIMITBREAK=1".into(),
        ));
    }
    Ok(explicit.or(limitbreak.then_some(LimitBreakProfile::Reliability)))
}

fn parse_env_proxies() -> Vec<String> {
    let raw = std::env::var(PROXIES_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var(LIMITBREAK_PROXIES_ENV)
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .or_else(|| {
            std::env::var(LIMITBREAK_PROXIES_FALLBACK_ENV)
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    match raw {
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect(),
        None => Vec::new(),
    }
}

/// Resolve the private proxy state file path without ever defaulting to `/tmp`
/// (LimitBreak #1).
pub fn default_proxy_state_path() -> Result<PathBuf, LimitBreakError> {
    resolve_proxy_state_path(
        std::env::var(LIMITBREAK_PROXY_STATE_ENV).ok().as_deref(),
        std::env::var("XDG_STATE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    )
}

pub fn resolve_proxy_state_path(
    override_path: Option<&str>,
    xdg_state_home: Option<&str>,
    home: Option<&str>,
) -> Result<PathBuf, LimitBreakError> {
    if let Some(path) = override_path.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    if let Some(xdg) = xdg_state_home.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(xdg)
            .join("limitbreak")
            .join("proxy_state.json"));
    }
    if let Some(home) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("limitbreak")
            .join("proxy_state.json"));
    }
    Err(LimitBreakError::Proxy(
        "cannot determine private proxy state path: set LIMITBREAK_PROXY_STATE, XDG_STATE_HOME, or HOME"
            .into(),
    ))
}

#[derive(Debug, Clone)]
pub struct CompiledPlaybook {
    pub spec: PlaybookSpec,
    pub preferred_tier: Option<FetchTier>,
}

/// Pre-indexed domain matcher for O(1) exact and O(labels) wildcard suffix
/// lookups with zero heap allocations for lowercase hostnames.
#[derive(Debug, Clone, Default)]
pub struct PlaybookIndex {
    entries: Vec<CompiledPlaybook>,
    exact: HashMap<String, usize>,
    suffix: HashMap<String, usize>,
    catch_all: Option<usize>,
}

impl PlaybookIndex {
    pub fn build(playbooks: Vec<PlaybookSpec>) -> Result<Self, LimitBreakError> {
        let mut index = Self::default();
        for spec in playbooks {
            let preferred_tier = parse_preferred_tier(spec.preferred_tier.as_deref(), &spec.id)?;
            let pattern = spec.domain_pattern.trim().to_ascii_lowercase();
            if pattern.is_empty() {
                return Err(LimitBreakError::Playbook(format!(
                    "playbook '{}' has an empty domain_pattern",
                    spec.id
                )));
            }
            let pos = index.entries.len();
            index.entries.push(CompiledPlaybook {
                spec,
                preferred_tier,
            });
            if pattern == "*" {
                index.catch_all.get_or_insert(pos);
            } else if let Some(base) = pattern.strip_prefix("*.") {
                if !base.is_empty() {
                    index.suffix.entry(base.to_owned()).or_insert(pos);
                }
            } else {
                index.exact.entry(pattern).or_insert(pos);
            }
        }
        Ok(index)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Match a hostname against exact, longest wildcard suffix, then `*`.
    pub fn match_host(&self, host: &str) -> Option<&CompiledPlaybook> {
        let trimmed = host.trim().trim_end_matches('.');
        if trimmed.is_empty() {
            return None;
        }
        let normalized: Cow<'_, str> = if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Owned(trimmed.to_ascii_lowercase())
        } else {
            Cow::Borrowed(trimmed)
        };
        let key = normalized.as_ref();
        if let Some(&idx) = self.exact.get(key) {
            return Some(&self.entries[idx]);
        }
        if !self.suffix.is_empty() {
            if let Some(&idx) = self.suffix.get(key) {
                return Some(&self.entries[idx]);
            }
            for (dot, _) in key.match_indices('.') {
                let candidate = &key[dot + 1..];
                if let Some(&idx) = self.suffix.get(candidate) {
                    return Some(&self.entries[idx]);
                }
            }
        }
        self.catch_all.map(|idx| &self.entries[idx])
    }

    pub fn match_url(&self, url: &str) -> Option<&CompiledPlaybook> {
        let parsed = Url::parse(url).ok()?;
        let host = parsed.host_str()?;
        self.match_host(host)
    }
}

fn parse_preferred_tier(
    raw: Option<&str>,
    playbook_id: &str,
) -> Result<Option<FetchTier>, LimitBreakError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match raw.to_ascii_lowercase().as_str() {
        "auto" => Ok(Some(FetchTier::Auto)),
        "http" => Ok(Some(FetchTier::Http)),
        "browser" => Ok(Some(FetchTier::Browser)),
        "headed" => Ok(Some(FetchTier::Headed)),
        other => Err(LimitBreakError::Playbook(format!(
            "playbook '{playbook_id}' has unsupported preferred_tier '{other}'"
        ))),
    }
}

/// Evaluate a playbook's `extract_selectors` against an HTML document.
/// Invalid CSS selectors return a typed error instead of pretending to succeed.
pub fn extract_playbook_selectors(
    spec: &PlaybookSpec,
    html: &str,
) -> Result<BTreeMap<String, String>, LimitBreakError> {
    if spec.extract_selectors.is_empty() {
        return Ok(BTreeMap::new());
    }
    let dom = parse_html(html, &Html5Options::default()).map_err(|err| {
        LimitBreakError::Playbook(format!("playbook '{}' HTML parse failed: {err}", spec.id))
    })?;
    let mut extracted = BTreeMap::new();
    for (field, selector) in &spec.extract_selectors {
        let matches = css(&dom, dom.root, selector).map_err(|err| {
            LimitBreakError::Playbook(format!(
                "playbook '{}' selector '{}' for field '{}' failed: {err}",
                spec.id, selector, field
            ))
        })?;
        let mut parts = Vec::new();
        for selection in matches {
            let text = match selection {
                Selection::Element(id) => dom.text_content(id),
                Selection::Text(value) => value,
            };
            let normalized: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if !normalized.is_empty() {
                parts.push(normalized);
            }
        }
        if !parts.is_empty() {
            extracted.insert(field.clone(), parts.join("\n"));
        }
    }
    Ok(extracted)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProxyStats {
    pub ok: u64,
    pub fail: u64,
    pub ewma_ms: f64,
    pub cooldown_until: f64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxySelection {
    pub selected: String,
    pub ranked: Vec<String>,
}

/// Strip credentials, query strings, and fragments from a proxy URL before
/// storing or reporting it as a key.
pub fn redact_proxy_key(proxy: &str) -> String {
    let Ok(mut parsed) = Url::parse(proxy.trim()) else {
        return proxy.trim().to_owned();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    let mut out = parsed.to_string();
    if out.ends_with('/') && parsed.path() == "/" {
        out.pop();
    }
    out
}

pub fn score_proxy(stats: Option<&ProxyStats>, now_unix_s: f64) -> f64 {
    match stats {
        Some(entry) if entry.cooldown_until > now_unix_s => -1.0,
        Some(entry) => {
            let total = (entry.ok + entry.fail).max(1) as f64;
            (entry.ok as f64 / total) - (entry.ewma_ms / 10_000.0)
        }
        None => 1.0 - (100.0 / 10_000.0),
    }
}

fn now_unix_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Pure-Rust EWMA weighted proxy rotator with `private_file` persistence
/// (`0600`, atomic rename, `O_NOFOLLOW`, never `/tmp`).
#[derive(Debug)]
pub struct WeightedProxyRotator {
    state_path: Option<PathBuf>,
    state: Mutex<BTreeMap<String, ProxyStats>>,
}

impl WeightedProxyRotator {
    pub fn open(state_path: Option<PathBuf>) -> Result<Self, LimitBreakError> {
        let initial = match &state_path {
            Some(path) => load_proxy_state(path)?,
            None => BTreeMap::new(),
        };
        Ok(Self {
            state_path,
            state: Mutex::new(initial),
        })
    }

    pub fn state_path(&self) -> Option<&Path> {
        self.state_path.as_deref()
    }

    pub fn select(&self, proxies: &[String]) -> Result<ProxySelection, LimitBreakError> {
        self.select_at(proxies, now_unix_seconds())
    }

    pub fn select_at(
        &self,
        proxies: &[String],
        now_unix_s: f64,
    ) -> Result<ProxySelection, LimitBreakError> {
        if proxies.is_empty() {
            return Err(LimitBreakError::Proxy("no proxies provided".into()));
        }
        let guard = self
            .state
            .lock()
            .map_err(|_| LimitBreakError::Proxy("proxy rotator state lock poisoned".into()))?;
        let mut scored: Vec<(usize, f64)> = Vec::with_capacity(proxies.len());
        for (idx, proxy) in proxies.iter().enumerate() {
            if proxy.trim().is_empty() {
                return Err(LimitBreakError::Proxy(
                    "proxy list contains an empty entry".into(),
                ));
            }
            let key = redact_proxy_key(proxy);
            let score = score_proxy(guard.get(&key), now_unix_s);
            scored.push((idx, score));
        }
        scored.sort_by(|(idx_a, score_a), (idx_b, score_b)| {
            score_b.total_cmp(score_a).then_with(|| idx_a.cmp(idx_b))
        });
        let ranked: Vec<String> = scored
            .into_iter()
            .map(|(idx, _)| proxies[idx].clone())
            .collect();
        let selected = ranked[0].clone();
        Ok(ProxySelection { selected, ranked })
    }

    pub fn report(
        &self,
        proxy: &str,
        success: bool,
        elapsed_ms: f64,
    ) -> Result<ProxyStats, LimitBreakError> {
        self.report_at(proxy, success, elapsed_ms, now_unix_seconds())
    }

    pub fn report_at(
        &self,
        proxy: &str,
        success: bool,
        elapsed_ms: f64,
        now_unix_s: f64,
    ) -> Result<ProxyStats, LimitBreakError> {
        if proxy.trim().is_empty() {
            return Err(LimitBreakError::Proxy("proxy URL must not be empty".into()));
        }
        let key = redact_proxy_key(proxy);
        let safe_elapsed = if elapsed_ms.is_finite() && elapsed_ms >= 0.0 {
            elapsed_ms
        } else {
            100.0
        };
        let mut guard = self
            .state
            .lock()
            .map_err(|_| LimitBreakError::Proxy("proxy rotator state lock poisoned".into()))?;
        let entry = guard.entry(key).or_insert_with(|| ProxyStats {
            ok: 0,
            fail: 0,
            ewma_ms: safe_elapsed,
            cooldown_until: 0.0,
        });
        if success {
            entry.ok = entry.ok.saturating_add(1);
            entry.cooldown_until = 0.0;
        } else {
            entry.fail = entry.fail.saturating_add(1);
            if entry.fail >= COOLDOWN_FAILURE_THRESHOLD {
                entry.cooldown_until = now_unix_s + COOLDOWN_SECONDS;
            }
        }
        entry.ewma_ms = 0.3 * safe_elapsed + 0.7 * entry.ewma_ms;
        let updated = entry.clone();
        if let Some(path) = &self.state_path {
            persist_proxy_state(path, &guard)?;
        }
        Ok(updated)
    }

    pub fn snapshot(&self) -> Result<BTreeMap<String, ProxyStats>, LimitBreakError> {
        self.state
            .lock()
            .map(|g| g.clone())
            .map_err(|_| LimitBreakError::Proxy("proxy rotator state lock poisoned".into()))
    }
}

fn load_proxy_state(path: &Path) -> Result<BTreeMap<String, ProxyStats>, LimitBreakError> {
    let Some(bytes) = private_file::read_no_follow(path, MAX_PROXY_STATE_BYTES)
        .map_err(LimitBreakError::Proxy)?
    else {
        return Ok(BTreeMap::new());
    };
    serde_json::from_slice(&bytes)
        .map_err(|e| LimitBreakError::Proxy(format!("parsing proxy state {}: {e}", path.display())))
}

fn persist_proxy_state(
    path: &Path,
    state: &BTreeMap<String, ProxyStats>,
) -> Result<(), LimitBreakError> {
    let _lock = private_file::lock_exclusive(path).map_err(LimitBreakError::Proxy)?;
    let bytes = serde_json::to_vec_pretty(state)
        .map_err(|e| LimitBreakError::Proxy(format!("serializing proxy state: {e}")))?;
    private_file::write_atomic(path, &bytes).map_err(LimitBreakError::Proxy)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChallengeResolution {
    pub plugin_id: String,
    pub headers: BTreeMap<String, String>,
    pub html: Option<String>,
}

/// Active LimitBreak runtime shared across requests via `Arc`.
#[derive(Debug)]
pub struct LimitBreakRuntime {
    limitbreak: bool,
    profile: Option<LimitBreakProfile>,
    explicit_profile: Option<LimitBreakProfile>,
    profile_spec: ProfileSpec,
    playbooks: PlaybookIndex,
    registry: PluginRegistry,
    proxies: Vec<String>,
    rotator: WeightedProxyRotator,
    sticky_router: crate::sticky_proxy::StickyProxyRouter,
}

impl LimitBreakRuntime {
    pub fn load(config: LimitBreakConfig) -> Result<Self, LimitBreakError> {
        let profile_spec = match config.profile {
            Some(profile) => ProfileSpec::load_with_override(profile, config.extra_dir.as_deref())?,
            None => ProfileSpec::default(),
        };

        // User-supplied directories load before bundled playbooks so first-wins
        // lets users override built-in playbooks without editing the binary.
        let mut registry = PluginRegistry::default();
        if let Some(dir) = &config.extra_dir {
            registry.load_into(dir).map_err(LimitBreakError::Config)?;
        }
        if config.load_default_plugin_dirs {
            let discovered = PluginRegistry::discover_default().map_err(LimitBreakError::Config)?;
            for plugin in discovered.plugins {
                if !registry.plugins.iter().any(|p| p.id == plugin.id) {
                    registry.plugins.push(plugin);
                }
            }
            for pb in discovered.playbooks {
                if !registry.playbooks.iter().any(|p| p.id == pb.id) {
                    registry.playbooks.push(pb);
                }
            }
        }
        for raw in [
            BUNDLED_PLAYBOOK_DOCS_RS,
            BUNDLED_PLAYBOOK_GITHUB_REPO,
            crate::playbook::BUNDLED_PLAYBOOK_REDDIT,
            crate::playbook::BUNDLED_PLAYBOOK_YOUTUBE,
            crate::playbook::BUNDLED_PLAYBOOK_YOUTU_BE,
            crate::playbook::BUNDLED_PLAYBOOK_HACKER_NEWS,
        ] {
            let pb: PlaybookSpec = serde_json::from_str(raw)
                .map_err(|e| LimitBreakError::Playbook(format!("parsing bundled playbook: {e}")))?;
            if !registry
                .playbooks
                .iter()
                .any(|existing| existing.id == pb.id)
            {
                registry.playbooks.push(pb);
            }
        }

        if !config.limitbreak {
            // Executable plugins (challenge hooks) are LimitBreak-only (D-062):
            // a standard run keeps the playbooks and never loads a plugin.
            registry.plugins.clear();
        }
        let playbooks = PlaybookIndex::build(registry.playbooks.clone())?;
        let rotator = WeightedProxyRotator::open(config.proxy_state_path)?;
        let sticky_router = crate::sticky_proxy::StickyProxyRouter::from_env();

        Ok(Self {
            limitbreak: config.limitbreak,
            profile: config.profile,
            explicit_profile: config.explicit_profile,
            profile_spec,
            playbooks,
            registry,
            proxies: config.proxies,
            rotator,
            sticky_router,
        })
    }

    /// Override the on-demand sticky residential proxy router (#69).
    pub fn with_sticky_router(mut self, router: crate::sticky_proxy::StickyProxyRouter) -> Self {
        self.sticky_router = router;
        self
    }

    /// Two-class `Direct` vs `StickyResidential` proxy router (#69).
    pub fn sticky_router(&self) -> &crate::sticky_proxy::StickyProxyRouter {
        &self.sticky_router
    }

    /// Whether LimitBreak itself (speed profile, challenge hooks) is on.
    pub fn limitbreak_enabled(&self) -> bool {
        self.limitbreak
    }

    /// The tuning profile in effect, if any.
    pub fn profile(&self) -> Option<LimitBreakProfile> {
        self.profile
    }

    pub fn explicit_profile(&self) -> Option<LimitBreakProfile> {
        self.explicit_profile
    }

    pub fn profile_spec(&self) -> &ProfileSpec {
        &self.profile_spec
    }

    /// `speed` sets `obey_robots = false`, but only when the caller explicitly
    /// picked `--profile speed` (or `RUSTSCRAPLING_LIMITBREAK_PROFILE=speed`).
    pub fn effective_obey_robots(&self) -> Option<bool> {
        match self.profile_spec.obey_robots {
            Some(false) => {
                if self.explicit_profile == Some(LimitBreakProfile::Speed) {
                    Some(false)
                } else {
                    Some(true)
                }
            }
            other => other,
        }
    }

    pub fn status(&self) -> LimitBreakStatus {
        LimitBreakStatus {
            enabled: self.limitbreak,
            profile: self.profile,
        }
    }

    pub fn playbooks(&self) -> &PlaybookIndex {
        &self.playbooks
    }

    pub fn match_playbook_host(&self, host: &str) -> Option<&CompiledPlaybook> {
        self.playbooks.match_host(host)
    }

    pub fn match_playbook_url(&self, url: &str) -> Option<&CompiledPlaybook> {
        self.playbooks.match_url(url)
    }

    pub fn extract_for_url(
        &self,
        url: &str,
        html: &str,
    ) -> Result<LimitBreakReceipt, LimitBreakError> {
        match self.match_playbook_url(url) {
            Some(pb) => {
                let extracted = extract_playbook_selectors(&pb.spec, html)?;
                Ok(LimitBreakReceipt::new(
                    self.status(),
                    Some(pb.spec.id.clone()),
                    extracted,
                ))
            }
            None => Ok(LimitBreakReceipt::new(self.status(), None, BTreeMap::new())),
        }
    }

    pub fn proxies(&self) -> &[String] {
        &self.proxies
    }

    pub fn rotator(&self) -> &WeightedProxyRotator {
        &self.rotator
    }

    pub fn select_proxy(&self) -> Result<Option<ProxySelection>, LimitBreakError> {
        if self.proxies.is_empty() {
            return Ok(None);
        }
        self.rotator.select(&self.proxies).map(Some)
    }

    pub fn report_proxy(
        &self,
        proxy: &str,
        success: bool,
        elapsed_ms: f64,
    ) -> Result<ProxyStats, LimitBreakError> {
        self.rotator.report(proxy, success, elapsed_ms)
    }

    pub fn challenge_hook(&self) -> Option<&PluginManifest> {
        self.registry
            .plugins_with_capability("challenge_hook")
            .into_iter()
            .next()
    }

    /// Invoke an enabled `challenge_hook` plugin when a challenge has been
    /// detected. Returns `Ok(None)` when no challenge hook is enabled; any hook
    /// error or empty payload returns a typed error (never a fake success).
    pub fn invoke_challenge_hook(
        &self,
        url: &str,
        status: Option<u16>,
        tier: FetchTier,
    ) -> Result<Option<ChallengeResolution>, LimitBreakError> {
        let Some(plugin) = self.challenge_hook() else {
            return Ok(None);
        };
        let req = PluginRequest::new(
            "solve",
            json!({
                "url": url,
                "status": status,
                "tier": tier,
            }),
        );
        let resp = self
            .registry
            .invoke_plugin(&plugin.id, &req)
            .map_err(|err| {
                LimitBreakError::ChallengeHook(format!(
                    "challenge hook '{}' execution failed: {err}",
                    plugin.id
                ))
            })?;
        if !resp.ok {
            let reason = resp
                .error
                .unwrap_or_else(|| "plugin returned ok=false".into());
            return Err(LimitBreakError::ChallengeHook(format!(
                "challenge hook '{}' failed: {reason}",
                plugin.id
            )));
        }
        parse_challenge_resolution(&plugin.id, &resp.data).map(Some)
    }
}

fn parse_challenge_resolution(
    plugin_id: &str,
    data: &Value,
) -> Result<ChallengeResolution, LimitBreakError> {
    let mut headers = BTreeMap::new();
    if let Some(map) = data.get("headers").and_then(Value::as_object) {
        for (k, v) in map {
            if let Some(val) = v.as_str() {
                headers.insert(k.clone(), val.to_owned());
            }
        }
    }
    if let Some(ua) = data.get("user_agent").and_then(Value::as_str) {
        if !ua.trim().is_empty() {
            headers.insert("User-Agent".into(), ua.to_owned());
        }
    }
    if let Some(cookies) = data.get("cookies") {
        let cookie_header = match cookies {
            Value::String(raw) if !raw.trim().is_empty() => Some(raw.trim().to_owned()),
            Value::Object(map) => {
                let pairs: Vec<String> = map
                    .iter()
                    .filter_map(|(k, v)| v.as_str().map(|val| format!("{k}={val}")))
                    .collect();
                if pairs.is_empty() {
                    None
                } else {
                    Some(pairs.join("; "))
                }
            }
            Value::Array(items) => {
                let pairs: Vec<String> = items
                    .iter()
                    .filter_map(|item| {
                        let name = item.get("name")?.as_str()?;
                        let value = item.get("value")?.as_str()?;
                        Some(format!("{name}={value}"))
                    })
                    .collect();
                if pairs.is_empty() {
                    None
                } else {
                    Some(pairs.join("; "))
                }
            }
            _ => None,
        };
        if let Some(cookie_header) = cookie_header {
            headers.insert("Cookie".into(), cookie_header);
        }
    }
    let html = data
        .get("html")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    if headers.is_empty() && html.is_none() {
        return Err(LimitBreakError::ChallengeHook(format!(
            "challenge hook '{plugin_id}' returned ok without headers, cookies, or html"
        )));
    }
    Ok(ChallengeResolution {
        plugin_id: plugin_id.to_owned(),
        headers,
        html,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rustscrapling-limitbreak-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn bundled_profiles_parse_and_speed_obey_robots_requires_explicit_selection() {
        for profile in [
            LimitBreakProfile::Speed,
            LimitBreakProfile::Reliability,
            LimitBreakProfile::LowLoad,
            LimitBreakProfile::Research,
        ] {
            let spec = ProfileSpec::load_bundled(profile).unwrap();
            assert!(spec.concurrency.unwrap_or(0) > 0, "{profile}");
        }

        let explicit_speed = LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Speed),
            explicit_profile: Some(LimitBreakProfile::Speed),
            extra_dir: None,
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap();
        assert_eq!(explicit_speed.effective_obey_robots(), Some(false));

        let implicit_speed = LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Speed),
            explicit_profile: None,
            extra_dir: None,
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap();
        assert_eq!(implicit_speed.effective_obey_robots(), Some(true));

        let default_rel = LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Reliability),
            explicit_profile: None,
            extra_dir: None,
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap();
        assert_eq!(default_rel.effective_obey_robots(), Some(true));
        assert_eq!(default_rel.profile_spec().max_blocked_retries, Some(3));
    }

    #[test]
    fn only_speed_needs_limitbreak_and_standard_runs_keep_default_tuning() {
        for profile in [
            LimitBreakProfile::LowLoad,
            LimitBreakProfile::Reliability,
            LimitBreakProfile::Research,
        ] {
            assert_eq!(effective_profile(false, Some(profile)), Ok(Some(profile)));
        }
        assert!(matches!(
            effective_profile(false, Some(LimitBreakProfile::Speed)),
            Err(LimitBreakError::InvalidProfile(_))
        ));
        assert_eq!(
            effective_profile(true, Some(LimitBreakProfile::Speed)),
            Ok(Some(LimitBreakProfile::Speed))
        );
        assert_eq!(effective_profile(false, None), Ok(None));
        assert_eq!(
            effective_profile(true, None),
            Ok(Some(LimitBreakProfile::Reliability))
        );

        let standard = LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: false,
            profile: None,
            explicit_profile: None,
            extra_dir: None,
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap();
        assert!(!standard.limitbreak_enabled());
        assert_eq!(standard.profile(), None);
        assert_eq!(standard.profile_spec(), &ProfileSpec::default());
        assert_eq!(standard.effective_obey_robots(), None);
        assert_eq!(standard.status(), LimitBreakStatus::disabled());
        // The bundled playbooks are standard.
        assert_eq!(
            standard
                .match_playbook_host("docs.rs")
                .map(|pb| pb.spec.id.as_str()),
            Some("docs-rs")
        );
    }

    #[test]
    fn playbook_index_matches_exact_wildcard_and_catch_all_with_specificity() {
        let index = PlaybookIndex::build(vec![
            PlaybookSpec {
                contract_version: 1,
                id: "catch".into(),
                domain_pattern: "*".into(),
                preferred_tier: Some("auto".into()),
                wait_selector: None,
                headers: BTreeMap::new(),
                extract_selectors: BTreeMap::new(),
                alternates: Vec::new(),
                consent_selectors: Vec::new(),
                expand_selectors: Vec::new(),
                scroll: None,
                auth: None,
            },
            PlaybookSpec {
                contract_version: 1,
                id: "wildcard-root".into(),
                domain_pattern: "*.example.test".into(),
                preferred_tier: Some("browser".into()),
                wait_selector: Some("main".into()),
                headers: BTreeMap::new(),
                extract_selectors: BTreeMap::new(),
                alternates: Vec::new(),
                consent_selectors: Vec::new(),
                expand_selectors: Vec::new(),
                scroll: None,
                auth: None,
            },
            PlaybookSpec {
                contract_version: 1,
                id: "wildcard-sub".into(),
                domain_pattern: "*.api.example.test".into(),
                preferred_tier: Some("http".into()),
                wait_selector: None,
                headers: BTreeMap::new(),
                extract_selectors: BTreeMap::new(),
                alternates: Vec::new(),
                consent_selectors: Vec::new(),
                expand_selectors: Vec::new(),
                scroll: None,
                auth: None,
            },
            PlaybookSpec {
                contract_version: 1,
                id: "exact".into(),
                domain_pattern: "docs.example.test".into(),
                preferred_tier: Some("http".into()),
                wait_selector: None,
                headers: BTreeMap::new(),
                extract_selectors: BTreeMap::from([("title".into(), "h1".into())]),
                alternates: Vec::new(),
                consent_selectors: Vec::new(),
                expand_selectors: Vec::new(),
                scroll: None,
                auth: None,
            },
        ])
        .unwrap();

        assert_eq!(
            index.match_host("docs.example.test").unwrap().spec.id,
            "exact"
        );
        assert_eq!(
            index.match_host("DOCS.EXAMPLE.TEST").unwrap().spec.id,
            "exact"
        );
        assert_eq!(
            index.match_host("v1.api.example.test").unwrap().spec.id,
            "wildcard-sub"
        );
        assert_eq!(
            index.match_host("blog.example.test").unwrap().spec.id,
            "wildcard-root"
        );
        assert_eq!(
            index.match_host("example.test").unwrap().spec.id,
            "wildcard-root"
        );
        assert_eq!(index.match_host("other.invalid").unwrap().spec.id, "catch");
    }

    #[test]
    fn playbook_selector_extraction_returns_fields_and_errors_on_invalid_css() {
        let html = "<html><body><h1 class=\"fqn\">crate serde</h1><div id=\"main-content\"><p>Fast   serialization.</p></div></body></html>";
        let lb = LimitBreakRuntime::load(LimitBreakConfig {
            limitbreak: true,
            profile: Some(LimitBreakProfile::Reliability),
            explicit_profile: None,
            extra_dir: None,
            proxies: Vec::new(),
            proxy_state_path: None,
            load_default_plugin_dirs: false,
        })
        .unwrap();
        let receipt = lb
            .extract_for_url("https://docs.rs/serde/latest/serde/", html)
            .unwrap();
        assert_eq!(receipt.playbook.as_deref(), Some("docs-rs"));
        let fields = receipt.extracted.unwrap();
        assert_eq!(fields.get("title").map(String::as_str), Some("crate serde"));
        assert_eq!(
            fields.get("content").map(String::as_str),
            Some("Fast serialization.")
        );

        let bad = PlaybookSpec {
            contract_version: 1,
            id: "broken".into(),
            domain_pattern: "broken.test".into(),
            preferred_tier: None,
            wait_selector: None,
            headers: BTreeMap::new(),
            extract_selectors: BTreeMap::from([("x".into(), "[[[invalid".into())]),
            alternates: Vec::new(),
            consent_selectors: Vec::new(),
            expand_selectors: Vec::new(),
            scroll: None,
            auth: None,
        };
        assert!(extract_playbook_selectors(&bad, html).is_err());
    }

    #[test]
    fn weighted_proxy_rotator_scores_cools_down_redacts_and_uses_private_file() {
        let dir = scratch("proxy-rotator");
        let state_path = dir.join("proxy_state.json");
        let rotator = WeightedProxyRotator::open(Some(state_path.clone())).unwrap();
        let proxies = vec![
            "http://alice:supersecret@proxy1.test:8080".to_string(),
            "http://bob:othersecret@proxy2.test:8080".to_string(),
        ];

        // Report slow/failing outcomes on proxy1 and fast success on proxy2.
        rotator
            .report_at(&proxies[0], false, 800.0, 1000.0)
            .unwrap();
        rotator
            .report_at(&proxies[0], false, 900.0, 1001.0)
            .unwrap();
        rotator
            .report_at(&proxies[0], false, 950.0, 1002.0)
            .unwrap();
        rotator.report_at(&proxies[1], true, 25.0, 1003.0).unwrap();

        let selected = rotator.select_at(&proxies, 1010.0).unwrap();
        assert_eq!(selected.selected, proxies[1]);
        assert_eq!(
            selected.ranked,
            vec![proxies[1].clone(), proxies[0].clone()]
        );

        // State file must never store proxy credentials and must be 0600 on Unix.
        let disk = std::fs::read_to_string(&state_path).unwrap();
        assert!(!disk.contains("supersecret"), "{disk}");
        assert!(!disk.contains("othersecret"), "{disk}");
        assert!(disk.contains("http://proxy1.test:8080"), "{disk}");
        assert!(disk.contains("http://proxy2.test:8080"), "{disk}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&state_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        // Reloading from disk preserves scores.
        let reopened = WeightedProxyRotator::open(Some(state_path.clone())).unwrap();
        assert_eq!(
            reopened.select_at(&proxies, 1010.0).unwrap().selected,
            proxies[1]
        );

        // Recovery clears cooldown on success.
        reopened.report_at(&proxies[0], true, 10.0, 1020.0).unwrap();
        assert_eq!(
            reopened.snapshot().unwrap()["http://proxy1.test:8080"].cooldown_until,
            0.0
        );

        // Empty proxy list is a typed error.
        assert!(matches!(
            reopened.select(&[]),
            Err(LimitBreakError::Proxy(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn proxy_rotator_refuses_symlink_state_file() {
        let dir = scratch("proxy-symlink");
        let target = dir.join("real.json");
        std::fs::write(&target, "{}").unwrap();
        let link = dir.join("state.json");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let err = WeightedProxyRotator::open(Some(link)).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_proxy_state_path_uses_xdg_or_home_and_never_tmp() {
        let xdg = resolve_proxy_state_path(None, Some("/home/u/.state"), Some("/home/u")).unwrap();
        assert_eq!(
            xdg,
            PathBuf::from("/home/u/.state/limitbreak/proxy_state.json")
        );
        let home = resolve_proxy_state_path(None, None, Some("/home/u")).unwrap();
        assert_eq!(
            home,
            PathBuf::from("/home/u/.local/state/limitbreak/proxy_state.json")
        );
        assert!(!home.starts_with("/tmp"));
        assert!(resolve_proxy_state_path(None, None, None).is_err());
    }

    #[test]
    fn env_switch_parses_strictly() {
        assert!(!parse_env_switch(None).unwrap());
        assert!(!parse_env_switch(Some("")).unwrap());
        assert!(!parse_env_switch(Some("0")).unwrap());
        assert!(!parse_env_switch(Some("false")).unwrap());
        assert!(parse_env_switch(Some("1")).unwrap());
        assert!(parse_env_switch(Some("true")).unwrap());
        assert!(parse_env_switch(Some("on")).unwrap());
        assert!(parse_env_switch(Some("maybe")).is_err());
    }
}
