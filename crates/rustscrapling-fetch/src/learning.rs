//! Persistent domain-level acquisition tier learning (§4.3) and per-request
//! outcome telemetry (Issue #68).
//!
//! Tracks per-domain, per-tier attempt/success/failure counts, EWMA latency,
//! browser-to-HTTP session handoff outcomes, and bounded per-request telemetry
//! (domain, tier/arm, elapsed_ms, content_chars, block_kind, success,
//! timestamp). Persists optionally to SQLite and supports portable domain-only
//! JSON export/import (strictly excluding URLs and page bodies).

use crate::{
    content_text_len, domain, FallbackNote, FetchError, FetchErrorKind, FetchResponse, FetchTier,
    Fetcher, IpFamily, Learned,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Default maximum number of per-request telemetry rows retained in SQLite.
pub const DEFAULT_MAX_TELEMETRY_ROWS: usize = 50_000;

/// Real acquisition engines modeled as bandit arms (Issue #68, D-041).
///
/// Only engines that actually exist in RustScrapling are represented:
/// - `Http`: direct pooled HTTP client
/// - `Obscura`: default headless browser engine
/// - `Chrome`: Cloudflare-only browser engine (D-041)
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BanditArm {
    Http,
    Obscura,
    Chrome,
}

impl BanditArm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Obscura => "obscura",
            Self::Chrome => "chrome",
        }
    }

    pub fn from_label(s: &str) -> Option<Self> {
        match s {
            "http" => Some(Self::Http),
            "obscura" => Some(Self::Obscura),
            "chrome" => Some(Self::Chrome),
            _ => None,
        }
    }

    /// Whether this arm is permitted for a host under D-041.
    ///
    /// Chrome is strictly restricted to Cloudflare-challenged hosts.
    #[inline]
    pub fn allowed_for_host(self, is_cloudflare_host: bool) -> bool {
        match self {
            Self::Http | Self::Obscura => true,
            Self::Chrome => is_cloudflare_host,
        }
    }

    /// Eligible arms for a host under D-041.
    ///
    /// Non-Cloudflare hosts never receive `BanditArm::Chrome`.
    #[inline]
    pub fn eligible_arms(is_cloudflare_host: bool) -> &'static [BanditArm] {
        if is_cloudflare_host {
            &[BanditArm::Http, BanditArm::Obscura, BanditArm::Chrome]
        } else {
            &[BanditArm::Http, BanditArm::Obscura]
        }
    }

    /// Infer the executed arm from the tier, response protocol note, and
    /// whether a Cloudflare challenge was observed (D-041, D-044).
    pub fn from_tier_and_protocol(
        tier: FetchTier,
        protocol: Option<&str>,
        is_cloudflare: bool,
    ) -> Self {
        match tier {
            FetchTier::Http | FetchTier::Auto => Self::Http,
            FetchTier::Headed => {
                if is_cloudflare {
                    Self::Chrome
                } else {
                    Self::Obscura
                }
            }
            FetchTier::Browser => {
                let fallback_is_chrome = protocol
                    .and_then(FallbackNote::from_protocol)
                    .is_some_and(|note| note.browser.eq_ignore_ascii_case("chrome"));
                if is_cloudflare || fallback_is_chrome {
                    Self::Chrome
                } else {
                    Self::Obscura
                }
            }
        }
    }
}

/// Classification of why a request was blocked, thinned, or failed.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    None,
    CloudflareChallenge,
    BotInterstitial,
    HttpRefusal,
    ThinContent,
    Timeout,
    Transport,
    Other,
}

impl BlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CloudflareChallenge => "cloudflare_challenge",
            Self::BotInterstitial => "bot_interstitial",
            Self::HttpRefusal => "http_refusal",
            Self::ThinContent => "thin_content",
            Self::Timeout => "timeout",
            Self::Transport => "transport",
            Self::Other => "other",
        }
    }

    pub fn from_label(s: &str) -> Self {
        match s {
            "" | "none" => Self::None,
            "cloudflare_challenge" => Self::CloudflareChallenge,
            "bot_interstitial" => Self::BotInterstitial,
            "http_refusal" => Self::HttpRefusal,
            "thin_content" => Self::ThinContent,
            "timeout" => Self::Timeout,
            "transport" => Self::Transport,
            _ => Self::Other,
        }
    }

    #[inline]
    pub fn is_cloudflare(self) -> bool {
        matches!(self, Self::CloudflareChallenge)
    }

    /// Classify a [`FetchError`] into a telemetry [`BlockKind`].
    pub fn from_fetch_error(err: &FetchError, cloudflare: bool) -> Self {
        if cloudflare {
            return Self::CloudflareChallenge;
        }
        match err.kind {
            FetchErrorKind::Blocked => {
                let msg = err.message.to_ascii_lowercase();
                if msg.contains("bot check") {
                    Self::BotInterstitial
                } else if msg.contains("challenge") {
                    Self::CloudflareChallenge
                } else {
                    Self::HttpRefusal
                }
            }
            FetchErrorKind::NeedsRendering
            | FetchErrorKind::Empty
            | FetchErrorKind::RenderFailed => Self::ThinContent,
            FetchErrorKind::Timeout => Self::Timeout,
            FetchErrorKind::Dns
            | FetchErrorKind::Tls
            | FetchErrorKind::TlsHandshake
            | FetchErrorKind::ConnectionRefused
            | FetchErrorKind::ConnectionReset
            | FetchErrorKind::UnexpectedEof
            | FetchErrorKind::Proxy
            | FetchErrorKind::Transport
            | FetchErrorKind::Browser
            | FetchErrorKind::BrowserUnavailable
            | FetchErrorKind::BrowserSandboxUnavailable => Self::Transport,
            _ => Self::Other,
        }
    }
}

/// Per-request outcome telemetry persisted in the SQLite learning store (Issue #68).
///
/// Strictly domain-scoped: never stores full URLs, query strings, or page bodies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RequestOutcome {
    pub domain: String,
    pub tier: FetchTier,
    pub arm: BanditArm,
    pub elapsed_ms: u64,
    pub content_chars: u64,
    pub block_kind: BlockKind,
    pub success: bool,
    pub recorded_at_unix_ms: u64,
}

impl RequestOutcome {
    /// Compute the bandit reward for this single request using `config`.
    #[inline]
    pub fn reward(&self, config: &RewardConfig) -> f64 {
        compute_reward(self, config)
    }

    /// Compute the bandit reward using [`RewardConfig::default`].
    #[inline]
    pub fn default_reward(&self) -> f64 {
        compute_reward(self, &RewardConfig::default())
    }
}

/// Parameters for computing a single-request bandit reward:
/// `reward = success * content_score - latency_penalty`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct RewardConfig {
    /// Extracted/visible character count at which `content_score` saturates to 1.0.
    pub target_content_chars: u64,
    /// Latency penalty subtracted per second of elapsed time.
    pub latency_penalty_per_sec: f64,
    /// Upper bound on the latency penalty so extreme outliers remain bounded.
    pub max_latency_penalty: f64,
}

impl Default for RewardConfig {
    fn default() -> Self {
        Self {
            target_content_chars: 2_000,
            latency_penalty_per_sec: 0.05,
            max_latency_penalty: 1.0,
        }
    }
}

/// Compute a single-request reward: `success * content_score - latency_penalty`.
///
/// A failed request (`success == false`) always receives zero content credit,
/// so its reward is strictly `<= 0.0`.
pub fn compute_reward(outcome: &RequestOutcome, config: &RewardConfig) -> f64 {
    let target = config.target_content_chars.max(1) as f64;
    let content_score = if outcome.success {
        (outcome.content_chars as f64 / target).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let latency_s = outcome.elapsed_ms as f64 / 1000.0;
    let max_penalty = config.max_latency_penalty.max(0.0);
    let penalty_rate = config.latency_penalty_per_sec.max(0.0);
    let latency_penalty = (latency_s * penalty_rate).clamp(0.0, max_penalty);
    content_score - latency_penalty
}

/// Aggregated telemetry and reward summary for one `(domain, arm)` pair.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArmSummary {
    pub domain: String,
    pub arm: BanditArm,
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub cloudflare_blocks: u64,
    pub avg_elapsed_ms: f64,
    pub avg_content_chars: f64,
    pub mean_reward: f64,
    pub total_reward: f64,
    pub last_recorded_at_unix_ms: u64,
}

impl ArmSummary {
    #[inline]
    pub fn success_rate(&self) -> f64 {
        self.successes as f64 / self.attempts.max(1) as f64
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TierStats {
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub total_elapsed_ms: u64,
    pub ewma_elapsed_ms: f64,
    pub last_elapsed_ms: u64,
    pub handoff_successes: u64,
    pub handoff_failures: u64,
    pub updated_at_unix_ms: u64,
}

impl TierStats {
    pub fn record(&mut self, success: bool, elapsed_ms: u64, now_unix_ms: u64) {
        self.attempts = self.attempts.saturating_add(1);
        if success {
            self.successes = self.successes.saturating_add(1);
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        self.total_elapsed_ms = self.total_elapsed_ms.saturating_add(elapsed_ms);
        self.last_elapsed_ms = elapsed_ms;
        if self.attempts == 1 {
            self.ewma_elapsed_ms = elapsed_ms as f64;
        } else {
            // alpha = 0.3 for responsive latency adaptation
            self.ewma_elapsed_ms = 0.3 * (elapsed_ms as f64) + 0.7 * self.ewma_elapsed_ms;
        }
        self.updated_at_unix_ms = now_unix_ms;
    }

    pub fn record_handoff(&mut self, success: bool, now_unix_ms: u64) {
        if success {
            self.handoff_successes = self.handoff_successes.saturating_add(1);
        } else {
            self.handoff_failures = self.handoff_failures.saturating_add(1);
        }
        self.updated_at_unix_ms = now_unix_ms;
    }

    #[inline]
    pub fn avg_elapsed_ms(&self) -> u64 {
        self.total_elapsed_ms / self.attempts.max(1)
    }

    #[inline]
    pub fn success_rate(&self) -> f64 {
        self.successes as f64 / self.attempts.max(1) as f64
    }

    /// Composite score balancing reliability and speed (higher is better).
    #[inline]
    pub fn score(&self) -> f64 {
        if self.successes == 0 {
            return f64::NEG_INFINITY;
        }
        let latency_s = if self.ewma_elapsed_ms > 0.0 {
            self.ewma_elapsed_ms / 1000.0
        } else {
            self.avg_elapsed_ms() as f64 / 1000.0
        };
        let speed_penalty = latency_s * 0.05;
        self.success_rate() - speed_penalty
    }
}

/// Per-host homepage warmup preference derived from observed warmup outcomes
/// (Issue #131).
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WarmupPreference {
    /// No learned preference yet; reactively warm up on deep-page block/empty.
    Unknown,
    /// Homepage warmup succeeded for this host; proactively warm up before deep-page fetches.
    PreferWarmup,
    /// Homepage warmup failed for this host; skip warmup on deep-page block/empty.
    SkipWarmup,
}

/// Per-host homepage warmup outcome statistics persisted in [`LearningStore`]
/// (Issue #131).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WarmupStats {
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub updated_at_unix_ms: u64,
}

impl WarmupStats {
    pub fn record(&mut self, success: bool, now_unix_ms: u64) {
        self.attempts = self.attempts.saturating_add(1);
        if success {
            self.successes = self.successes.saturating_add(1);
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        self.updated_at_unix_ms = now_unix_ms;
    }

    #[inline]
    pub fn preference(&self) -> WarmupPreference {
        if self.attempts == 0 {
            WarmupPreference::Unknown
        } else if self.successes > 0 && self.successes >= self.failures {
            WarmupPreference::PreferWarmup
        } else {
            WarmupPreference::SkipWarmup
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AlternateStats {
    pub attempts: u64,
    pub successes: u64,
    pub failures: u64,
    pub total_elapsed_ms: u64,
    pub updated_at_unix_ms: u64,
}

impl AlternateStats {
    pub fn record(&mut self, success: bool, elapsed_ms: u64, now_ms: u64) {
        self.attempts = self.attempts.saturating_add(1);
        if success {
            self.successes = self.successes.saturating_add(1);
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        self.total_elapsed_ms = self.total_elapsed_ms.saturating_add(elapsed_ms);
        self.updated_at_unix_ms = now_ms;
    }

    pub fn avg_elapsed_ms(&self) -> u64 {
        self.total_elapsed_ms
            .checked_div(self.attempts)
            .unwrap_or(0)
    }

    pub fn success_rate(&self) -> f64 {
        if self.attempts == 0 {
            0.0
        } else {
            self.successes as f64 / self.attempts as f64
        }
    }
}

pub(crate) fn best_alternate_id(alternates: &BTreeMap<String, AlternateStats>) -> Option<String> {
    alternates
        .iter()
        .filter(|(_, st)| st.successes > 0 && st.success_rate() >= 0.5)
        .max_by(|(id_a, a), (id_b, b)| {
            a.success_rate()
                .partial_cmp(&b.success_rate())
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.successes.cmp(&b.successes))
                .then_with(|| b.avg_elapsed_ms().cmp(&a.avg_elapsed_ms()))
                .then_with(|| id_b.cmp(id_a))
        })
        .map(|(id, _)| id.clone())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LearnedExport {
    pub schema_version: u32,
    /// Domain-only tier statistics (never contains URLs, query strings, or page bodies).
    pub domains: BTreeMap<String, BTreeMap<FetchTier, TierStats>>,
    /// Domain-only homepage warmup statistics (never contains URLs or page bodies).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub warmup_domains: BTreeMap<String, WarmupStats>,
    /// Domain-only preferred IP address family learned from dual-stack failover (Issue #135).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub ip_families: BTreeMap<String, IpFamily>,
    /// Per-host alternate endpoint statistics (Issue #132).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub alternates: BTreeMap<String, BTreeMap<String, AlternateStats>>,
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn tier_to_str(t: FetchTier) -> &'static str {
    match t {
        FetchTier::Auto => "auto",
        FetchTier::Http => "http",
        FetchTier::Browser => "browser",
        FetchTier::Headed => "headed",
    }
}

fn str_to_tier(s: &str) -> Option<FetchTier> {
    match s {
        "auto" => Some(FetchTier::Auto),
        "http" => Some(FetchTier::Http),
        "browser" => Some(FetchTier::Browser),
        "headed" => Some(FetchTier::Headed),
        _ => None,
    }
}

/// SQLite-backed persistent store for domain tier statistics and per-request telemetry.
pub struct LearningStore {
    conn: Connection,
    max_telemetry_rows: usize,
}

impl LearningStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_with_max_telemetry(path, DEFAULT_MAX_TELEMETRY_ROWS)
    }

    pub fn open_with_max_telemetry(path: &Path, max_telemetry_rows: usize) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating learning DB dir: {e}"))?;
            }
        }
        let conn = Connection::open(path)
            .map_err(|e| format!("opening learning DB {}: {e}", path.display()))?;
        Self::migrate(&conn)?;
        Ok(Self {
            conn,
            max_telemetry_rows,
        })
    }

    pub fn with_max_telemetry_rows(mut self, max_telemetry_rows: usize) -> Self {
        self.max_telemetry_rows = max_telemetry_rows;
        self
    }

    /// Idempotent schema initialization and backward-compatible migration for
    /// pre-existing learning databases.
    fn migrate(conn: &Connection) -> Result<(), String> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tier_learning (
                domain TEXT NOT NULL,
                tier TEXT NOT NULL,
                attempts INTEGER NOT NULL,
                successes INTEGER NOT NULL,
                failures INTEGER NOT NULL,
                total_elapsed_ms INTEGER NOT NULL,
                ewma_elapsed_ms REAL NOT NULL,
                last_elapsed_ms INTEGER NOT NULL,
                handoff_successes INTEGER NOT NULL DEFAULT 0,
                handoff_failures INTEGER NOT NULL DEFAULT 0,
                updated_at_unix_ms INTEGER NOT NULL,
                PRIMARY KEY (domain, tier)
            );
            CREATE TABLE IF NOT EXISTS request_telemetry (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                domain TEXT NOT NULL,
                tier TEXT NOT NULL,
                arm TEXT NOT NULL,
                elapsed_ms INTEGER NOT NULL,
                content_chars INTEGER NOT NULL,
                block_kind TEXT NOT NULL,
                success INTEGER NOT NULL,
                recorded_at_unix_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_request_telemetry_domain_arm
                ON request_telemetry (domain, arm, recorded_at_unix_ms DESC);
            CREATE INDEX IF NOT EXISTS idx_request_telemetry_recorded_at
                ON request_telemetry (recorded_at_unix_ms ASC, id ASC);
            CREATE TABLE IF NOT EXISTS host_warmup_learning (
                domain TEXT NOT NULL PRIMARY KEY,
                attempts INTEGER NOT NULL,
                successes INTEGER NOT NULL,
                failures INTEGER NOT NULL,
                updated_at_unix_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS ip_family_learning (
                domain TEXT PRIMARY KEY,
                preferred_family TEXT NOT NULL,
                updated_at_unix_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS alternate_learning (
                domain TEXT NOT NULL,
                alternate_id TEXT NOT NULL,
                attempts INTEGER NOT NULL,
                successes INTEGER NOT NULL,
                failures INTEGER NOT NULL,
                total_elapsed_ms INTEGER NOT NULL,
                updated_at_unix_ms INTEGER NOT NULL,
                PRIMARY KEY (domain, alternate_id)
            );",
        )
        .map_err(|e| format!("initializing learning tables: {e}"))?;

        let mut stmt = conn
            .prepare("PRAGMA table_info(tier_learning)")
            .map_err(|e| format!("inspecting tier_learning schema: {e}"))?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| format!("reading tier_learning columns: {e}"))?
            .collect::<Result<_, _>>()
            .map_err(|e| format!("collecting tier_learning columns: {e}"))?;
        drop(stmt);

        if !cols.iter().any(|c| c == "handoff_successes") {
            conn.execute(
                "ALTER TABLE tier_learning ADD COLUMN handoff_successes INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .map_err(|e| format!("migrating tier_learning.handoff_successes: {e}"))?;
        }
        if !cols.iter().any(|c| c == "handoff_failures") {
            conn.execute(
                "ALTER TABLE tier_learning ADD COLUMN handoff_failures INTEGER NOT NULL DEFAULT 0",
                [],
            )
            .map_err(|e| format!("migrating tier_learning.handoff_failures: {e}"))?;
        }
        Ok(())
    }

    pub fn upsert(&self, domain: &str, tier: FetchTier, stats: &TierStats) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO tier_learning
                 (domain, tier, attempts, successes, failures, total_elapsed_ms, ewma_elapsed_ms, last_elapsed_ms, handoff_successes, handoff_failures, updated_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(domain, tier) DO UPDATE SET
                   attempts=excluded.attempts,
                   successes=excluded.successes,
                   failures=excluded.failures,
                   total_elapsed_ms=excluded.total_elapsed_ms,
                   ewma_elapsed_ms=excluded.ewma_elapsed_ms,
                   last_elapsed_ms=excluded.last_elapsed_ms,
                   handoff_successes=excluded.handoff_successes,
                   handoff_failures=excluded.handoff_failures,
                   updated_at_unix_ms=excluded.updated_at_unix_ms",
                params![
                    domain,
                    tier_to_str(tier),
                    stats.attempts as i64,
                    stats.successes as i64,
                    stats.failures as i64,
                    stats.total_elapsed_ms as i64,
                    stats.ewma_elapsed_ms,
                    stats.last_elapsed_ms as i64,
                    stats.handoff_successes as i64,
                    stats.handoff_failures as i64,
                    stats.updated_at_unix_ms as i64,
                ],
            )
            .map_err(|e| format!("upserting tier_learning: {e}"))?;
        Ok(())
    }

    /// Persist per-host homepage warmup statistics (Issue #131).
    pub fn upsert_warmup(&self, domain: &str, stats: &WarmupStats) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO host_warmup_learning
                 (domain, attempts, successes, failures, updated_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(domain) DO UPDATE SET
                   attempts=excluded.attempts,
                   successes=excluded.successes,
                   failures=excluded.failures,
                   updated_at_unix_ms=excluded.updated_at_unix_ms",
                params![
                    domain,
                    stats.attempts as i64,
                    stats.successes as i64,
                    stats.failures as i64,
                    stats.updated_at_unix_ms as i64,
                ],
            )
            .map_err(|e| format!("upserting host_warmup_learning: {e}"))?;
        Ok(())
    }

    /// Load homepage warmup statistics for `domain`, if recorded.
    pub fn warmup_stats(&self, domain: &str) -> Result<Option<WarmupStats>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT attempts, successes, failures, updated_at_unix_ms
                 FROM host_warmup_learning
                 WHERE domain = ?1",
            )
            .map_err(|e| format!("preparing warmup_stats: {e}"))?;
        let mut rows = stmt
            .query_map(params![domain], |row| {
                Ok(WarmupStats {
                    attempts: row.get::<_, i64>(0)?.max(0) as u64,
                    successes: row.get::<_, i64>(1)?.max(0) as u64,
                    failures: row.get::<_, i64>(2)?.max(0) as u64,
                    updated_at_unix_ms: row.get::<_, i64>(3)?.max(0) as u64,
                })
            })
            .map_err(|e| format!("querying warmup_stats: {e}"))?;
        match rows.next() {
            Some(row) => row
                .map(Some)
                .map_err(|e| format!("reading warmup_stats row: {e}")),
            None => Ok(None),
        }
    }

    /// Return the learned homepage warmup preference for `domain`.
    pub fn warmup_preference(&self, domain: &str) -> Result<WarmupPreference, String> {
        Ok(self
            .warmup_stats(domain)?
            .map_or(WarmupPreference::Unknown, |s| s.preference()))
    }

    /// Load all per-host homepage warmup statistics.
    pub fn load_all_warmup(&self) -> Result<BTreeMap<String, WarmupStats>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT domain, attempts, successes, failures, updated_at_unix_ms
                 FROM host_warmup_learning",
            )
            .map_err(|e| format!("preparing load_all_warmup: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let domain: String = row.get(0)?;
                let stats = WarmupStats {
                    attempts: row.get::<_, i64>(1)?.max(0) as u64,
                    successes: row.get::<_, i64>(2)?.max(0) as u64,
                    failures: row.get::<_, i64>(3)?.max(0) as u64,
                    updated_at_unix_ms: row.get::<_, i64>(4)?.max(0) as u64,
                };
                Ok((domain, stats))
            })
            .map_err(|e| format!("querying host_warmup_learning: {e}"))?;
        let mut out = BTreeMap::new();
        for row in rows {
            let (domain, stats) = row.map_err(|e| format!("reading warmup row: {e}"))?;
            out.insert(domain, stats);
        }
        Ok(out)
    }

    /// Persist per-host alternate endpoint statistics (Issue #132).
    pub fn upsert_alternate(
        &self,
        domain: &str,
        alternate_id: &str,
        stats: &AlternateStats,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO alternate_learning
                 (domain, alternate_id, attempts, successes, failures, total_elapsed_ms, updated_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(domain, alternate_id) DO UPDATE SET
                   attempts=excluded.attempts,
                   successes=excluded.successes,
                   failures=excluded.failures,
                   total_elapsed_ms=excluded.total_elapsed_ms,
                   updated_at_unix_ms=excluded.updated_at_unix_ms",
                params![
                    domain,
                    alternate_id,
                    stats.attempts as i64,
                    stats.successes as i64,
                    stats.failures as i64,
                    stats.total_elapsed_ms as i64,
                    stats.updated_at_unix_ms as i64,
                ],
            )
            .map_err(|e| format!("upserting alternate_learning: {e}"))?;
        Ok(())
    }

    /// Load all persisted per-host alternate endpoint statistics.
    pub fn load_alternates(
        &self,
    ) -> Result<BTreeMap<String, BTreeMap<String, AlternateStats>>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT domain, alternate_id, attempts, successes, failures, total_elapsed_ms, updated_at_unix_ms
                 FROM alternate_learning",
            )
            .map_err(|e| format!("preparing load_alternates: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let domain: String = row.get(0)?;
                let alternate_id: String = row.get(1)?;
                let stats = AlternateStats {
                    attempts: row.get::<_, i64>(2)?.max(0) as u64,
                    successes: row.get::<_, i64>(3)?.max(0) as u64,
                    failures: row.get::<_, i64>(4)?.max(0) as u64,
                    total_elapsed_ms: row.get::<_, i64>(5)?.max(0) as u64,
                    updated_at_unix_ms: row.get::<_, i64>(6)?.max(0) as u64,
                };
                Ok((domain, alternate_id, stats))
            })
            .map_err(|e| format!("querying alternate_learning: {e}"))?;
        let mut out: BTreeMap<String, BTreeMap<String, AlternateStats>> = BTreeMap::new();
        for row in rows {
            let (domain, alternate_id, stats) =
                row.map_err(|e| format!("reading alternate_learning row: {e}"))?;
            out.entry(domain).or_default().insert(alternate_id, stats);
        }
        Ok(out)
    }

    /// Persist the preferred IP family (`ipv4` or `ipv6`) for `domain` (Issue #135).
    pub fn upsert_ip_family(
        &self,
        domain: &str,
        family: IpFamily,
        updated_at_unix_ms: u64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO ip_family_learning (domain, preferred_family, updated_at_unix_ms)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(domain) DO UPDATE SET
                   preferred_family=excluded.preferred_family,
                   updated_at_unix_ms=excluded.updated_at_unix_ms",
                params![domain, family.as_str(), updated_at_unix_ms as i64],
            )
            .map_err(|e| format!("upserting ip_family_learning: {e}"))?;
        Ok(())
    }

    /// Return the learned preferred IP family for `domain`, if any (Issue #135).
    pub fn get_ip_family(&self, domain: &str) -> Result<Option<IpFamily>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT preferred_family FROM ip_family_learning WHERE domain = ?1")
            .map_err(|e| format!("preparing get_ip_family: {e}"))?;
        let mut rows = stmt
            .query(params![domain])
            .map_err(|e| format!("querying ip_family_learning: {e}"))?;
        if let Some(row) = rows
            .next()
            .map_err(|e| format!("reading ip_family_learning row: {e}"))?
        {
            let label: String = row
                .get(0)
                .map_err(|e| format!("decoding preferred_family: {e}"))?;
            return Ok(IpFamily::from_label(&label));
        }
        Ok(None)
    }

    /// Load all learned per-domain preferred IP families (Issue #135).
    pub fn load_all_ip_families(&self) -> Result<BTreeMap<String, IpFamily>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT domain, preferred_family FROM ip_family_learning")
            .map_err(|e| format!("preparing load_all_ip_families: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let domain: String = row.get(0)?;
                let label: String = row.get(1)?;
                Ok((domain, label))
            })
            .map_err(|e| format!("querying ip_family_learning: {e}"))?;
        let mut map = BTreeMap::new();
        for row in rows {
            let (domain, label) = row.map_err(|e| format!("reading ip_family row: {e}"))?;
            if let Some(family) = IpFamily::from_label(&label) {
                map.insert(domain, family);
            }
        }
        Ok(map)
    }

    /// Return the best learned alternate_id for `domain` (if any has successes >= 1
    /// and success rate >= 0.5).
    pub fn best_alternate_for_domain(&self, domain: &str) -> Result<Option<String>, String> {
        let all = self.load_alternates()?;
        Ok(all.get(domain).and_then(best_alternate_id))
    }

    /// Record a single per-request telemetry row and rotate oldest rows when
    /// the configured cap is exceeded.
    pub fn record_request_outcome(&self, outcome: &RequestOutcome) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO request_telemetry
                 (domain, tier, arm, elapsed_ms, content_chars, block_kind, success, recorded_at_unix_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    outcome.domain,
                    tier_to_str(outcome.tier),
                    outcome.arm.as_str(),
                    outcome.elapsed_ms as i64,
                    outcome.content_chars as i64,
                    outcome.block_kind.as_str(),
                    if outcome.success { 1i64 } else { 0i64 },
                    outcome.recorded_at_unix_ms as i64,
                ],
            )
            .map_err(|e| format!("inserting request_telemetry: {e}"))?;

        self.rotate_telemetry()?;
        Ok(())
    }

    fn rotate_telemetry(&self) -> Result<(), String> {
        if self.max_telemetry_rows == 0 {
            return Ok(());
        }
        let count = self.telemetry_count()?;
        if count <= self.max_telemetry_rows {
            return Ok(());
        }
        self.conn
            .execute(
                "DELETE FROM request_telemetry
                 WHERE id NOT IN (
                     SELECT id FROM request_telemetry
                     ORDER BY recorded_at_unix_ms DESC, id DESC
                     LIMIT ?1
                 )",
                params![self.max_telemetry_rows as i64],
            )
            .map_err(|e| format!("rotating request_telemetry: {e}"))?;
        Ok(())
    }

    pub fn telemetry_count(&self) -> Result<usize, String> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM request_telemetry", [], |row| {
                row.get(0)
            })
            .map_err(|e| format!("counting request_telemetry: {e}"))?;
        Ok(count.max(0) as usize)
    }

    /// Return recent per-request telemetry rows (newest first), optionally
    /// scoped to a single domain.
    pub fn recent_outcomes(
        &self,
        domain: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RequestOutcome>, String> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let parse_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<RequestOutcome> {
            let domain: String = row.get(0)?;
            let tier_s: String = row.get(1)?;
            let arm_s: String = row.get(2)?;
            let elapsed_ms = row.get::<_, i64>(3)?.max(0) as u64;
            let content_chars = row.get::<_, i64>(4)?.max(0) as u64;
            let block_s: String = row.get(5)?;
            let success = row.get::<_, i64>(6)? != 0;
            let recorded_at_unix_ms = row.get::<_, i64>(7)?.max(0) as u64;
            Ok(RequestOutcome {
                domain,
                tier: str_to_tier(&tier_s).unwrap_or(FetchTier::Http),
                arm: BanditArm::from_label(&arm_s).unwrap_or(BanditArm::Http),
                elapsed_ms,
                content_chars,
                block_kind: BlockKind::from_label(&block_s),
                success,
                recorded_at_unix_ms,
            })
        };

        let mut out = Vec::new();
        if let Some(dom) = domain {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT domain, tier, arm, elapsed_ms, content_chars, block_kind, success, recorded_at_unix_ms
                     FROM request_telemetry
                     WHERE domain = ?1
                     ORDER BY recorded_at_unix_ms DESC, id DESC
                     LIMIT ?2",
                )
                .map_err(|e| format!("preparing recent_outcomes(domain): {e}"))?;
            let rows = stmt
                .query_map(params![dom, limit as i64], parse_row)
                .map_err(|e| format!("querying recent_outcomes(domain): {e}"))?;
            for row in rows {
                out.push(row.map_err(|e| format!("reading telemetry row: {e}"))?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT domain, tier, arm, elapsed_ms, content_chars, block_kind, success, recorded_at_unix_ms
                     FROM request_telemetry
                     ORDER BY recorded_at_unix_ms DESC, id DESC
                     LIMIT ?1",
                )
                .map_err(|e| format!("preparing recent_outcomes: {e}"))?;
            let rows = stmt
                .query_map(params![limit as i64], parse_row)
                .map_err(|e| format!("querying recent_outcomes: {e}"))?;
            for row in rows {
                out.push(row.map_err(|e| format!("reading telemetry row: {e}"))?);
            }
        }
        Ok(out)
    }

    /// Whether recorded telemetry shows a Cloudflare challenge for `domain`.
    ///
    /// Only an observed `cloudflare_challenge` block qualifies (D-041): mere
    /// presence of a Chrome row without Cloudflare evidence does not qualify.
    pub fn domain_has_cloudflare_history(&self, domain: &str) -> Result<bool, String> {
        let found: i64 = self
            .conn
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM request_telemetry
                     WHERE domain = ?1 AND block_kind = ?2
                 )",
                params![domain, BlockKind::CloudflareChallenge.as_str()],
                |row| row.get(0),
            )
            .map_err(|e| format!("checking cloudflare history: {e}"))?;
        Ok(found != 0)
    }

    /// Eligible bandit arms for `domain`, enforcing D-041.
    ///
    /// `BanditArm::Chrome` is included only when `is_cloudflare_hint` is true
    /// or `domain` has recorded Cloudflare challenge history.
    pub fn eligible_arms_for_domain(
        &self,
        domain: &str,
        is_cloudflare_hint: bool,
    ) -> Result<Vec<BanditArm>, String> {
        let is_cloudflare = is_cloudflare_hint || self.domain_has_cloudflare_history(domain)?;
        Ok(BanditArm::eligible_arms(is_cloudflare).to_vec())
    }

    /// Aggregate per-arm telemetry and reward summaries for `domain`.
    ///
    /// Enforces D-041: `BanditArm::Chrome` is omitted unless the host is a
    /// Cloudflare host (`is_cloudflare_hint` or recorded Cloudflare challenge).
    pub fn arm_summaries_for_domain(
        &self,
        domain: &str,
        is_cloudflare_hint: bool,
        config: &RewardConfig,
    ) -> Result<Vec<ArmSummary>, String> {
        let is_cloudflare = is_cloudflare_hint || self.domain_has_cloudflare_history(domain)?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT tier, arm, elapsed_ms, content_chars, block_kind, success, recorded_at_unix_ms
                 FROM request_telemetry
                 WHERE domain = ?1",
            )
            .map_err(|e| format!("preparing arm_summaries_for_domain: {e}"))?;

        struct Acc {
            attempts: u64,
            successes: u64,
            failures: u64,
            cloudflare_blocks: u64,
            total_elapsed_ms: u64,
            total_content_chars: u64,
            total_reward: f64,
            last_recorded_at_unix_ms: u64,
        }

        let mut by_arm: BTreeMap<BanditArm, Acc> = BTreeMap::new();
        let rows = stmt
            .query_map(params![domain], |row| {
                let tier_s: String = row.get(0)?;
                let arm_s: String = row.get(1)?;
                let elapsed_ms = row.get::<_, i64>(2)?.max(0) as u64;
                let content_chars = row.get::<_, i64>(3)?.max(0) as u64;
                let block_s: String = row.get(4)?;
                let success = row.get::<_, i64>(5)? != 0;
                let recorded_at_unix_ms = row.get::<_, i64>(6)?.max(0) as u64;
                Ok((
                    tier_s,
                    arm_s,
                    elapsed_ms,
                    content_chars,
                    block_s,
                    success,
                    recorded_at_unix_ms,
                ))
            })
            .map_err(|e| format!("querying arm_summaries_for_domain: {e}"))?;

        for row in rows {
            let (tier_s, arm_s, elapsed_ms, content_chars, block_s, success, recorded_at_unix_ms) =
                row.map_err(|e| format!("reading arm summary row: {e}"))?;
            let Some(arm) = BanditArm::from_label(&arm_s) else {
                continue;
            };
            if !arm.allowed_for_host(is_cloudflare) {
                continue;
            }
            let block_kind = BlockKind::from_label(&block_s);
            let outcome = RequestOutcome {
                domain: domain.to_owned(),
                tier: str_to_tier(&tier_s).unwrap_or(FetchTier::Http),
                arm,
                elapsed_ms,
                content_chars,
                block_kind,
                success,
                recorded_at_unix_ms,
            };
            let reward = compute_reward(&outcome, config);
            let acc = by_arm.entry(arm).or_insert(Acc {
                attempts: 0,
                successes: 0,
                failures: 0,
                cloudflare_blocks: 0,
                total_elapsed_ms: 0,
                total_content_chars: 0,
                total_reward: 0.0,
                last_recorded_at_unix_ms: 0,
            });
            acc.attempts = acc.attempts.saturating_add(1);
            if success {
                acc.successes = acc.successes.saturating_add(1);
            } else {
                acc.failures = acc.failures.saturating_add(1);
            }
            if block_kind.is_cloudflare() {
                acc.cloudflare_blocks = acc.cloudflare_blocks.saturating_add(1);
            }
            acc.total_elapsed_ms = acc.total_elapsed_ms.saturating_add(elapsed_ms);
            acc.total_content_chars = acc.total_content_chars.saturating_add(content_chars);
            acc.total_reward += reward;
            acc.last_recorded_at_unix_ms = acc.last_recorded_at_unix_ms.max(recorded_at_unix_ms);
        }

        let summaries = by_arm
            .into_iter()
            .map(|(arm, acc)| {
                let denom = acc.attempts.max(1) as f64;
                ArmSummary {
                    domain: domain.to_owned(),
                    arm,
                    attempts: acc.attempts,
                    successes: acc.successes,
                    failures: acc.failures,
                    cloudflare_blocks: acc.cloudflare_blocks,
                    avg_elapsed_ms: acc.total_elapsed_ms as f64 / denom,
                    avg_content_chars: acc.total_content_chars as f64 / denom,
                    mean_reward: acc.total_reward / denom,
                    total_reward: acc.total_reward,
                    last_recorded_at_unix_ms: acc.last_recorded_at_unix_ms,
                }
            })
            .collect();
        Ok(summaries)
    }

    /// Return the highest-mean-reward eligible arm for `domain` that has at
    /// least one recorded success (D-041 enforced; never selects an arm with
    /// zero successes).
    pub fn best_arm_for_domain(
        &self,
        domain: &str,
        is_cloudflare_hint: bool,
        config: &RewardConfig,
    ) -> Result<Option<ArmSummary>, String> {
        let summaries = self.arm_summaries_for_domain(domain, is_cloudflare_hint, config)?;
        Ok(summaries
            .into_iter()
            .filter(|s| s.successes > 0)
            .max_by(|a, b| {
                a.mean_reward
                    .partial_cmp(&b.mean_reward)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    // Prefer lighter engine on tie (Http < Obscura < Chrome).
                    .then_with(|| b.arm.cmp(&a.arm))
            }))
    }

    pub fn load_all(&self) -> Result<LearnedExport, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT domain, tier, attempts, successes, failures, total_elapsed_ms,
                        ewma_elapsed_ms, last_elapsed_ms, handoff_successes, handoff_failures, updated_at_unix_ms
                 FROM tier_learning",
            )
            .map_err(|e| format!("preparing load_all: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                let domain: String = row.get(0)?;
                let tier_s: String = row.get(1)?;
                let stats = TierStats {
                    attempts: row.get::<_, i64>(2)?.max(0) as u64,
                    successes: row.get::<_, i64>(3)?.max(0) as u64,
                    failures: row.get::<_, i64>(4)?.max(0) as u64,
                    total_elapsed_ms: row.get::<_, i64>(5)?.max(0) as u64,
                    ewma_elapsed_ms: row.get(6)?,
                    last_elapsed_ms: row.get::<_, i64>(7)?.max(0) as u64,
                    handoff_successes: row.get::<_, i64>(8)?.max(0) as u64,
                    handoff_failures: row.get::<_, i64>(9)?.max(0) as u64,
                    updated_at_unix_ms: row.get::<_, i64>(10)?.max(0) as u64,
                };
                Ok((domain, tier_s, stats))
            })
            .map_err(|e| format!("querying tier_learning: {e}"))?;

        let mut domains: BTreeMap<String, BTreeMap<FetchTier, TierStats>> = BTreeMap::new();
        for row in rows {
            let (domain, tier_s, stats) = row.map_err(|e| format!("reading row: {e}"))?;
            if let Some(tier) = str_to_tier(&tier_s) {
                domains.entry(domain).or_default().insert(tier, stats);
            }
        }
        let warmup_domains = self.load_all_warmup()?;
        let ip_families = self.load_all_ip_families()?;
        let alternates = self.load_alternates()?;
        Ok(LearnedExport {
            schema_version: 1,
            domains,
            warmup_domains,
            ip_families,
            alternates,
        })
    }

    pub fn import_all(&self, export: &LearnedExport) -> Result<usize, String> {
        let mut count = 0usize;
        for (domain, tiers) in &export.domains {
            for (&tier, stats) in tiers {
                self.upsert(domain, tier, stats)?;
                count += 1;
            }
        }
        for (domain, stats) in &export.warmup_domains {
            self.upsert_warmup(domain, stats)?;
            count += 1;
        }
        let now_ms = now_unix_ms();
        for (domain, &family) in &export.ip_families {
            self.upsert_ip_family(domain, family, now_ms)?;
        }
        for (domain, alts) in &export.alternates {
            for (alt_id, stats) in alts {
                self.upsert_alternate(domain, alt_id, stats)?;
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn export_json(&self) -> Result<String, String> {
        let data = self.load_all()?;
        serde_json::to_string_pretty(&data).map_err(|e| format!("serializing learning export: {e}"))
    }

    pub fn import_json(&self, raw: &str) -> Result<usize, String> {
        let parsed: LearnedExport =
            serde_json::from_str(raw).map_err(|e| format!("parsing learning export: {e}"))?;
        self.import_all(&parsed)
    }
}

impl Fetcher {
    /// Record per-request outcome telemetry alongside aggregate tier stats (Issue #68).
    ///
    /// Persistence failures are intentionally ignored so recording errors can never
    /// break a successful fetch or mask a failed fetch.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_request_outcome(
        &self,
        url: &str,
        tier: FetchTier,
        arm: BanditArm,
        success: bool,
        elapsed_ms: u64,
        content_chars: u64,
        block_kind: BlockKind,
    ) {
        if let Ok(dom) = domain(url) {
            let now = Instant::now();
            let now_ms = now_unix_ms();
            let updated_stats = {
                let mut map = self.learned.lock().await;
                let entry = map.entry(dom.clone()).or_insert_with(|| Learned {
                    tiers: BTreeMap::new(),
                    warmup: None,
                    expires: now + self.options.learning_ttl,
                });
                if entry.expires <= now {
                    entry.tiers.clear();
                    entry.warmup = None;
                }
                entry.expires = now + self.options.learning_ttl;
                let stats = entry.tiers.entry(tier).or_default();
                stats.record(success, elapsed_ms, now_ms);
                stats.clone()
            };
            self.persist(&dom, tier, &updated_stats);
            let outcome = RequestOutcome {
                domain: dom,
                tier,
                arm,
                elapsed_ms,
                content_chars,
                block_kind,
                success,
                recorded_at_unix_ms: now_ms,
            };
            if let Some(store) = &self.learning_db {
                if let Ok(store) = store.lock() {
                    let _ = store.record_request_outcome(&outcome);
                }
            }
        }
    }

    /// Observe a fetch result and record per-request telemetry without altering
    /// the returned `Result` (Issue #68).
    ///
    /// Guarantees that telemetry write failures never break a successful fetch
    /// and never turn a failed fetch into a fake success.
    pub async fn observe_fetch_result(
        &self,
        url: &str,
        tier: FetchTier,
        cloudflare: bool,
        elapsed_ms: u64,
        result: Result<FetchResponse, FetchError>,
    ) -> Result<FetchResponse, FetchError> {
        match &result {
            Ok(resp) => {
                let success = resp.success();
                let arm =
                    BanditArm::from_tier_and_protocol(tier, resp.protocol.as_deref(), cloudflare);
                let chars = content_text_len(&resp.body).unwrap_or(resp.body.len()) as u64;
                let block_kind = if success {
                    BlockKind::None
                } else if cloudflare {
                    BlockKind::CloudflareChallenge
                } else if resp.blocked() {
                    BlockKind::HttpRefusal
                } else {
                    BlockKind::Other
                };
                self.record_request_outcome(url, tier, arm, success, elapsed_ms, chars, block_kind)
                    .await;
            }
            Err(err) => {
                let arm = BanditArm::from_tier_and_protocol(tier, None, cloudflare);
                let block_kind = BlockKind::from_fetch_error(err, cloudflare);
                self.record_request_outcome(url, tier, arm, false, elapsed_ms, 0, block_kind)
                    .await;
            }
        }
        result
    }

    /// Eligible bandit arms for `url`, enforcing D-041.
    ///
    /// Returns only real engines (`Http`, `Obscura`, and `Chrome` exclusively
    /// for Cloudflare hosts). Falls back cleanly if the learning store cannot
    /// be queried.
    pub fn eligible_arms_for_url(&self, url: &str, is_cloudflare_hint: bool) -> Vec<BanditArm> {
        let Ok(dom) = domain(url) else {
            return BanditArm::eligible_arms(is_cloudflare_hint).to_vec();
        };
        if let Some(store) = &self.learning_db {
            if let Ok(store) = store.lock() {
                if let Ok(arms) = store.eligible_arms_for_domain(&dom, is_cloudflare_hint) {
                    return arms;
                }
            }
        }
        BanditArm::eligible_arms(is_cloudflare_hint).to_vec()
    }

    /// Query per-arm telemetry summaries for `url` from the attached SQLite store.
    pub fn arm_summaries_for_url(
        &self,
        url: &str,
        is_cloudflare_hint: bool,
        config: &RewardConfig,
    ) -> Result<Vec<ArmSummary>, String> {
        let dom = domain(url).map_err(|e| e.message)?;
        let Some(store) = &self.learning_db else {
            return Ok(Vec::new());
        };
        let store = store
            .lock()
            .map_err(|_| "learning store lock poisoned".to_string())?;
        store.arm_summaries_for_domain(&dom, is_cloudflare_hint, config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FetchOptions;
    use rustscrapling_http::{HttpClient, HttpOptions};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DB_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_db_path(label: &str) -> std::path::PathBuf {
        let seq = TEST_DB_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rustscrapling_learning_{label}_{}_{seq}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn sqlite_learning_store_persists_and_exports_domain_only() {
        let path = temp_db_path("export_a");
        let store = LearningStore::open(&path).unwrap();
        let mut st = TierStats::default();
        st.record(true, 18, 1_764_720_000_000);
        st.record(true, 22, 1_764_720_001_000);
        st.record_handoff(true, 1_764_720_002_000);
        store.upsert("docs.rs", FetchTier::Http, &st).unwrap();

        let json = store.export_json().unwrap();
        assert!(json.contains("docs.rs"));
        assert!(!json.contains("https://"));

        let path2 = temp_db_path("export_b");
        let store2 = LearningStore::open(&path2).unwrap();
        let imported = store2.import_json(&json).unwrap();
        assert_eq!(imported, 1);
        let loaded = store2.load_all().unwrap();
        assert_eq!(
            loaded.domains["docs.rs"][&FetchTier::Http].handoff_successes,
            1
        );

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&path2);
    }

    #[test]
    fn migrates_legacy_db_without_telemetry_or_handoff_columns() {
        let path = temp_db_path("legacy_migration");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE tier_learning (
                    domain TEXT NOT NULL,
                    tier TEXT NOT NULL,
                    attempts INTEGER NOT NULL,
                    successes INTEGER NOT NULL,
                    failures INTEGER NOT NULL,
                    total_elapsed_ms INTEGER NOT NULL,
                    ewma_elapsed_ms REAL NOT NULL,
                    last_elapsed_ms INTEGER NOT NULL,
                    updated_at_unix_ms INTEGER NOT NULL,
                    PRIMARY KEY (domain, tier)
                );
                INSERT INTO tier_learning
                    (domain, tier, attempts, successes, failures, total_elapsed_ms, ewma_elapsed_ms, last_elapsed_ms, updated_at_unix_ms)
                VALUES ('legacy.example', 'http', 3, 3, 0, 120, 40.0, 35, 1764720000000);",
            )
            .unwrap();
        }

        let store = LearningStore::open(&path).unwrap();
        let loaded = store.load_all().unwrap();
        let stats = &loaded.domains["legacy.example"][&FetchTier::Http];
        assert_eq!(stats.attempts, 3);
        assert_eq!(stats.successes, 3);
        assert_eq!(stats.handoff_successes, 0);
        assert_eq!(stats.handoff_failures, 0);

        store
            .record_request_outcome(&RequestOutcome {
                domain: "legacy.example".into(),
                tier: FetchTier::Http,
                arm: BanditArm::Http,
                elapsed_ms: 45,
                content_chars: 1800,
                block_kind: BlockKind::None,
                success: true,
                recorded_at_unix_ms: 1_764_720_005_000,
            })
            .unwrap();
        assert_eq!(store.telemetry_count().unwrap(), 1);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn telemetry_rotates_oldest_rows_at_configured_cap() {
        let path = temp_db_path("rotation");
        let store = LearningStore::open_with_max_telemetry(&path, 5).unwrap();

        for i in 1..=9u64 {
            store
                .record_request_outcome(&RequestOutcome {
                    domain: "rotate.example".into(),
                    tier: FetchTier::Http,
                    arm: BanditArm::Http,
                    elapsed_ms: i * 10,
                    content_chars: 1000 + i,
                    block_kind: BlockKind::None,
                    success: true,
                    recorded_at_unix_ms: 1_764_720_000_000 + i * 1000,
                })
                .unwrap();
        }

        assert_eq!(store.telemetry_count().unwrap(), 5);
        let recent = store.recent_outcomes(Some("rotate.example"), 10).unwrap();
        assert_eq!(recent.len(), 5);
        let timestamps: Vec<u64> = recent.iter().map(|r| r.recorded_at_unix_ms).collect();
        assert_eq!(
            timestamps,
            vec![
                1_764_720_009_000,
                1_764_720_008_000,
                1_764_720_007_000,
                1_764_720_006_000,
                1_764_720_005_000,
            ]
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reward_formula_scores_success_content_and_latency_penalty() {
        let cfg = RewardConfig {
            target_content_chars: 2_000,
            latency_penalty_per_sec: 0.05,
            max_latency_penalty: 1.0,
        };

        let fast_rich = RequestOutcome {
            domain: "news.example".into(),
            tier: FetchTier::Http,
            arm: BanditArm::Http,
            elapsed_ms: 200,
            content_chars: 4_000,
            block_kind: BlockKind::None,
            success: true,
            recorded_at_unix_ms: 1,
        };
        let slow_rich = RequestOutcome {
            elapsed_ms: 4_000,
            ..fast_rich.clone()
        };
        let thin_ok = RequestOutcome {
            elapsed_ms: 200,
            content_chars: 500,
            ..fast_rich.clone()
        };
        let failed = RequestOutcome {
            elapsed_ms: 500,
            content_chars: 10_000,
            block_kind: BlockKind::HttpRefusal,
            success: false,
            ..fast_rich.clone()
        };

        let r_fast = compute_reward(&fast_rich, &cfg);
        let r_slow = compute_reward(&slow_rich, &cfg);
        let r_thin = compute_reward(&thin_ok, &cfg);
        let r_fail = compute_reward(&failed, &cfg);

        assert!((r_fast - 0.99).abs() < 1e-9);
        assert!((r_slow - 0.80).abs() < 1e-9);
        assert!((r_thin - 0.24).abs() < 1e-9);
        assert!((r_fail - (-0.025)).abs() < 1e-9);
        assert!(r_fast > r_slow);
        assert!(r_slow > r_thin);
        assert!(r_fail < 0.0);
    }

    #[test]
    fn d041_excludes_chrome_for_non_cloudflare_hosts_and_allows_for_cloudflare() {
        assert!(!BanditArm::Chrome.allowed_for_host(false));
        assert!(BanditArm::Chrome.allowed_for_host(true));
        assert_eq!(
            BanditArm::eligible_arms(false),
            &[BanditArm::Http, BanditArm::Obscura]
        );
        assert_eq!(
            BanditArm::eligible_arms(true),
            &[BanditArm::Http, BanditArm::Obscura, BanditArm::Chrome]
        );

        let path = temp_db_path("d041");
        let store = LearningStore::open(&path).unwrap();
        let cfg = RewardConfig::default();

        store
            .record_request_outcome(&RequestOutcome {
                domain: "plain.example".into(),
                tier: FetchTier::Http,
                arm: BanditArm::Http,
                elapsed_ms: 150,
                content_chars: 1_000,
                block_kind: BlockKind::None,
                success: true,
                recorded_at_unix_ms: 100,
            })
            .unwrap();
        store
            .record_request_outcome(&RequestOutcome {
                domain: "plain.example".into(),
                tier: FetchTier::Browser,
                arm: BanditArm::Chrome,
                elapsed_ms: 100,
                content_chars: 5_000,
                block_kind: BlockKind::None,
                success: true,
                recorded_at_unix_ms: 200,
            })
            .unwrap();

        assert!(!store
            .domain_has_cloudflare_history("plain.example")
            .unwrap());
        assert_eq!(
            store
                .eligible_arms_for_domain("plain.example", false)
                .unwrap(),
            vec![BanditArm::Http, BanditArm::Obscura]
        );
        let plain_summaries = store
            .arm_summaries_for_domain("plain.example", false, &cfg)
            .unwrap();
        assert_eq!(plain_summaries.len(), 1);
        assert_eq!(plain_summaries[0].arm, BanditArm::Http);
        assert_eq!(
            store
                .best_arm_for_domain("plain.example", false, &cfg)
                .unwrap()
                .map(|s| s.arm),
            Some(BanditArm::Http)
        );

        store
            .record_request_outcome(&RequestOutcome {
                domain: "cf.example".into(),
                tier: FetchTier::Http,
                arm: BanditArm::Http,
                elapsed_ms: 120,
                content_chars: 0,
                block_kind: BlockKind::CloudflareChallenge,
                success: false,
                recorded_at_unix_ms: 300,
            })
            .unwrap();
        store
            .record_request_outcome(&RequestOutcome {
                domain: "cf.example".into(),
                tier: FetchTier::Browser,
                arm: BanditArm::Chrome,
                elapsed_ms: 1_500,
                content_chars: 3_000,
                block_kind: BlockKind::None,
                success: true,
                recorded_at_unix_ms: 400,
            })
            .unwrap();

        assert!(store.domain_has_cloudflare_history("cf.example").unwrap());
        assert_eq!(
            store.eligible_arms_for_domain("cf.example", false).unwrap(),
            vec![BanditArm::Http, BanditArm::Obscura, BanditArm::Chrome]
        );
        let cf_summaries = store
            .arm_summaries_for_domain("cf.example", false, &cfg)
            .unwrap();
        assert_eq!(cf_summaries.len(), 2);
        let best = store
            .best_arm_for_domain("cf.example", false, &cfg)
            .unwrap()
            .unwrap();
        assert_eq!(best.arm, BanditArm::Chrome);
        assert_eq!(best.successes, 1);
        assert!(best.mean_reward > 0.9);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn arm_summary_aggregates_metrics_and_never_selects_zero_success_arm() {
        let path = temp_db_path("summary");
        let store = LearningStore::open(&path).unwrap();
        let cfg = RewardConfig::default();

        store
            .record_request_outcome(&RequestOutcome {
                domain: "spa.example".into(),
                tier: FetchTier::Http,
                arm: BanditArm::Http,
                elapsed_ms: 100,
                content_chars: 80,
                block_kind: BlockKind::ThinContent,
                success: false,
                recorded_at_unix_ms: 1000,
            })
            .unwrap();
        assert!(store
            .best_arm_for_domain("spa.example", false, &cfg)
            .unwrap()
            .is_none());

        store
            .record_request_outcome(&RequestOutcome {
                domain: "spa.example".into(),
                tier: FetchTier::Browser,
                arm: BanditArm::Obscura,
                elapsed_ms: 600,
                content_chars: 2_500,
                block_kind: BlockKind::None,
                success: true,
                recorded_at_unix_ms: 2000,
            })
            .unwrap();
        store
            .record_request_outcome(&RequestOutcome {
                domain: "spa.example".into(),
                tier: FetchTier::Browser,
                arm: BanditArm::Obscura,
                elapsed_ms: 400,
                content_chars: 1_500,
                block_kind: BlockKind::None,
                success: true,
                recorded_at_unix_ms: 3000,
            })
            .unwrap();

        let summaries = store
            .arm_summaries_for_domain("spa.example", false, &cfg)
            .unwrap();
        assert_eq!(summaries.len(), 2);

        let obscura = summaries
            .iter()
            .find(|s| s.arm == BanditArm::Obscura)
            .unwrap();
        assert_eq!(obscura.attempts, 2);
        assert_eq!(obscura.successes, 2);
        assert_eq!(obscura.failures, 0);
        assert!((obscura.avg_elapsed_ms - 500.0).abs() < 1e-9);
        assert!((obscura.avg_content_chars - 2_000.0).abs() < 1e-9);
        assert!((obscura.success_rate() - 1.0).abs() < 1e-9);
        assert_eq!(obscura.last_recorded_at_unix_ms, 3000);

        let best = store
            .best_arm_for_domain("spa.example", false, &cfg)
            .unwrap()
            .unwrap();
        assert_eq!(best.arm, BanditArm::Obscura);

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn recording_failure_never_breaks_success_or_masks_fetch_error() {
        let path = temp_db_path("non_destructive");
        let client = HttpClient::new(HttpOptions {
            direct: true,
            ..Default::default()
        })
        .unwrap();
        let fetcher = Fetcher::new(client, FetchOptions::default())
            .with_learning_db(&path)
            .unwrap();

        // Break the telemetry table after opening to force SQLite write failures.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch("DROP TABLE request_telemetry;").unwrap();
        }

        let ok_page = FetchResponse {
            status: 200,
            final_url: "https://safe.example/article".into(),
            headers: vec![("content-type".into(), "text/html".into())],
            body: format!(
                "<html><body><article><p>{}</p></article></body></html>",
                "reliable article content ".repeat(20)
            )
            .into_bytes(),
            tier: FetchTier::Http,
            protocol: Some("HTTP/2".into()),
            attempts: Vec::new(),
            source: None,
            actions: Vec::new(),
            clearance: None,
            frames: Vec::new(),
            warnings: Vec::new(),
            degraded: None,
            attempt_metadata: crate::AttemptMetadata::default(),
            tier_attempts: Vec::new(),
            fingerprint: None,
        };
        let preserved_ok = fetcher
            .observe_fetch_result(
                "https://safe.example/article",
                FetchTier::Http,
                false,
                85,
                Ok(ok_page),
            )
            .await
            .unwrap();
        assert_eq!(preserved_ok.status, 200);
        assert!(preserved_ok.success());

        let failed = FetchError {
            kind: FetchErrorKind::Blocked,
            message: "Source returned a challenge".into(),
            hint: "retry".into(),
            status: Some(403),
            final_url: None,
            attempts: Vec::new(),
            waf_vendor: None,
            retry_after_s: None,
            deadline: None,
        };
        let preserved_err = fetcher
            .observe_fetch_result(
                "https://safe.example/blocked",
                FetchTier::Http,
                true,
                120,
                Err(failed),
            )
            .await
            .unwrap_err();
        assert_eq!(preserved_err.kind, FetchErrorKind::Blocked);

        // D-041 fallback remains safe even when the telemetry table is unavailable.
        assert_eq!(
            fetcher.eligible_arms_for_url("https://safe.example/article", false),
            vec![BanditArm::Http, BanditArm::Obscura]
        );
        assert_eq!(
            fetcher.eligible_arms_for_url("https://safe.example/article", true),
            vec![BanditArm::Http, BanditArm::Obscura, BanditArm::Chrome]
        );

        let _ = std::fs::remove_file(&path);
    }
}
