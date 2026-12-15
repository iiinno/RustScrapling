//! Domain-Adaptive Backend Bandit & Obscura Graduation Engine (De-Obscura Pillar E).
//!
//! Tracks per-domain, per-backend (`Http`, `Tier15Ssr`, `NativeChrome`, `Obscura`)
//! effective yield (meaningful non-bot-wall content, not merely HTTP 200), EWMA
//! latency, and consecutive failure streaks.
//!
//! Provides a deterministic UCB1 + Graduation state machine:
//! - Automatically promotes `Http` / `Tier15Ssr` / `NativeChrome` over `Obscura`
//!   once a native backend achieves `>=` Obscura's effective yield with lower
//!   latency across sufficient observations.
//! - Automatically demotes and falls back safely to the next tier or `Obscura`
//!   immediately upon consecutive bot-wall, soft-404, or thin-content regressions.
//! - Uses time-decayed re-probing with bounded exponential backoff so recovered
//!   domains automatically graduate back out of `Obscura`.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};

use serde_json::{json, Map, Value};

/// Execution backend arms evaluated per domain.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum FetchBackend {
    /// Direct HTTP/2/3 client without browser launch.
    Http = 0,
    /// Tier 1.5 zero-browser SSR hydration (`__NEXT_DATA__`, `__NUXT__`, JSON-LD, etc.).
    Tier15Ssr = 1,
    /// Native Chrome / Chromium via direct CDP.
    NativeChrome = 2,
    /// Obscura stealth browser fallback.
    Obscura = 3,
}

impl FetchBackend {
    pub const COUNT: usize = 4;
    pub const ALL: [FetchBackend; Self::COUNT] = [
        Self::Http,
        Self::Tier15Ssr,
        Self::NativeChrome,
        Self::Obscura,
    ];
    pub const NATIVE_TIERS: [FetchBackend; 3] = [Self::Http, Self::Tier15Ssr, Self::NativeChrome];

    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub const fn is_native(self) -> bool {
        !matches!(self, Self::Obscura)
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Tier15Ssr => "tier15_ssr",
            Self::NativeChrome => "native_chrome",
            Self::Obscura => "obscura",
        }
    }

    #[allow(dead_code)]
    pub fn from_label(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "http" => Some(Self::Http),
            "tier15_ssr" | "ssr" | "ssr_hydration" => Some(Self::Tier15Ssr),
            "native_chrome" | "chrome" => Some(Self::NativeChrome),
            "obscura" => Some(Self::Obscura),
            _ => None,
        }
    }

    /// Relative resource/operational cost weight used as a gentle tie-breaker
    /// favoring lighter native tiers over heavier browsers.
    #[inline]
    pub const fn base_cost_weight(self) -> f64 {
        match self {
            Self::Http => 0.0,
            Self::Tier15Ssr => 0.05,
            Self::NativeChrome => 0.25,
            Self::Obscura => 0.60,
        }
    }

    /// Next escalation tier in the ladder when this backend regresses.
    #[inline]
    pub const fn next_fallback(self) -> Option<Self> {
        match self {
            Self::Http => Some(Self::Tier15Ssr),
            Self::Tier15Ssr => Some(Self::NativeChrome),
            Self::NativeChrome => Some(Self::Obscura),
            Self::Obscura => None,
        }
    }
}

/// Quality classification of a fetch attempt.
///
/// Effective yield only counts `EffectiveSuccess` (meaningful non-bot-wall content),
/// never a hollow HTTP 200 JS shell or soft-404 challenge page.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum OutcomeKind {
    /// Meaningful non-bot-wall content extracted (effective yield = 1.0).
    EffectiveSuccess,
    /// Thin content, empty body, or unhydrated JS shell (effective yield = 0.0).
    ThinContent,
    /// Explicit bot-wall, WAF challenge, or soft-404 bot wall (effective yield = 0.0).
    BotWallOrSoft404,
    /// Network timeout, connection reset, or browser crash (effective yield = 0.0).
    TransportError,
}

impl OutcomeKind {
    #[inline]
    pub const fn is_effective_success(self) -> bool {
        matches!(self, Self::EffectiveSuccess)
    }

    /// Whether this failure represents a bot-wall, soft-404, or thin-content
    /// regression that should trigger immediate tier demotion / Obscura fallback.
    #[inline]
    pub const fn is_content_regression(self) -> bool {
        matches!(self, Self::ThinContent | Self::BotWallOrSoft404)
    }

    #[inline]
    pub const fn effective_reward(self) -> f64 {
        if self.is_effective_success() {
            1.0
        } else {
            0.0
        }
    }
}

/// Single observed fetch outcome recorded into the domain ledger.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BackendObservation {
    pub backend: FetchBackend,
    pub outcome: OutcomeKind,
    pub latency_ms: u64,
    pub meaningful_chars: usize,
    pub timestamp_secs: u64,
}

/// Per-backend rolling statistics for a single domain.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct BackendArmStats {
    pub observations: u64,
    pub effective_successes: u64,
    pub bot_wall_hits: u64,
    pub thin_content_hits: u64,
    pub transport_errors: u64,
    pub consecutive_failures: u32,
    pub consecutive_successes: u32,
    pub ewma_yield: f64,
    pub ewma_latency_ms: f64,
    pub last_updated_secs: u64,
    pub last_failure_secs: u64,
    pub last_success_secs: u64,
}

impl BackendArmStats {
    /// Empirical effective yield across all observations on this arm.
    #[inline]
    pub fn raw_yield(&self) -> f64 {
        if self.observations == 0 {
            0.0
        } else {
            self.effective_successes as f64 / self.observations as f64
        }
    }

    /// Blended effective yield combining long-run empirical yield and recent EWMA
    /// yield so regressions appear quickly while avoiding single-sample noise.
    #[inline]
    pub fn blended_yield(&self) -> f64 {
        if self.observations == 0 {
            0.0
        } else {
            0.5 * self.raw_yield() + 0.5 * self.ewma_yield
        }
    }

    /// Record a new observation in O(1) time with zero allocations.
    #[inline]
    pub fn record(&mut self, obs: BackendObservation, alpha: f64) {
        let a = alpha.clamp(0.01, 1.0);
        let reward = obs.outcome.effective_reward();
        let lat = obs.latency_ms as f64;

        if self.observations == 0 {
            self.ewma_yield = reward;
            self.ewma_latency_ms = lat;
        } else {
            self.ewma_yield = a * reward + (1.0 - a) * self.ewma_yield;
            self.ewma_latency_ms = a * lat + (1.0 - a) * self.ewma_latency_ms;
        }

        self.observations = self.observations.saturating_add(1);
        self.last_updated_secs = self.last_updated_secs.max(obs.timestamp_secs);

        match obs.outcome {
            OutcomeKind::EffectiveSuccess => {
                self.effective_successes = self.effective_successes.saturating_add(1);
                self.consecutive_failures = 0;
                self.consecutive_successes = self.consecutive_successes.saturating_add(1);
                self.last_success_secs = self.last_success_secs.max(obs.timestamp_secs);
            }
            OutcomeKind::BotWallOrSoft404 => {
                self.bot_wall_hits = self.bot_wall_hits.saturating_add(1);
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.consecutive_successes = 0;
                self.last_failure_secs = self.last_failure_secs.max(obs.timestamp_secs);
            }
            OutcomeKind::ThinContent => {
                self.thin_content_hits = self.thin_content_hits.saturating_add(1);
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.consecutive_successes = 0;
                self.last_failure_secs = self.last_failure_secs.max(obs.timestamp_secs);
            }
            OutcomeKind::TransportError => {
                self.transport_errors = self.transport_errors.saturating_add(1);
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                self.consecutive_successes = 0;
                self.last_failure_secs = self.last_failure_secs.max(obs.timestamp_secs);
            }
        }
    }

    /// Time-decayed consecutive failure penalty in `[0.0, +inf)`.
    #[inline]
    pub fn decayed_failure_penalty(&self, now_secs: u64, half_life_secs: u64) -> f64 {
        if self.consecutive_failures == 0 {
            return 0.0;
        }
        let age = now_secs.saturating_sub(self.last_failure_secs);
        let base = (self.consecutive_failures as f64) * 0.45;
        if age == 0 {
            return base;
        }
        let hl = half_life_secs.max(1);
        if age >= hl.saturating_mul(16) {
            return 0.0;
        }
        let decay = (-(age as f64) / (hl as f64)).exp2();
        base * decay
    }

    #[allow(dead_code)]
    fn to_json(self) -> Value {
        json!({
            "observations": self.observations,
            "effective_successes": self.effective_successes,
            "bot_wall_hits": self.bot_wall_hits,
            "thin_content_hits": self.thin_content_hits,
            "transport_errors": self.transport_errors,
            "consecutive_failures": self.consecutive_failures,
            "consecutive_successes": self.consecutive_successes,
            "ewma_yield": (self.ewma_yield * 10_000.0).round() / 10_000.0,
            "ewma_latency_ms": (self.ewma_latency_ms * 100.0).round() / 100.0,
            "last_updated_secs": self.last_updated_secs,
            "last_failure_secs": self.last_failure_secs,
            "last_success_secs": self.last_success_secs,
        })
    }

    #[allow(dead_code)]
    fn from_json(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        Some(Self {
            observations: obj.get("observations").and_then(Value::as_u64).unwrap_or(0),
            effective_successes: obj
                .get("effective_successes")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            bot_wall_hits: obj
                .get("bot_wall_hits")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            thin_content_hits: obj
                .get("thin_content_hits")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            transport_errors: obj
                .get("transport_errors")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            consecutive_failures: obj
                .get("consecutive_failures")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            consecutive_successes: obj
                .get("consecutive_successes")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            ewma_yield: obj.get("ewma_yield").and_then(Value::as_f64).unwrap_or(0.0),
            ewma_latency_ms: obj
                .get("ewma_latency_ms")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            last_updated_secs: obj
                .get("last_updated_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            last_failure_secs: obj
                .get("last_failure_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            last_success_secs: obj
                .get("last_success_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        })
    }
}

/// Lifecycle stage of a domain in the Obscura Graduation Engine.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum GraduationStage {
    /// Cold start or exploratory bandit stage.
    #[default]
    Exploring,
    /// Domain has graduated to a native tier (`Http`, `Tier15Ssr`, or `NativeChrome`)
    /// with `>=` Obscura effective yield and lower latency.
    GraduatedNative(FetchBackend),
    /// Domain demoted to `Obscura` after consecutive bot-wall / soft-404 / thin-content
    /// regressions on native tiers; re-probing unlocks after time-decayed cooldown.
    ObscuraFallback {
        demoted_at_secs: u64,
        demotion_count: u32,
    },
    /// Cooldown elapsed: actively re-probing a native backend so recovered domains
    /// can graduate back out of `Obscura`.
    ReprobingNative {
        candidate: FetchBackend,
        demotion_count: u32,
    },
}

impl GraduationStage {
    #[allow(dead_code)]
    fn to_json(self) -> Value {
        match self {
            Self::Exploring => json!({"kind": "exploring"}),
            Self::GraduatedNative(b) => json!({
                "kind": "graduated_native",
                "backend": b.as_str(),
            }),
            Self::ObscuraFallback {
                demoted_at_secs,
                demotion_count,
            } => json!({
                "kind": "obscura_fallback",
                "demoted_at_secs": demoted_at_secs,
                "demotion_count": demotion_count,
            }),
            Self::ReprobingNative {
                candidate,
                demotion_count,
            } => json!({
                "kind": "reprobing_native",
                "candidate": candidate.as_str(),
                "demotion_count": demotion_count,
            }),
        }
    }

    #[allow(dead_code)]
    fn from_json(val: &Value) -> Self {
        let Some(obj) = val.as_object() else {
            return Self::Exploring;
        };
        match obj.get("kind").and_then(Value::as_str) {
            Some("graduated_native") => obj
                .get("backend")
                .and_then(Value::as_str)
                .and_then(FetchBackend::from_label)
                .filter(|b| b.is_native())
                .map_or(Self::Exploring, Self::GraduatedNative),
            Some("obscura_fallback") => Self::ObscuraFallback {
                demoted_at_secs: obj
                    .get("demoted_at_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
                demotion_count: obj
                    .get("demotion_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as u32,
            },
            Some("reprobing_native") => {
                let candidate = obj
                    .get("candidate")
                    .and_then(Value::as_str)
                    .and_then(FetchBackend::from_label)
                    .filter(|b| b.is_native())
                    .unwrap_or(FetchBackend::Http);
                let demotion_count = obj
                    .get("demotion_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as u32;
                Self::ReprobingNative {
                    candidate,
                    demotion_count,
                }
            }
            _ => Self::Exploring,
        }
    }
}

/// Deterministic configuration parameters for the UCB bandit and graduation engine.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct GraduationConfig {
    /// EWMA smoothing factor for yield and latency (`0.25` default).
    pub ewma_alpha: f64,
    /// UCB1 exploration weight (`0.65` default).
    pub ucb_exploration_c: f64,
    /// Normalization scale in milliseconds for latency penalty (`2000.0` default).
    pub latency_penalty_scale_ms: f64,
    /// Weight of normalized latency penalty (`0.15` default).
    pub latency_penalty_weight: f64,
    /// Minimum native observations required before graduating over Obscura (`4` default).
    pub min_graduation_observations: u64,
    /// Fast graduation threshold for `NativeChrome` on domains where `Http` has
    /// already regressed and `Obscura` has no baseline (`2` default).
    pub min_native_browser_graduation_observations: u64,
    /// Minimum native effective yield when Obscura has no baseline yet (`0.80` default).
    pub graduation_yield_floor: f64,
    /// Consecutive bot-wall/soft-404/thin-content regressions triggering immediate demotion (`2` default).
    pub demotion_consecutive_failures: u32,
    /// Consecutive successes during re-probing required to graduate back out of Obscura (`2` default).
    pub recovery_success_streak: u32,
    /// Base cooldown in seconds before time-decayed native re-probing (`300` default = 5 min).
    pub base_reprobe_cooldown_secs: u64,
    /// Maximum capped cooldown in seconds under exponential backoff (`3600` default = 1 hour).
    pub max_reprobe_cooldown_secs: u64,
    /// Half-life in seconds for decaying consecutive failure penalties (`600` default = 10 min).
    pub failure_decay_half_life_secs: u64,
    /// Explicit opt-in gate for automatic `ObscuraFallback` demotion and
    /// fallback selection (`false` by default in Phase A Obscura deprecation;
    /// enabled via `RUSTSCRAPLING_ALLOW_OBSCURA_FALLBACK=1`).
    pub allow_obscura_fallback: bool,
}

impl Default for GraduationConfig {
    fn default() -> Self {
        Self {
            ewma_alpha: 0.25,
            ucb_exploration_c: 0.65,
            latency_penalty_scale_ms: 2_000.0,
            latency_penalty_weight: 0.15,
            min_graduation_observations: 4,
            min_native_browser_graduation_observations: 2,
            graduation_yield_floor: 0.80,
            demotion_consecutive_failures: 2,
            recovery_success_streak: 2,
            base_reprobe_cooldown_secs: 300,
            max_reprobe_cooldown_secs: 3_600,
            failure_decay_half_life_secs: 600,
            allow_obscura_fallback: false,
        }
    }
}

impl GraduationConfig {
    /// Return a copy of this configuration with automatic Obscura fallback
    /// explicitly enabled or disabled.
    #[allow(dead_code)]
    #[inline]
    pub const fn with_obscura_fallback(mut self, allow: bool) -> Self {
        self.allow_obscura_fallback = allow;
        self
    }

    /// Compute the time-decayed re-probe cooldown for a given demotion count.
    #[inline]
    pub fn reprobe_cooldown_secs(&self, demotion_count: u32) -> u64 {
        let shift = demotion_count.saturating_sub(1).min(4);
        self.base_reprobe_cooldown_secs
            .saturating_mul(1u64 << shift)
            .min(self.max_reprobe_cooldown_secs)
    }
}

/// Result of evaluating a domain's Obscura graduation status.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct GraduationDecision {
    pub stage: GraduationStage,
    pub recommended_backend: FetchBackend,
    pub promoted_over_obscura: bool,
    pub demoted_to_obscura: bool,
    pub reprobe_due: bool,
    pub effective_yield: f64,
    pub ewma_latency_ms: f64,
    pub obscura_yield: Option<f64>,
    pub obscura_latency_ms: Option<f64>,
    pub reason: &'static str,
}

/// Complete deterministic backend selection plan returned by [`choose_optimal_backend`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct BackendSelection {
    pub primary: FetchBackend,
    pub fallback_chain: [Option<FetchBackend>; 3],
    pub ucb_scores: [f64; FetchBackend::COUNT],
    pub graduation: GraduationDecision,
    pub is_reprobe: bool,
    pub reason: &'static str,
}

impl BackendSelection {
    /// Iterate over fallback backends in escalation order.
    #[allow(dead_code)]
    #[inline]
    pub fn fallbacks(&self) -> impl Iterator<Item = FetchBackend> + '_ {
        self.fallback_chain.iter().copied().flatten()
    }
}

/// Per-domain state stored inside [`DomainLedger`].
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct DomainBanditState {
    pub arms: [BackendArmStats; FetchBackend::COUNT],
    pub stage: GraduationStage,
    pub total_observations: u64,
    pub last_reprobe_secs: u64,
    pub last_selected: Option<FetchBackend>,
}

impl DomainBanditState {
    #[allow(dead_code)]
    #[inline]
    pub fn arm(&self, backend: FetchBackend) -> &BackendArmStats {
        &self.arms[backend.index()]
    }

    /// Record an observation and advance the graduation / demotion state machine.
    pub fn record_observation(
        &mut self,
        obs: BackendObservation,
        cfg: &GraduationConfig,
    ) -> GraduationDecision {
        self.arms[obs.backend.index()].record(obs, cfg.ewma_alpha);
        self.total_observations = self.total_observations.saturating_add(1);
        self.last_selected = Some(obs.backend);

        // 1. Immediate regression check on native tiers.
        let arm = self.arms[obs.backend.index()];
        if obs.backend.is_native()
            && obs.outcome.is_content_regression()
            && arm.consecutive_failures >= cfg.demotion_consecutive_failures
        {
            let should_demote_to_obscura = match self.stage {
                GraduationStage::GraduatedNative(b) if b == obs.backend => true,
                GraduationStage::ReprobingNative { .. } => true,
                _ => {
                    // Check if all native tiers have either regressed or this was NativeChrome.
                    obs.backend == FetchBackend::NativeChrome
                        || FetchBackend::NATIVE_TIERS.iter().all(|&b| {
                            let s = self.arms[b.index()];
                            s.observations > 0
                                && s.consecutive_failures >= cfg.demotion_consecutive_failures
                        })
                }
            };

            if should_demote_to_obscura {
                let obscura = self.arms[FetchBackend::Obscura.index()];
                if cfg.allow_obscura_fallback {
                    let prev_count = match self.stage {
                        GraduationStage::ObscuraFallback { demotion_count, .. }
                        | GraduationStage::ReprobingNative { demotion_count, .. } => demotion_count,
                        _ => 0,
                    };
                    self.stage = GraduationStage::ObscuraFallback {
                        demoted_at_secs: obs.timestamp_secs,
                        demotion_count: prev_count.saturating_add(1),
                    };
                    return GraduationDecision {
                        stage: self.stage,
                        recommended_backend: FetchBackend::Obscura,
                        promoted_over_obscura: false,
                        demoted_to_obscura: true,
                        reprobe_due: false,
                        effective_yield: arm.blended_yield(),
                        ewma_latency_ms: arm.ewma_latency_ms,
                        obscura_yield: (obscura.observations > 0).then(|| obscura.blended_yield()),
                        obscura_latency_ms: (obscura.observations > 0)
                            .then_some(obscura.ewma_latency_ms),
                        reason: "demoted_on_consecutive_regression",
                    };
                }
                self.stage = GraduationStage::Exploring;
                return GraduationDecision {
                    stage: self.stage,
                    recommended_backend: FetchBackend::NativeChrome,
                    promoted_over_obscura: false,
                    demoted_to_obscura: false,
                    reprobe_due: false,
                    effective_yield: arm.blended_yield(),
                    ewma_latency_ms: arm.ewma_latency_ms,
                    obscura_yield: (obscura.observations > 0).then(|| obscura.blended_yield()),
                    obscura_latency_ms: (obscura.observations > 0)
                        .then_some(obscura.ewma_latency_ms),
                    reason: "native_regression_obscura_fallback_disabled",
                };
            }
        }

        // 2. Handle re-probe success or single-attempt re-probe regression.
        if let GraduationStage::ReprobingNative {
            candidate,
            demotion_count,
        } = self.stage
        {
            if obs.backend == candidate {
                self.last_reprobe_secs = self.last_reprobe_secs.max(obs.timestamp_secs);
                if obs.outcome.is_effective_success() {
                    let obscura = self.arms[FetchBackend::Obscura.index()];
                    let faster_or_no_obscura =
                        obscura.observations == 0 || arm.ewma_latency_ms < obscura.ewma_latency_ms;
                    if arm.consecutive_successes >= cfg.recovery_success_streak
                        && faster_or_no_obscura
                    {
                        self.stage = GraduationStage::GraduatedNative(candidate);
                        return GraduationDecision {
                            stage: self.stage,
                            recommended_backend: candidate,
                            promoted_over_obscura: true,
                            demoted_to_obscura: false,
                            reprobe_due: false,
                            effective_yield: arm.blended_yield(),
                            ewma_latency_ms: arm.ewma_latency_ms,
                            obscura_yield: (obscura.observations > 0)
                                .then(|| obscura.blended_yield()),
                            obscura_latency_ms: (obscura.observations > 0)
                                .then_some(obscura.ewma_latency_ms),
                            reason: "recovered_and_graduated_native",
                        };
                    }
                    return GraduationDecision {
                        stage: self.stage,
                        recommended_backend: candidate,
                        promoted_over_obscura: false,
                        demoted_to_obscura: false,
                        reprobe_due: true,
                        effective_yield: arm.blended_yield(),
                        ewma_latency_ms: arm.ewma_latency_ms,
                        obscura_yield: (obscura.observations > 0).then(|| obscura.blended_yield()),
                        obscura_latency_ms: (obscura.observations > 0)
                            .then_some(obscura.ewma_latency_ms),
                        reason: "reprobe_success_confirming",
                    };
                } else if obs.outcome.is_content_regression() {
                    let obscura = self.arms[FetchBackend::Obscura.index()];
                    if cfg.allow_obscura_fallback {
                        // Single content regression during re-probe immediately returns to Obscura
                        // with increased backoff.
                        self.stage = GraduationStage::ObscuraFallback {
                            demoted_at_secs: obs.timestamp_secs,
                            demotion_count: demotion_count.saturating_add(1),
                        };
                        return GraduationDecision {
                            stage: self.stage,
                            recommended_backend: FetchBackend::Obscura,
                            promoted_over_obscura: false,
                            demoted_to_obscura: true,
                            reprobe_due: false,
                            effective_yield: arm.blended_yield(),
                            ewma_latency_ms: arm.ewma_latency_ms,
                            obscura_yield: (obscura.observations > 0)
                                .then(|| obscura.blended_yield()),
                            obscura_latency_ms: (obscura.observations > 0)
                                .then_some(obscura.ewma_latency_ms),
                            reason: "reprobe_regressed_back_to_obscura",
                        };
                    }
                    self.stage = GraduationStage::Exploring;
                    return GraduationDecision {
                        stage: self.stage,
                        recommended_backend: FetchBackend::NativeChrome,
                        promoted_over_obscura: false,
                        demoted_to_obscura: false,
                        reprobe_due: false,
                        effective_yield: arm.blended_yield(),
                        ewma_latency_ms: arm.ewma_latency_ms,
                        obscura_yield: (obscura.observations > 0).then(|| obscura.blended_yield()),
                        obscura_latency_ms: (obscura.observations > 0)
                            .then_some(obscura.ewma_latency_ms),
                        reason: "reprobe_regressed_obscura_fallback_disabled",
                    };
                }
            }
        }

        // 3. Re-evaluate graduation state after normal observation.
        let decision = evaluate_obscura_graduation(self, obs.timestamp_secs, cfg);
        self.stage = decision.stage;
        decision
    }

    #[allow(dead_code)]
    fn to_json(self) -> Value {
        let mut arms_obj = Map::new();
        for b in FetchBackend::ALL {
            let arm = self.arms[b.index()];
            if arm.observations > 0 {
                arms_obj.insert(b.as_str().to_owned(), arm.to_json());
            }
        }
        json!({
            "stage": self.stage.to_json(),
            "total_observations": self.total_observations,
            "last_reprobe_secs": self.last_reprobe_secs,
            "last_selected": self.last_selected.map(FetchBackend::as_str),
            "arms": Value::Object(arms_obj),
        })
    }

    #[allow(dead_code)]
    fn from_json(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let mut state = Self {
            arms: [BackendArmStats::default(); FetchBackend::COUNT],
            stage: obj
                .get("stage")
                .map(GraduationStage::from_json)
                .unwrap_or(GraduationStage::Exploring),
            total_observations: obj
                .get("total_observations")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            last_reprobe_secs: obj
                .get("last_reprobe_secs")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            last_selected: obj
                .get("last_selected")
                .and_then(Value::as_str)
                .and_then(FetchBackend::from_label),
        };
        if let Some(arms_obj) = obj.get("arms").and_then(Value::as_object) {
            for (k, v) in arms_obj {
                if let Some(backend) = FetchBackend::from_label(k) {
                    if let Some(arm) = BackendArmStats::from_json(v) {
                        state.arms[backend.index()] = arm;
                    }
                }
            }
        }
        Some(state)
    }
}

/// Select the best native candidate for time-decayed re-probing when emerging from Obscura.
fn best_reprobe_native_candidate(
    state: &DomainBanditState,
    now_secs: u64,
    cfg: &GraduationConfig,
) -> FetchBackend {
    let mut best = FetchBackend::Http;
    let mut best_score = f64::NEG_INFINITY;
    for b in FetchBackend::NATIVE_TIERS {
        let arm = state.arms[b.index()];
        let score = if arm.observations == 0 {
            // Untried native tiers get priority to discover cheaper paths.
            1.0 - b.base_cost_weight() * 0.25
        } else {
            let penalty = arm.decayed_failure_penalty(now_secs, cfg.failure_decay_half_life_secs);
            let lat_pen = cfg.latency_penalty_weight
                * (arm.ewma_latency_ms / cfg.latency_penalty_scale_ms).min(2.0);
            arm.blended_yield() - penalty - lat_pen - b.base_cost_weight() * 0.10
        };
        if score > best_score {
            best_score = score;
            best = b;
        }
    }
    best
}

/// Evaluate whether a domain should graduate from `Obscura` to a native tier,
/// stay in `Obscura` cooldown, or begin time-decayed native re-probing.
pub fn evaluate_obscura_graduation(
    state: &DomainBanditState,
    now_secs: u64,
    cfg: &GraduationConfig,
) -> GraduationDecision {
    let obscura = state.arms[FetchBackend::Obscura.index()];
    let obscura_yield = (obscura.observations > 0).then(|| obscura.blended_yield());
    let obscura_latency_ms = (obscura.observations > 0).then_some(obscura.ewma_latency_ms);

    // 1. Check active Obscura fallback cooldown / time-decayed re-probe window
    //    (only honored when automatic Obscura fallback is explicitly opted in).
    if cfg.allow_obscura_fallback {
        if let GraduationStage::ObscuraFallback {
            demoted_at_secs,
            demotion_count,
        } = state.stage
        {
            let cooldown = cfg.reprobe_cooldown_secs(demotion_count);
            let anchor = demoted_at_secs.max(state.last_reprobe_secs);
            let elapsed = now_secs.saturating_sub(anchor);
            if elapsed >= cooldown {
                let candidate = best_reprobe_native_candidate(state, now_secs, cfg);
                let cand_arm = state.arms[candidate.index()];
                return GraduationDecision {
                    stage: GraduationStage::ReprobingNative {
                        candidate,
                        demotion_count,
                    },
                    recommended_backend: candidate,
                    promoted_over_obscura: false,
                    demoted_to_obscura: false,
                    reprobe_due: true,
                    effective_yield: cand_arm.blended_yield(),
                    ewma_latency_ms: cand_arm.ewma_latency_ms,
                    obscura_yield,
                    obscura_latency_ms,
                    reason: "time_decayed_reprobe_window_open",
                };
            }
            return GraduationDecision {
                stage: state.stage,
                recommended_backend: FetchBackend::Obscura,
                promoted_over_obscura: false,
                demoted_to_obscura: true,
                reprobe_due: false,
                effective_yield: obscura_yield.unwrap_or(0.0),
                ewma_latency_ms: obscura_latency_ms.unwrap_or(0.0),
                obscura_yield,
                obscura_latency_ms,
                reason: "obscura_cooldown_active",
            };
        }
    }

    // 2. If currently re-probing and not yet confirmed, keep probing candidate.
    if let GraduationStage::ReprobingNative { candidate, .. } = state.stage {
        let cand_arm = state.arms[candidate.index()];
        return GraduationDecision {
            stage: state.stage,
            recommended_backend: candidate,
            promoted_over_obscura: false,
            demoted_to_obscura: false,
            reprobe_due: true,
            effective_yield: cand_arm.blended_yield(),
            ewma_latency_ms: cand_arm.ewma_latency_ms,
            obscura_yield,
            obscura_latency_ms,
            reason: "reprobing_native_candidate",
        };
    }

    // 3. Evaluate native graduation over Obscura:
    //    Promote Http / Tier15Ssr / NativeChrome once it has >= min observations,
    //    zero current consecutive failures, effective_yield >= Obscura's effective_yield
    //    (or >= graduation_yield_floor when Obscura has no baseline), and strictly lower
    //    EWMA latency than Obscura (when Obscura has latency observations).
    //    For NativeChrome on WAF/SPA domains where Http already failed and Obscura has
    //    no baseline, use the faster `min_native_browser_graduation_observations` (2).
    let http_regressed = state.arms[FetchBackend::Http.index()].consecutive_failures > 0;
    let mut best_grad: Option<(FetchBackend, f64, f64)> = None;
    for b in FetchBackend::NATIVE_TIERS {
        let arm = state.arms[b.index()];
        let required_obs =
            if b == FetchBackend::NativeChrome && obscura.observations == 0 && http_regressed {
                cfg.min_native_browser_graduation_observations
                    .min(cfg.min_graduation_observations)
                    .max(1)
            } else {
                cfg.min_graduation_observations
            };
        if arm.observations < required_obs || arm.consecutive_failures > 0 {
            continue;
        }
        let native_yield = arm.blended_yield();
        let qualifies = match (obscura_yield, obscura_latency_ms) {
            (Some(obs_y), Some(obs_lat)) => {
                native_yield >= obs_y && (obs_lat <= 0.0 || arm.ewma_latency_ms < obs_lat)
            }
            _ => native_yield >= cfg.graduation_yield_floor,
        };
        if !qualifies {
            continue;
        }
        let replace = match best_grad {
            None => true,
            Some((prev_b, prev_y, prev_lat)) => {
                // Prefer higher yield, then lower latency, then lighter tier.
                if (native_yield - prev_y).abs() > 1e-6 {
                    native_yield > prev_y
                } else if (arm.ewma_latency_ms - prev_lat).abs() > 1.0 {
                    arm.ewma_latency_ms < prev_lat
                } else {
                    b.index() < prev_b.index()
                }
            }
        };
        if replace {
            best_grad = Some((b, native_yield, arm.ewma_latency_ms));
        }
    }

    if let Some((winner, y, lat)) = best_grad {
        return GraduationDecision {
            stage: GraduationStage::GraduatedNative(winner),
            recommended_backend: winner,
            promoted_over_obscura: true,
            demoted_to_obscura: false,
            reprobe_due: false,
            effective_yield: y,
            ewma_latency_ms: lat,
            obscura_yield,
            obscura_latency_ms,
            reason: if obscura.observations > 0 {
                "native_graduated_over_obscura"
            } else {
                "native_graduated_direct"
            },
        };
    }

    // 3b. Preserve an active GraduatedNative stage across a single transient failure
    //     so that a second consecutive regression cleanly triggers immediate demotion,
    //     while marking `promoted_over_obscura: false` during probation.
    if let GraduationStage::GraduatedNative(native) = state.stage {
        let arm = state.arms[native.index()];
        if arm.consecutive_failures < cfg.demotion_consecutive_failures {
            return GraduationDecision {
                stage: state.stage,
                recommended_backend: native,
                promoted_over_obscura: false,
                demoted_to_obscura: false,
                reprobe_due: false,
                effective_yield: arm.blended_yield(),
                ewma_latency_ms: arm.ewma_latency_ms,
                obscura_yield,
                obscura_latency_ms,
                reason: "graduated_native_grace_retry",
            };
        }
    }

    // 4. Default exploring state: recommend the lightest non-failing native tier, or Obscura.
    for b in FetchBackend::NATIVE_TIERS {
        let arm = state.arms[b.index()];
        if arm.consecutive_failures < cfg.demotion_consecutive_failures {
            return GraduationDecision {
                stage: GraduationStage::Exploring,
                recommended_backend: b,
                promoted_over_obscura: false,
                demoted_to_obscura: false,
                reprobe_due: false,
                effective_yield: arm.blended_yield(),
                ewma_latency_ms: arm.ewma_latency_ms,
                obscura_yield,
                obscura_latency_ms,
                reason: "exploring_native_ladder",
            };
        }
    }

    if cfg.allow_obscura_fallback {
        GraduationDecision {
            stage: GraduationStage::Exploring,
            recommended_backend: FetchBackend::Obscura,
            promoted_over_obscura: false,
            demoted_to_obscura: false,
            reprobe_due: false,
            effective_yield: obscura_yield.unwrap_or(0.0),
            ewma_latency_ms: obscura_latency_ms.unwrap_or(0.0),
            obscura_yield,
            obscura_latency_ms,
            reason: "native_tiers_failing_obscura_ready",
        }
    } else {
        let chrome = state.arms[FetchBackend::NativeChrome.index()];
        GraduationDecision {
            stage: GraduationStage::Exploring,
            recommended_backend: FetchBackend::NativeChrome,
            promoted_over_obscura: false,
            demoted_to_obscura: false,
            reprobe_due: false,
            effective_yield: chrome.blended_yield(),
            ewma_latency_ms: chrome.ewma_latency_ms,
            obscura_yield,
            obscura_latency_ms,
            reason: "native_tiers_failing_chrome_default",
        }
    }
}

/// Deterministic optimistic cold-start UCB prior scores (zero transcendental math).
#[inline]
fn cold_start_ucb_scores(cfg: &GraduationConfig) -> [f64; FetchBackend::COUNT] {
    let base = 1.0 + cfg.ucb_exploration_c;
    [
        base - FetchBackend::Http.base_cost_weight() * 0.35,
        base - FetchBackend::Tier15Ssr.base_cost_weight() * 0.35,
        base - FetchBackend::NativeChrome.base_cost_weight() * 0.35,
        base - FetchBackend::Obscura.base_cost_weight() * 0.35,
    ]
}

/// Zero-allocation cold-start graduation decision for unseen domains.
#[inline]
const fn cold_start_graduation_decision() -> GraduationDecision {
    GraduationDecision {
        stage: GraduationStage::Exploring,
        recommended_backend: FetchBackend::Http,
        promoted_over_obscura: false,
        demoted_to_obscura: false,
        reprobe_due: false,
        effective_yield: 0.0,
        ewma_latency_ms: 0.0,
        obscura_yield: None,
        obscura_latency_ms: None,
        reason: "exploring_native_ladder",
    }
}

/// Filter candidate backends according to `cfg.allow_obscura_fallback` with
/// zero heap allocations.
///
/// When `cfg.allow_obscura_fallback` is `false`, `FetchBackend::Obscura` is
/// excluded from automatic selection/fallback unless the caller explicitly
/// pinned Obscura as the sole candidate (e.g. `--obscura-path`).
#[inline]
fn effective_candidates(
    available: &[FetchBackend],
    cfg: &GraduationConfig,
) -> ([FetchBackend; FetchBackend::COUNT], usize) {
    let mut buf = [FetchBackend::Http; FetchBackend::COUNT];
    let mut len = 0usize;
    let source = if available.is_empty() {
        if cfg.allow_obscura_fallback {
            &FetchBackend::ALL[..]
        } else {
            &FetchBackend::NATIVE_TIERS[..]
        }
    } else {
        available
    };
    let has_native = source.iter().any(|b| b.is_native());
    for &b in source {
        if !cfg.allow_obscura_fallback && b == FetchBackend::Obscura && has_native {
            continue;
        }
        if len < FetchBackend::COUNT && !buf[..len].contains(&b) {
            buf[len] = b;
            len += 1;
        }
    }
    if len == 0 {
        buf[0] = FetchBackend::NativeChrome;
        len = 1;
    }
    (buf, len)
}

/// Zero-allocation cold-start backend selection for unseen domains.
#[inline]
fn cold_start_backend_selection(
    available: &[FetchBackend],
    cfg: &GraduationConfig,
) -> BackendSelection {
    let (cand_buf, cand_len) = effective_candidates(available, cfg);
    let candidates = &cand_buf[..cand_len];
    let ucb_scores = cold_start_ucb_scores(cfg);
    // Cold-start priors are strictly ordered Http > Tier15Ssr > NativeChrome > Obscura,
    // so the candidate with the smallest `index()` is always the UCB winner.
    let mut primary = candidates[0];
    for &b in &candidates[1..] {
        if b.index() < primary.index() {
            primary = b;
        }
    }
    BackendSelection {
        primary,
        fallback_chain: build_fallback_chain(primary, candidates, false),
        ucb_scores,
        graduation: cold_start_graduation_decision(),
        is_reprobe: false,
        reason: "ucb_optimal_selected",
    }
}

/// Compute deterministic UCB1 + latency/cost/failure-decayed scores for all 4 backends.
#[inline]
pub fn compute_ucb_scores(
    state: &DomainBanditState,
    now_secs: u64,
    cfg: &GraduationConfig,
) -> [f64; FetchBackend::COUNT] {
    if state.total_observations == 0 {
        return cold_start_ucb_scores(cfg);
    }
    let mut scores = [0.0f64; FetchBackend::COUNT];
    let log_total = (state.total_observations as f64).ln() + 1.0;
    let cold_base = 1.0 + cfg.ucb_exploration_c;
    let inv_lat_scale = 1.0 / cfg.latency_penalty_scale_ms.max(1.0);

    for b in FetchBackend::ALL {
        let idx = b.index();
        let arm = state.arms[idx];
        if arm.observations == 0 {
            // Deterministic optimistic cold-start prior ordered Http > Tier15Ssr > NativeChrome > Obscura.
            scores[idx] = cold_base - b.base_cost_weight() * 0.35;
        } else {
            let exploit = arm.blended_yield();
            let explore = cfg.ucb_exploration_c * (log_total / arm.observations as f64).sqrt();
            let latency_pen =
                cfg.latency_penalty_weight * (arm.ewma_latency_ms * inv_lat_scale).min(2.0);
            let cost_pen = b.base_cost_weight() * 0.15;
            let failure_pen =
                arm.decayed_failure_penalty(now_secs, cfg.failure_decay_half_life_secs);
            scores[idx] = exploit + explore - latency_pen - cost_pen - failure_pen;
        }
    }
    scores
}

#[inline]
fn contains_backend(available: &[FetchBackend], target: FetchBackend) -> bool {
    available.contains(&target)
}

#[inline]
fn build_fallback_chain(
    primary: FetchBackend,
    available: &[FetchBackend],
    prefer_obscura_next: bool,
) -> [Option<FetchBackend>; 3] {
    let mut chain = [None; 3];
    let mut len = 0usize;

    let mut push = |b: FetchBackend| {
        if b == primary || !contains_backend(available, b) || len >= 3 {
            return;
        }
        if !chain[..len].contains(&Some(b)) {
            chain[len] = Some(b);
            len += 1;
        }
    };

    if prefer_obscura_next {
        push(FetchBackend::Obscura);
    }

    // Escalate upward through higher tiers first (Http -> Tier15Ssr -> NativeChrome -> Obscura).
    let mut cur = primary.next_fallback();
    while let Some(next) = cur {
        push(next);
        cur = next.next_fallback();
    }
    // Include any remaining available backends in enum order as final fallbacks.
    for &b in available {
        push(b);
    }
    chain
}

/// Deterministic UCB / Graduation backend selector.
///
/// Always selects from `available` (defaults to [`FetchBackend::ALL`] if empty)
/// with zero heap allocations.
pub fn choose_optimal_backend(
    state: &DomainBanditState,
    available: &[FetchBackend],
    now_secs: u64,
    cfg: &GraduationConfig,
) -> BackendSelection {
    let (cand_buf, cand_len) = effective_candidates(available, cfg);
    let candidates = &cand_buf[..cand_len];

    let graduation = evaluate_obscura_graduation(state, now_secs, cfg);
    let ucb_scores = compute_ucb_scores(state, now_secs, cfg);

    // 1. Respect graduation state machine decisions when the recommended arm is available.
    match graduation.stage {
        GraduationStage::ObscuraFallback { .. }
            if contains_backend(candidates, FetchBackend::Obscura) =>
        {
            return BackendSelection {
                primary: FetchBackend::Obscura,
                fallback_chain: build_fallback_chain(FetchBackend::Obscura, candidates, false),
                ucb_scores,
                graduation,
                is_reprobe: false,
                reason: "obscura_fallback_active",
            };
        }
        GraduationStage::ReprobingNative { candidate, .. }
            if contains_backend(candidates, candidate) =>
        {
            return BackendSelection {
                primary: candidate,
                fallback_chain: build_fallback_chain(candidate, candidates, true),
                ucb_scores,
                graduation,
                is_reprobe: true,
                reason: "time_decayed_native_reprobe",
            };
        }
        GraduationStage::GraduatedNative(native) if contains_backend(candidates, native) => {
            return BackendSelection {
                primary: native,
                fallback_chain: build_fallback_chain(native, candidates, false),
                ucb_scores,
                graduation,
                is_reprobe: false,
                reason: "graduated_native_selected",
            };
        }
        _ => {}
    }

    // 2. Exploratory UCB selection: skip native arms currently in active consecutive-failure
    //    streak (unless failure penalty has decayed below threshold or no alternative exists).
    let mut best: Option<(FetchBackend, f64)> = None;
    for &b in candidates {
        let arm = state.arms[b.index()];
        let active_regression = b.is_native()
            && arm.consecutive_failures >= cfg.demotion_consecutive_failures
            && arm.decayed_failure_penalty(now_secs, cfg.failure_decay_half_life_secs) >= 0.45;
        if active_regression {
            continue;
        }
        let s = ucb_scores[b.index()];
        let take = match best {
            None => true,
            Some((prev_b, prev_s)) => {
                if (s - prev_s).abs() > 1e-12 {
                    s > prev_s
                } else {
                    b.index() < prev_b.index()
                }
            }
        };
        if take {
            best = Some((b, s));
        }
    }

    // Fallback if every candidate was filtered as actively regressing.
    let (primary, reason) = match best {
        Some((b, _)) => (b, "ucb_optimal_selected"),
        None => {
            let mut fallback_best = candidates[0];
            let mut fallback_score = ucb_scores[fallback_best.index()];
            for &b in &candidates[1..] {
                let s = ucb_scores[b.index()];
                if s > fallback_score {
                    fallback_score = s;
                    fallback_best = b;
                }
            }
            (fallback_best, "ucb_all_degraded_fallback")
        }
    };

    BackendSelection {
        primary,
        fallback_chain: build_fallback_chain(primary, candidates, false),
        ucb_scores,
        graduation,
        is_reprobe: false,
        reason,
    }
}

/// Normalize a URL or host string to a lowercase domain key without port.
/// Returns `Cow::Borrowed` on already-normalized lowercase domains (zero allocation).
#[inline]
pub fn normalize_domain(domain_or_url: &str) -> Cow<'_, str> {
    let (host, _) = extract_host_and_first_segment(domain_or_url);
    host
}

/// Maximum byte length retained for a first path segment key in [`RenderingTypePredictor`].
const MAX_FIRST_SEGMENT_BYTES: usize = 64;

/// Extract `(normalized_host, first_path_segment)` from a URL or host string.
///
/// Returns `Cow::Borrowed` for already-lowercase hosts and a borrowed `&str`
/// slice for the first non-empty path segment (e.g. `docs.rs/tokio/latest` ->
/// `("docs.rs", "tokio")`, `github.com/issues/123` -> `("github.com", "issues")`,
/// `example.com/` -> `("example.com", "")`). **Zero heap allocations** on
/// already-lowercase URLs.
#[inline]
pub fn extract_host_and_first_segment(domain_or_url: &str) -> (Cow<'_, str>, &str) {
    let trimmed = domain_or_url.trim();
    let bytes = trimmed.as_bytes();
    let without_scheme = if bytes.len() > 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        &trimmed[8..]
    } else if bytes.len() > 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        &trimmed[7..]
    } else {
        trimmed
    };

    let ws_bytes = without_scheme.as_bytes();
    let authority_end = ws_bytes
        .iter()
        .position(|&b| b == b'/' || b == b'?' || b == b'#')
        .unwrap_or(ws_bytes.len());
    let authority = &without_scheme[..authority_end];
    let auth_bytes = authority.as_bytes();
    let after_userinfo = match auth_bytes.iter().rposition(|&b| b == b'@') {
        Some(pos) => &authority[pos + 1..],
        None => authority,
    };
    let ui_bytes = after_userinfo.as_bytes();
    let host = if ui_bytes.first() == Some(&b'[') {
        after_userinfo
    } else {
        match ui_bytes.iter().rposition(|&b| b == b':') {
            Some(colon) => &after_userinfo[..colon],
            None => after_userinfo,
        }
    };
    let host = host.trim_end_matches('.');
    let host_cow = if host.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(host.to_ascii_lowercase())
    } else {
        Cow::Borrowed(host)
    };

    let mut first_segment = "";
    if authority_end < ws_bytes.len() && ws_bytes[authority_end] == b'/' {
        let after_slash = &without_scheme[authority_end + 1..];
        let trimmed_path = after_slash.trim_start_matches('/');
        let seg_end = trimmed_path
            .as_bytes()
            .iter()
            .position(|&b| b == b'/' || b == b'?' || b == b'#')
            .unwrap_or(trimmed_path.len());
        let raw_seg = &trimmed_path[..seg_end];
        if raw_seg.len() <= MAX_FIRST_SEGMENT_BYTES {
            first_segment = raw_seg;
        } else {
            let mut cut = MAX_FIRST_SEGMENT_BYTES;
            while cut > 0 && !raw_seg.is_char_boundary(cut) {
                cut -= 1;
            }
            first_segment = &raw_seg[..cut];
        }
    }

    (host_cow, first_segment)
}

/// High-level rendering tier predicted by [`RenderingTypePredictor`] (L7-05).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RenderingType {
    /// Direct HTTP response without JS execution.
    Http = 0,
    /// Tier 1.5 zero-browser SSR hydration (`__NEXT_DATA__`, JSON-LD, etc.).
    Tier15 = 1,
    /// Full browser rendering (Native Chrome / CDP).
    Browser = 2,
}

impl RenderingType {
    pub const COUNT: usize = 3;
    pub const ALL: [Self; Self::COUNT] = [Self::Http, Self::Tier15, Self::Browser];

    #[inline]
    pub const fn index(self) -> usize {
        self as usize
    }

    #[inline]
    pub const fn from_fetch_backend(backend: FetchBackend) -> Self {
        match backend {
            FetchBackend::Http => Self::Http,
            FetchBackend::Tier15Ssr => Self::Tier15,
            FetchBackend::NativeChrome | FetchBackend::Obscura => Self::Browser,
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn to_fetch_backend(self) -> FetchBackend {
        match self {
            Self::Http => FetchBackend::Http,
            Self::Tier15 => FetchBackend::Tier15Ssr,
            Self::Browser => FetchBackend::NativeChrome,
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Tier15 => "tier15",
            Self::Browser => "browser",
        }
    }
}

/// Configuration for the domain + first-path-segment [`RenderingTypePredictor`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct PredictorConfig {
    /// EWMA smoothing factor (`0.40` default).
    pub ewma_alpha: f64,
    /// Initial confidence assigned on the first observed success (`0.75` default)
    /// so 2nd+ pages on the same `(host, first_path_segment)` skip wasted tier fallbacks.
    pub initial_success_score: f64,
    /// Minimum time-decayed EWMA confidence required to emit a prediction (`0.65` default).
    pub min_confidence: f64,
    /// Exponential half-life in seconds for decaying stale entries (`1800` = 30 min default).
    pub stale_half_life_secs: u64,
    /// Hard TTL in seconds after which stale entries return `None` (`86_400` = 24h default).
    pub max_ttl_secs: u64,
    /// Bounded entry capacity (`8_192` default).
    pub max_entries: usize,
}

impl Default for PredictorConfig {
    fn default() -> Self {
        Self {
            ewma_alpha: 0.40,
            initial_success_score: 0.75,
            min_confidence: 0.65,
            stale_half_life_secs: 1_800,
            max_ttl_secs: 86_400,
            max_entries: 8_192,
        }
    }
}

/// Per-`(host, first_path_segment)` EWMA confidence state.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct RenderingTypeEntry {
    pub scores: [f64; RenderingType::COUNT],
    pub observations: u64,
    pub last_updated_secs: u64,
}

/// Actionable rendering-tier prediction returned by [`RenderingTypePredictor::predict`].
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct RenderingPrediction {
    pub rendering_type: RenderingType,
    pub confidence: f64,
    pub observations: u64,
    pub matched_segment: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PredictorKey {
    host: String,
    segment: String,
}

trait PredictorKeyLookup {
    fn key_parts(&self) -> (&str, &str);
}

impl PredictorKeyLookup for PredictorKey {
    #[inline]
    fn key_parts(&self) -> (&str, &str) {
        (self.host.as_str(), self.segment.as_str())
    }
}

struct PredictorKeyRef<'a> {
    host: &'a str,
    segment: &'a str,
}

impl PredictorKeyLookup for PredictorKeyRef<'_> {
    #[inline]
    fn key_parts(&self) -> (&str, &str) {
        (self.host, self.segment)
    }
}

impl PartialEq for dyn PredictorKeyLookup + '_ {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        let (ah, as_) = self.key_parts();
        let (bh, bs) = other.key_parts();
        as_ == bs && ah == bh
    }
}

impl Eq for dyn PredictorKeyLookup + '_ {}

impl std::hash::Hash for dyn PredictorKeyLookup + '_ {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let (h, s) = self.key_parts();
        state.write(h.as_bytes());
        state.write_u8(0xff);
        state.write(s.as_bytes());
    }
}

impl std::hash::Hash for PredictorKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        (self as &dyn PredictorKeyLookup).hash(state);
    }
}

impl<'a> std::borrow::Borrow<dyn PredictorKeyLookup + 'a> for PredictorKey {
    #[inline]
    fn borrow(&self) -> &(dyn PredictorKeyLookup + 'a) {
        self
    }
}

/// Lightweight, zero-allocation-lookup rendering-tier predictor keyed by
/// `(host, first_path_segment)` (e.g. `docs.rs/tokio` vs `github.com/issues`)
/// using EWMA confidence with exponential stale-entry decay (L7-05).
#[derive(Clone, Debug)]
pub struct RenderingTypePredictor {
    entries: HashMap<PredictorKey, RenderingTypeEntry>,
    pub config: PredictorConfig,
}

impl Default for RenderingTypePredictor {
    fn default() -> Self {
        Self::new(PredictorConfig::default())
    }
}

impl RenderingTypePredictor {
    pub fn new(config: PredictorConfig) -> Self {
        Self {
            entries: HashMap::new(),
            config,
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Zero-allocation lookup predicting the best [`RenderingType`] for `url_or_host`
    /// at `now_secs`, applying exponential stale-entry decay.
    #[inline]
    pub fn predict(&self, url_or_host: &str, now_secs: u64) -> Option<RenderingPrediction> {
        if self.entries.is_empty() {
            return None;
        }
        let (host, segment) = extract_host_and_first_segment(url_or_host);
        if host.is_empty() {
            return None;
        }
        let lookup = PredictorKeyRef {
            host: host.as_ref(),
            segment,
        };
        let entry = self.entries.get(&lookup as &dyn PredictorKeyLookup)?;
        let age = now_secs.saturating_sub(entry.last_updated_secs);
        if age >= self.config.max_ttl_secs {
            return None;
        }
        let decay = if age == 0 {
            1.0
        } else {
            let hl = self.config.stale_half_life_secs.max(1) as f64;
            (-(age as f64) / hl).exp2()
        };

        let mut best_type = RenderingType::Http;
        let mut raw_best = 0.0f64;
        for rt in RenderingType::ALL {
            let s = entry.scores[rt.index()];
            if s > raw_best {
                raw_best = s;
                best_type = rt;
            }
        }
        let best_score = raw_best * decay;
        if best_score >= self.config.min_confidence {
            Some(RenderingPrediction {
                rendering_type: best_type,
                confidence: best_score,
                observations: entry.observations,
                matched_segment: !segment.is_empty(),
            })
        } else {
            None
        }
    }

    /// Record an observed rendering outcome for `(host, first_path_segment)`,
    /// decaying any prior stale EWMA scores before applying the new sample.
    pub fn record(
        &mut self,
        url_or_host: &str,
        rendering_type: RenderingType,
        success: bool,
        now_secs: u64,
    ) {
        let (host, segment) = extract_host_and_first_segment(url_or_host);
        if host.is_empty() {
            return;
        }
        let alpha = self.config.ewma_alpha.clamp(0.05, 1.0);
        let init_score = self.config.initial_success_score.clamp(0.1, 1.0);
        let hl = self.config.stale_half_life_secs.max(1) as f64;
        let max_ttl = self.config.max_ttl_secs;

        let apply_update = |entry: &mut RenderingTypeEntry| {
            let age = now_secs.saturating_sub(entry.last_updated_secs);
            if entry.observations > 0 {
                if age >= max_ttl {
                    entry.scores = [0.0; RenderingType::COUNT];
                } else if age > 0 {
                    let decay = (-(age as f64) / hl).exp2();
                    for s in &mut entry.scores {
                        *s *= decay;
                    }
                }
            }
            let idx = rendering_type.index();
            if success {
                if entry.observations == 0 || entry.scores[idx] < 1e-6 {
                    entry.scores[idx] = init_score;
                } else {
                    entry.scores[idx] = alpha * 1.0 + (1.0 - alpha) * entry.scores[idx];
                }
                // Dampen competing tiers slightly so a newly winning tier takes over cleanly.
                for (i, s) in entry.scores.iter_mut().enumerate() {
                    if i != idx {
                        *s *= 1.0 - alpha * 0.5;
                    }
                }
            } else {
                entry.scores[idx] *= 1.0 - alpha;
            }
            entry.observations = entry.observations.saturating_add(1);
            entry.last_updated_secs = entry.last_updated_secs.max(now_secs);
        };

        let lookup = PredictorKeyRef {
            host: host.as_ref(),
            segment,
        };
        if let Some(existing) = self.entries.get_mut(&lookup as &dyn PredictorKeyLookup) {
            apply_update(existing);
            return;
        }
        if self.entries.len() >= self.config.max_entries.max(1) {
            self.evict_oldest();
        }
        let mut entry = RenderingTypeEntry::default();
        apply_update(&mut entry);
        self.entries.insert(
            PredictorKey {
                host: host.into_owned(),
                segment: segment.to_owned(),
            },
            entry,
        );
    }

    /// Remove entries whose age exceeds `max_ttl_secs`. Returns the number pruned.
    #[allow(dead_code)]
    pub fn prune_stale(&mut self, now_secs: u64) -> usize {
        let before = self.entries.len();
        let max_ttl = self.config.max_ttl_secs;
        self.entries
            .retain(|_, entry| now_secs.saturating_sub(entry.last_updated_secs) < max_ttl);
        before - self.entries.len()
    }

    fn evict_oldest(&mut self) {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_updated_secs)
            .map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            self.entries.remove(&k);
        }
    }
}

/// Multi-domain adaptive backend ledger with bounded capacity.
#[derive(Clone, Debug)]
pub struct DomainLedger {
    domains: HashMap<String, DomainBanditState>,
    pub predictor: RenderingTypePredictor,
    pub config: GraduationConfig,
    pub max_domains: usize,
}

impl Default for DomainLedger {
    fn default() -> Self {
        Self::new(GraduationConfig::default())
    }
}

impl DomainLedger {
    pub const DEFAULT_MAX_DOMAINS: usize = 4_096;

    pub fn new(config: GraduationConfig) -> Self {
        Self {
            domains: HashMap::new(),
            predictor: RenderingTypePredictor::default(),
            config,
            max_domains: Self::DEFAULT_MAX_DOMAINS,
        }
    }

    /// Zero-allocation `(host, first_path_segment)` rendering-type prediction.
    #[inline]
    pub fn predict_rendering_type(
        &self,
        url_or_host: &str,
        now_secs: u64,
    ) -> Option<RenderingPrediction> {
        self.predictor.predict(url_or_host, now_secs)
    }

    /// Record a rendering outcome into the `(host, first_path_segment)` predictor.
    #[allow(dead_code)]
    #[inline]
    pub fn record_rendering_outcome(
        &mut self,
        url_or_host: &str,
        rendering_type: RenderingType,
        success: bool,
        now_secs: u64,
    ) {
        self.predictor
            .record(url_or_host, rendering_type, success, now_secs);
    }

    #[allow(dead_code)]
    #[inline]
    pub fn len(&self) -> usize {
        self.domains.len()
    }

    #[allow(dead_code)]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.domains.is_empty()
    }

    #[inline]
    pub fn domain_state(&self, domain_or_url: &str) -> Option<&DomainBanditState> {
        let key = normalize_domain(domain_or_url);
        if key.is_empty() {
            return None;
        }
        self.domains.get(key.as_ref())
    }

    /// Evaluate Obscura graduation status for a domain (zero allocation on unknown domain).
    #[allow(dead_code)]
    #[inline]
    pub fn evaluate_obscura_graduation(
        &self,
        domain_or_url: &str,
        now_secs: u64,
    ) -> GraduationDecision {
        match self.domain_state(domain_or_url) {
            Some(state) => evaluate_obscura_graduation(state, now_secs, &self.config),
            None => cold_start_graduation_decision(),
        }
    }

    /// Choose the optimal backend for a domain (zero allocation on known lowercase or unknown domains).
    #[inline]
    pub fn choose_optimal_backend(
        &self,
        domain_or_url: &str,
        available: &[FetchBackend],
        now_secs: u64,
    ) -> BackendSelection {
        match self.domain_state(domain_or_url) {
            Some(state) => choose_optimal_backend(state, available, now_secs, &self.config),
            None => cold_start_backend_selection(available, &self.config),
        }
    }

    /// Record a fetch observation for `domain_or_url` and update its bandit / graduation state
    /// as well as the `(host, first_path_segment)` [`RenderingTypePredictor`].
    pub fn record_observation(
        &mut self,
        domain_or_url: &str,
        obs: BackendObservation,
    ) -> GraduationDecision {
        self.predictor.record(
            domain_or_url,
            RenderingType::from_fetch_backend(obs.backend),
            obs.outcome.is_effective_success(),
            obs.timestamp_secs,
        );
        let key = normalize_domain(domain_or_url);
        if key.is_empty() {
            let mut empty = DomainBanditState::default();
            return empty.record_observation(obs, &self.config);
        }
        if let Some(state) = self.domains.get_mut(key.as_ref()) {
            return state.record_observation(obs, &self.config);
        }
        if self.domains.len() >= self.max_domains.max(1) {
            self.evict_oldest_domain();
        }
        let mut state = DomainBanditState::default();
        let decision = state.record_observation(obs, &self.config);
        self.domains.insert(key.into_owned(), state);
        decision
    }

    fn evict_oldest_domain(&mut self) {
        let oldest = self
            .domains
            .iter()
            .min_by_key(|(_, st)| {
                st.arms
                    .iter()
                    .map(|a| a.last_updated_secs)
                    .max()
                    .unwrap_or(0)
            })
            .map(|(k, _)| k.clone());
        if let Some(k) = oldest {
            self.domains.remove(&k);
        }
    }

    /// Serialize domain ledger state to JSON for persistence inside `BrainMeta`.
    #[allow(dead_code)]
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        for (domain, state) in &self.domains {
            if state.total_observations > 0 {
                map.insert(domain.clone(), state.to_json());
            }
        }
        Value::Object(map)
    }

    /// Deserialize domain ledger state from JSON (gracefully ignores malformed entries).
    #[allow(dead_code)]
    pub fn from_json(val: &Value) -> Self {
        let mut ledger = Self::default();
        if let Some(obj) = val.as_object() {
            for (domain, entry) in obj {
                let norm = normalize_domain(domain);
                if norm.is_empty() {
                    continue;
                }
                if let Some(state) = DomainBanditState::from_json(entry) {
                    ledger.domains.insert(norm.into_owned(), state);
                }
            }
        }
        ledger
    }
}

/// Process-wide lightweight in-memory domain ledger used by `network/` fetch planning.
///
/// Zero disk I/O and zero startup cost: initialized lazily on first access.
static GLOBAL_DOMAIN_LEDGER: OnceLock<RwLock<DomainLedger>> = OnceLock::new();

#[inline]
pub(crate) fn global_ledger() -> &'static RwLock<DomainLedger> {
    GLOBAL_DOMAIN_LEDGER.get_or_init(|| {
        let cfg = GraduationConfig::default()
            .with_obscura_fallback(rustscrapling_browser::obscura_fallback_allowed());
        RwLock::new(DomainLedger::new(cfg))
    })
}

#[inline]
pub(crate) fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hint::black_box;
    use std::time::Instant;

    #[test]
    fn cold_start_prefers_http_fast_path_with_full_escalation_chain() {
        let ledger = DomainLedger::default();
        let sel = ledger.choose_optimal_backend(
            "https://docs.rust-lang.org/std/",
            &FetchBackend::ALL,
            1_700_000_000,
        );
        assert_eq!(sel.primary, FetchBackend::Http);
        assert_eq!(sel.graduation.stage, GraduationStage::Exploring);
        assert!(!sel.is_reprobe);
        let chain: Vec<FetchBackend> = sel.fallbacks().collect();
        // Default config excludes Obscura from automatic fallback chain.
        assert_eq!(
            chain,
            vec![FetchBackend::Tier15Ssr, FetchBackend::NativeChrome]
        );
        // Explicit opt-in restores Obscura at the tail of the fallback chain.
        let opt_in = DomainLedger::new(GraduationConfig::default().with_obscura_fallback(true));
        let sel_opt_in = opt_in.choose_optimal_backend(
            "https://docs.rust-lang.org/std/",
            &FetchBackend::ALL,
            1_700_000_000,
        );
        let chain_opt_in: Vec<FetchBackend> = sel_opt_in.fallbacks().collect();
        assert_eq!(
            chain_opt_in,
            vec![
                FetchBackend::Tier15Ssr,
                FetchBackend::NativeChrome,
                FetchBackend::Obscura,
            ]
        );
        assert!(
            sel.ucb_scores[FetchBackend::Http.index()]
                > sel.ucb_scores[FetchBackend::Tier15Ssr.index()]
        );
        assert!(
            sel.ucb_scores[FetchBackend::Tier15Ssr.index()]
                > sel.ucb_scores[FetchBackend::NativeChrome.index()]
        );
        assert!(
            sel.ucb_scores[FetchBackend::NativeChrome.index()]
                > sel.ucb_scores[FetchBackend::Obscura.index()]
        );
    }

    #[test]
    fn native_graduates_over_obscura_when_yield_matches_and_latency_is_lower() {
        let mut ledger = DomainLedger::default();
        let domain = "news.example.com";
        let t0 = 1_700_000_000u64;

        // Establish Obscura baseline: 100% effective yield, 1800ms latency.
        for i in 0..4 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::Obscura,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 1_800,
                    meaningful_chars: 4_500,
                    timestamp_secs: t0 + i,
                },
            );
        }

        // NativeChrome achieves same 100% yield at 550ms latency across 4 observations.
        let mut last_decision = None;
        for i in 0..4 {
            last_decision = Some(ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::NativeChrome,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 550,
                    meaningful_chars: 4_500,
                    timestamp_secs: t0 + 10 + i,
                },
            ));
        }

        let dec = last_decision.unwrap();
        assert_eq!(
            dec.stage,
            GraduationStage::GraduatedNative(FetchBackend::NativeChrome)
        );
        assert!(dec.promoted_over_obscura);
        assert_eq!(dec.reason, "native_graduated_over_obscura");

        // Now Http achieves 100% yield at 120ms -> promotes even further to Http!
        for i in 0..4 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::Http,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 120,
                    meaningful_chars: 4_500,
                    timestamp_secs: t0 + 20 + i,
                },
            );
        }

        let sel = ledger.choose_optimal_backend(domain, &FetchBackend::ALL, t0 + 30);
        assert_eq!(sel.primary, FetchBackend::Http);
        assert_eq!(
            sel.graduation.stage,
            GraduationStage::GraduatedNative(FetchBackend::Http)
        );
        assert!(sel.graduation.promoted_over_obscura);
    }

    #[test]
    fn native_does_not_graduate_if_slower_or_lower_yield_than_obscura() {
        let mut ledger = DomainLedger::default();
        let domain = "strict.example.com";
        let t0 = 1_700_000_000u64;

        // Obscura: 100% yield, 900ms latency.
        for i in 0..4 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::Obscura,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 900,
                    meaningful_chars: 3_000,
                    timestamp_secs: t0 + i,
                },
            );
        }

        // NativeChrome: 100% yield, but SLOWER (1200ms) -> must NOT graduate over Obscura.
        for i in 0..4 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::NativeChrome,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 1_200,
                    meaningful_chars: 3_000,
                    timestamp_secs: t0 + 10 + i,
                },
            );
        }
        let dec = ledger.evaluate_obscura_graduation(domain, t0 + 20);
        assert!(!dec.promoted_over_obscura);
        assert_eq!(dec.stage, GraduationStage::Exploring);

        // Http: fast (100ms), 3 successes + 1 soft-404 + 1 success (5 obs, 0 consecutive failures,
        // but blended yield < Obscura's 1.0) -> must NOT graduate over Obscura.
        for i in 0..3 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::Http,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 100,
                    meaningful_chars: 3_000,
                    timestamp_secs: t0 + 30 + i,
                },
            );
        }
        ledger.record_observation(
            domain,
            BackendObservation {
                backend: FetchBackend::Http,
                outcome: OutcomeKind::BotWallOrSoft404,
                latency_ms: 100,
                meaningful_chars: 0,
                timestamp_secs: t0 + 34,
            },
        );
        ledger.record_observation(
            domain,
            BackendObservation {
                backend: FetchBackend::Http,
                outcome: OutcomeKind::EffectiveSuccess,
                latency_ms: 100,
                meaningful_chars: 3_000,
                timestamp_secs: t0 + 35,
            },
        );
        let dec2 = ledger.evaluate_obscura_graduation(domain, t0 + 36);
        assert!(!dec2.promoted_over_obscura);
        assert_eq!(dec2.stage, GraduationStage::Exploring);
    }

    #[test]
    fn consecutive_bot_wall_demotes_immediately_and_recovers_via_time_decayed_reprobe() {
        let mut ledger = DomainLedger::new(GraduationConfig::default().with_obscura_fallback(true));
        let domain = "protected.example.com";
        let t0 = 1_700_000_000u64;

        // 1. Graduate Http cleanly.
        for i in 0..4 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::Http,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 90,
                    meaningful_chars: 5_000,
                    timestamp_secs: t0 + i,
                },
            );
        }
        assert_eq!(
            ledger.evaluate_obscura_graduation(domain, t0 + 5).stage,
            GraduationStage::GraduatedNative(FetchBackend::Http)
        );

        // 2. Two consecutive bot-wall/soft-404 regressions -> immediate demotion to Obscura.
        ledger.record_observation(
            domain,
            BackendObservation {
                backend: FetchBackend::Http,
                outcome: OutcomeKind::BotWallOrSoft404,
                latency_ms: 80,
                meaningful_chars: 0,
                timestamp_secs: t0 + 10,
            },
        );
        let demoted = ledger.record_observation(
            domain,
            BackendObservation {
                backend: FetchBackend::Http,
                outcome: OutcomeKind::BotWallOrSoft404,
                latency_ms: 85,
                meaningful_chars: 0,
                timestamp_secs: t0 + 11,
            },
        );
        assert!(demoted.demoted_to_obscura);
        assert!(matches!(
            demoted.stage,
            GraduationStage::ObscuraFallback {
                demotion_count: 1,
                ..
            }
        ));

        // 3. During cooldown (t0 + 100 < t0 + 11 + 300), Obscura is selected safely.
        let during_cd = ledger.choose_optimal_backend(domain, &FetchBackend::ALL, t0 + 100);
        assert_eq!(during_cd.primary, FetchBackend::Obscura);
        assert!(!during_cd.is_reprobe);

        // 4. After cooldown elapses (t0 + 11 + 300), time-decayed re-probe opens.
        let after_cd = ledger.choose_optimal_backend(domain, &FetchBackend::ALL, t0 + 320);
        assert!(after_cd.primary.is_native());
        assert!(after_cd.is_reprobe);
        assert_eq!(after_cd.fallback_chain[0], Some(FetchBackend::Obscura));

        // 5. Commit the re-probe stage and confirm 2 consecutive native successes graduate back out!
        let reprobe_candidate = after_cd.primary;
        // Record Obscura latency baseline so recovery checks faster native latency.
        ledger.record_observation(
            domain,
            BackendObservation {
                backend: FetchBackend::Obscura,
                outcome: OutcomeKind::EffectiveSuccess,
                latency_ms: 1_900,
                meaningful_chars: 5_000,
                timestamp_secs: t0 + 50,
            },
        );
        // Trigger re-probe transition at t0 + 320 via first native observation.
        // First advance stage by evaluating at t0 + 320.
        let dec_open = ledger.evaluate_obscura_graduation(domain, t0 + 320);
        assert!(dec_open.reprobe_due);
        ledger.domains.get_mut(domain).unwrap().stage = dec_open.stage;

        let s1 = ledger.record_observation(
            domain,
            BackendObservation {
                backend: reprobe_candidate,
                outcome: OutcomeKind::EffectiveSuccess,
                latency_ms: 110,
                meaningful_chars: 5_000,
                timestamp_secs: t0 + 321,
            },
        );
        assert_eq!(s1.reason, "reprobe_success_confirming");

        let s2 = ledger.record_observation(
            domain,
            BackendObservation {
                backend: reprobe_candidate,
                outcome: OutcomeKind::EffectiveSuccess,
                latency_ms: 105,
                meaningful_chars: 5_000,
                timestamp_secs: t0 + 322,
            },
        );
        assert!(s2.promoted_over_obscura);
        assert_eq!(
            s2.stage,
            GraduationStage::GraduatedNative(reprobe_candidate)
        );
        assert_eq!(s2.reason, "recovered_and_graduated_native");
    }

    #[test]
    fn failed_reprobe_returns_to_obscura_with_exponential_backoff() {
        let mut ledger = DomainLedger::new(GraduationConfig::default().with_obscura_fallback(true));
        let domain = "waf.example.com";
        let t0 = 1_700_000_000u64;

        for i in 0..4 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::Http,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 100,
                    meaningful_chars: 2_000,
                    timestamp_secs: t0 + i,
                },
            );
        }
        // Trigger demotion #1 (cooldown = 300s).
        for i in 0..2 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::Http,
                    outcome: OutcomeKind::ThinContent,
                    latency_ms: 95,
                    meaningful_chars: 20,
                    timestamp_secs: t0 + 10 + i,
                },
            );
        }
        let open = ledger.evaluate_obscura_graduation(domain, t0 + 320);
        assert!(open.reprobe_due);
        let cand = open.recommended_backend;
        ledger.domains.get_mut(domain).unwrap().stage = open.stage;

        // Re-probe hits bot wall -> immediately back to Obscura with demotion_count = 2 (600s cooldown).
        let back = ledger.record_observation(
            domain,
            BackendObservation {
                backend: cand,
                outcome: OutcomeKind::BotWallOrSoft404,
                latency_ms: 120,
                meaningful_chars: 0,
                timestamp_secs: t0 + 321,
            },
        );
        assert!(back.demoted_to_obscura);
        assert_eq!(
            back.stage,
            GraduationStage::ObscuraFallback {
                demoted_at_secs: t0 + 321,
                demotion_count: 2,
            }
        );
        // At +400s (< 600s), still in cooldown.
        assert!(
            !ledger
                .evaluate_obscura_graduation(domain, t0 + 721)
                .reprobe_due
        );
        // At +600s, re-probe opens again.
        assert!(
            ledger
                .evaluate_obscura_graduation(domain, t0 + 921)
                .reprobe_due
        );
    }

    #[test]
    fn json_roundtrip_preserves_bandit_and_graduation_state() {
        let mut ledger = DomainLedger::default();
        let t0 = 1_700_000_000u64;
        for i in 0..4 {
            ledger.record_observation(
                "https://Example.COM:443/path",
                BackendObservation {
                    backend: FetchBackend::Tier15Ssr,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 140,
                    meaningful_chars: 3_200,
                    timestamp_secs: t0 + i,
                },
            );
        }
        let raw = ledger.to_json();
        let restored = DomainLedger::from_json(&raw);
        assert_eq!(restored.len(), 1);
        let orig = ledger.domain_state("example.com").unwrap();
        let got = restored.domain_state("example.com").unwrap();
        assert_eq!(orig.stage, got.stage);
        assert_eq!(orig.total_observations, got.total_observations);
        assert_eq!(
            orig.arm(FetchBackend::Tier15Ssr).effective_successes,
            got.arm(FetchBackend::Tier15Ssr).effective_successes
        );
    }

    #[test]
    fn normalize_domain_handles_urls_ports_and_case() {
        assert_eq!(normalize_domain("example.com"), "example.com");
        assert_eq!(
            normalize_domain("https://Docs.Rust-Lang.org:443/std"),
            "docs.rust-lang.org"
        );
        assert_eq!(
            normalize_domain("http://user@Sub.Example.Test:8080/a?b=1"),
            "sub.example.test"
        );
        assert!(matches!(normalize_domain("example.com"), Cow::Borrowed(_)));
    }

    /// Release micro-benchmark: 100,000 backend selections + 100,000 ledger updates +
    /// 100,000 graduation evaluations across 256 domains.
    ///
    /// Run with:
    /// `CARGO_SAFE_JOBS=2 ./scripts/cargo-safe test --release -p rustscrapling-cli --bin rustscrapling -- domain_ledger::tests::bench_domain_ledger_100k --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_domain_ledger_100k() {
        const N: usize = 100_000;
        let domains: Vec<String> = (0..256).map(|i| format!("site-{i}.example.test")).collect();
        let mut ledger = DomainLedger::default();
        let t0 = 1_700_000_000u64;

        // Seed 256 domains with realistic mixed history.
        for (i, d) in domains.iter().enumerate() {
            for k in 0..4u64 {
                let outcome = if i % 7 == 0 && k >= 2 {
                    OutcomeKind::BotWallOrSoft404
                } else {
                    OutcomeKind::EffectiveSuccess
                };
                ledger.record_observation(
                    d,
                    BackendObservation {
                        backend: FetchBackend::ALL[(i + k as usize) % 4],
                        outcome,
                        latency_ms: 80 + ((i as u64 * 37) % 1_500),
                        meaningful_chars: if outcome.is_effective_success() {
                            3_500
                        } else {
                            0
                        },
                        timestamp_secs: t0 + k,
                    },
                );
            }
        }

        // 1. 100,000 backend selections (known domains)
        let t_sel = Instant::now();
        let mut sel_acc = 0usize;
        for i in 0..N {
            let d = &domains[i & 255];
            let s =
                ledger.choose_optimal_backend(d, &FetchBackend::ALL, t0 + 100 + (i as u64 % 500));
            sel_acc = sel_acc.wrapping_add(s.primary.index());
        }
        black_box(sel_acc);
        let sel_elapsed = t_sel.elapsed();

        // 2. 100,000 cold-start selections (unknown domains, zero-alloc hot path)
        let t_cold = Instant::now();
        let mut cold_acc = 0usize;
        for i in 0..N {
            let s = ledger.choose_optimal_backend(
                "unknown-hotpath.example.org",
                &FetchBackend::ALL,
                t0 + i as u64,
            );
            cold_acc = cold_acc.wrapping_add(s.primary.index());
        }
        black_box(cold_acc);
        let cold_elapsed = t_cold.elapsed();

        // 3. 100,000 ledger updates (record_observation + state transitions)
        let t_upd = Instant::now();
        let mut upd_acc = 0usize;
        for i in 0..N {
            let d = &domains[i & 255];
            let backend = FetchBackend::ALL[i & 3];
            let outcome = if i % 19 == 0 {
                OutcomeKind::BotWallOrSoft404
            } else if i % 23 == 0 {
                OutcomeKind::ThinContent
            } else {
                OutcomeKind::EffectiveSuccess
            };
            let dec = ledger.record_observation(
                d,
                BackendObservation {
                    backend,
                    outcome,
                    latency_ms: 100 + ((i as u64 * 17) % 1_600),
                    meaningful_chars: if outcome.is_effective_success() {
                        4_000
                    } else {
                        0
                    },
                    timestamp_secs: t0 + 1_000 + (i as u64 / 16),
                },
            );
            upd_acc = upd_acc.wrapping_add(dec.recommended_backend.index());
        }
        black_box(upd_acc);
        let upd_elapsed = t_upd.elapsed();

        // 4. 100,000 graduation evaluations
        let t_grad = Instant::now();
        let mut grad_acc = 0usize;
        for i in 0..N {
            let d = &domains[i & 255];
            let g = ledger.evaluate_obscura_graduation(d, t0 + 10_000 + (i as u64 % 1_000));
            grad_acc = grad_acc.wrapping_add(g.recommended_backend.index());
        }
        black_box(grad_acc);
        let grad_elapsed = t_grad.elapsed();

        let sel_ms = sel_elapsed.as_secs_f64() * 1_000.0;
        let cold_ms = cold_elapsed.as_secs_f64() * 1_000.0;
        let upd_ms = upd_elapsed.as_secs_f64() * 1_000.0;
        let grad_ms = grad_elapsed.as_secs_f64() * 1_000.0;

        println!("\n| Benchmark (N = 100,000) | Total (ms) | ns / op | Ops / sec |");
        println!("|---|---:|---:|---:|");
        println!(
            "| `choose_optimal_backend` (256 warm domains) | {:.3} | {:.1} | {:.0} |",
            sel_ms,
            sel_elapsed.as_nanos() as f64 / N as f64,
            N as f64 / sel_elapsed.as_secs_f64()
        );
        println!(
            "| `choose_optimal_backend` (cold-start unknown) | {:.3} | {:.1} | {:.0} |",
            cold_ms,
            cold_elapsed.as_nanos() as f64 / N as f64,
            N as f64 / cold_elapsed.as_secs_f64()
        );
        println!(
            "| `record_observation` (ledger + state machine) | {:.3} | {:.1} | {:.0} |",
            upd_ms,
            upd_elapsed.as_nanos() as f64 / N as f64,
            N as f64 / upd_elapsed.as_secs_f64()
        );
        println!(
            "| `evaluate_obscura_graduation` (256 domains) | {:.3} | {:.1} | {:.0} |",
            grad_ms,
            grad_elapsed.as_nanos() as f64 / N as f64,
            N as f64 / grad_elapsed.as_secs_f64()
        );
    }

    #[test]
    fn l5_07_native_chrome_fast_graduates_after_http_regression() {
        let mut ledger = DomainLedger::default();
        let t0 = 1_700_000_000u64;
        let domain = "https://waf-fast-grad.example.com/page";

        // 1. HTTP hits a bot-wall.
        ledger.record_observation(
            domain,
            BackendObservation {
                backend: FetchBackend::Http,
                outcome: OutcomeKind::BotWallOrSoft404,
                latency_ms: 90,
                meaningful_chars: 0,
                timestamp_secs: t0,
            },
        );
        // 2. First NativeChrome success -> still Exploring.
        let d1 = ledger.record_observation(
            domain,
            BackendObservation {
                backend: FetchBackend::NativeChrome,
                outcome: OutcomeKind::EffectiveSuccess,
                latency_ms: 420,
                meaningful_chars: 4_500,
                timestamp_secs: t0 + 1,
            },
        );
        assert_eq!(d1.stage, GraduationStage::Exploring);

        // 3. Second NativeChrome success -> fast-graduates to NativeChrome!
        let d2 = ledger.record_observation(
            domain,
            BackendObservation {
                backend: FetchBackend::NativeChrome,
                outcome: OutcomeKind::EffectiveSuccess,
                latency_ms: 390,
                meaningful_chars: 4_800,
                timestamp_secs: t0 + 2,
            },
        );
        assert_eq!(
            d2.stage,
            GraduationStage::GraduatedNative(FetchBackend::NativeChrome)
        );
        assert!(d2.promoted_over_obscura);
        let sel = ledger.choose_optimal_backend(domain, &FetchBackend::ALL, t0 + 5);
        assert_eq!(sel.primary, FetchBackend::NativeChrome);
    }

    #[test]
    fn l5_07_cold_start_fast_path_matches_full_evaluation() {
        let ledger = DomainLedger::default();
        let empty = DomainBanditState::default();
        let t0 = 1_700_000_000u64;

        for candidates in [
            &FetchBackend::ALL[..],
            &[FetchBackend::NativeChrome, FetchBackend::Obscura][..],
            &[FetchBackend::Obscura][..],
            &[][..],
        ] {
            let fast = ledger.choose_optimal_backend("unseen.example.net", candidates, t0);
            let full = choose_optimal_backend(&empty, candidates, t0, &ledger.config);
            assert_eq!(fast, full);
        }
        assert_eq!(
            ledger.evaluate_obscura_graduation("unseen.example.net", t0),
            evaluate_obscura_graduation(&empty, t0, &ledger.config)
        );
    }

    #[test]
    fn l6_02_default_ledger_never_auto_demotes_or_selects_obscura() {
        let mut ledger = DomainLedger::default();
        assert!(!ledger.config.allow_obscura_fallback);
        let domain = "protected-default.example.com";
        let t0 = 1_700_000_000u64;

        // Graduate NativeChrome first.
        for i in 0..4 {
            ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::NativeChrome,
                    outcome: OutcomeKind::EffectiveSuccess,
                    latency_ms: 400,
                    meaningful_chars: 5_000,
                    timestamp_secs: t0 + i,
                },
            );
        }

        // Consecutive bot-wall regressions on NativeChrome must NOT demote to ObscuraFallback.
        let mut last = None;
        for i in 0..3 {
            last = Some(ledger.record_observation(
                domain,
                BackendObservation {
                    backend: FetchBackend::NativeChrome,
                    outcome: OutcomeKind::BotWallOrSoft404,
                    latency_ms: 350,
                    meaningful_chars: 0,
                    timestamp_secs: t0 + 10 + i,
                },
            ));
        }
        let dec = last.unwrap();
        assert!(!dec.demoted_to_obscura);
        assert_ne!(dec.recommended_backend, FetchBackend::Obscura);
        assert!(!matches!(
            dec.stage,
            GraduationStage::ObscuraFallback { .. }
        ));

        // Even with FetchBackend::ALL passed, Obscura is never selected as primary or fallback.
        let sel = ledger.choose_optimal_backend(domain, &FetchBackend::ALL, t0 + 20);
        assert_ne!(sel.primary, FetchBackend::Obscura);
        assert!(!sel.fallbacks().any(|b| b == FetchBackend::Obscura));

        // Legacy persisted JSON with `obscura_fallback` stage also never routes to Obscura by default.
        let legacy_json = serde_json::json!({
            "legacy.example.com": {
                "stage": {
                    "kind": "obscura_fallback",
                    "demoted_at_secs": t0,
                    "demotion_count": 1
                },
                "total_observations": 2,
                "arms": {}
            }
        });
        let restored = DomainLedger::from_json(&legacy_json);
        let legacy_sel =
            restored.choose_optimal_backend("legacy.example.com", &FetchBackend::ALL, t0 + 10);
        assert_ne!(legacy_sel.primary, FetchBackend::Obscura);
        assert!(!legacy_sel.fallbacks().any(|b| b == FetchBackend::Obscura));
    }

    #[test]
    fn l6_02_explicit_obscura_pin_still_works_when_fallback_disabled() {
        let ledger = DomainLedger::default();
        let sel = ledger.choose_optimal_backend(
            "pinned.example.com",
            &[FetchBackend::Obscura],
            1_700_000_000,
        );
        assert_eq!(sel.primary, FetchBackend::Obscura);
        assert_eq!(sel.fallbacks().count(), 0);
    }

    #[test]
    fn l7_05_rendering_type_predictor_keys_by_host_and_first_path_segment_with_decay() {
        assert_eq!(
            extract_host_and_first_segment("https://docs.rs/tokio/latest/tokio/"),
            (Cow::Borrowed("docs.rs"), "tokio")
        );
        assert_eq!(
            extract_host_and_first_segment("https://github.com/issues/464?sort=new#top"),
            (Cow::Borrowed("github.com"), "issues")
        );
        assert_eq!(
            extract_host_and_first_segment("https://EXAMPLE.COM:443/"),
            (Cow::Owned("example.com".to_owned()), "")
        );

        let mut pred = RenderingTypePredictor::default();
        let t0 = 1_700_000_000u64;

        // Same host, two distinct path segments: /docs works on HTTP, /app needs Browser.
        pred.record(
            "https://site.example/docs/intro",
            RenderingType::Http,
            true,
            t0,
        );
        pred.record(
            "https://site.example/app/home",
            RenderingType::Http,
            false,
            t0,
        );
        pred.record(
            "https://site.example/app/home",
            RenderingType::Browser,
            true,
            t0,
        );

        // 2nd page on /docs predicts Http; 2nd page on /app predicts Browser!
        let p_docs = pred
            .predict("https://site.example/docs/getting-started", t0 + 5)
            .expect("docs segment prediction");
        assert_eq!(p_docs.rendering_type, RenderingType::Http);
        assert!(p_docs.matched_segment);
        assert!(p_docs.confidence >= pred.config.min_confidence);

        let p_app = pred
            .predict("https://site.example/app/settings", t0 + 5)
            .expect("app segment prediction");
        assert_eq!(p_app.rendering_type, RenderingType::Browser);
        assert!(p_app.matched_segment);
        assert!(p_app.confidence >= pred.config.min_confidence);

        // Unseen segment on the same host returns None (no cross-segment pollution).
        assert!(pred
            .predict("https://site.example/pricing/enterprise", t0 + 5)
            .is_none());

        // Tier15 outcome is tracked independently.
        pred.record(
            "https://shop.example/products/123",
            RenderingType::Tier15,
            true,
            t0,
        );
        let p_shop = pred
            .predict("https://shop.example/products/456", t0 + 1)
            .expect("tier15 prediction");
        assert_eq!(p_shop.rendering_type, RenderingType::Tier15);

        // Stale entries decay cleanly below min_confidence after ~1 half-life (1800s)
        // and expire completely at max_ttl_secs.
        assert!(pred
            .predict("https://site.example/app/settings", t0 + 3_600)
            .is_none());
        assert_eq!(pred.prune_stale(t0 + 90_000), 3);
        assert_eq!(pred.entry_count(), 0);
    }

    #[test]
    #[ignore]
    fn bench_l7_05_rendering_type_predictor() {
        const N: usize = 100_000;
        let t0 = 1_700_000_000u64;
        let urls: Vec<String> = (0..256)
            .map(|i| {
                format!(
                    "https://site-{}.example.test/seg-{}/page-{}",
                    i % 32,
                    i % 8,
                    i
                )
            })
            .collect();

        // Build zero-alloc RenderingTypePredictor AND a baseline allocating HashMap<(String, String), RenderingTypeEntry>.
        let mut pred = RenderingTypePredictor::default();
        let mut naive_map: HashMap<(String, String), RenderingTypeEntry> = HashMap::new();
        for (i, u) in urls.iter().enumerate() {
            let rt = RenderingType::ALL[i % RenderingType::COUNT];
            pred.record(u, rt, true, t0);
            let (h, s) = extract_host_and_first_segment(u);
            let mut entry = RenderingTypeEntry::default();
            entry.scores[rt.index()] = 0.75;
            entry.observations = 1;
            entry.last_updated_secs = t0;
            naive_map.insert((h.into_owned(), s.to_owned()), entry);
        }

        // Before (allocating tuple key lookup + identical decay & best-tier scoring)
        let hl = pred.config.stale_half_life_secs.max(1) as f64;
        let t_before = Instant::now();
        let mut acc_before = 0usize;
        for i in 0..N {
            let u = &urls[i & 255];
            let now = t0 + (i as u64 % 30);
            let (h, s) = extract_host_and_first_segment(u);
            if let Some(entry) = naive_map.get(&(h.into_owned(), s.to_owned())) {
                let age = now.saturating_sub(entry.last_updated_secs);
                let decay = if age == 0 {
                    1.0
                } else {
                    (-(age as f64) / hl).exp2()
                };
                let mut best_idx = 0usize;
                let mut raw_best = 0.0f64;
                for rt in RenderingType::ALL {
                    let score = entry.scores[rt.index()];
                    if score > raw_best {
                        raw_best = score;
                        best_idx = rt.index();
                    }
                }
                if raw_best * decay >= pred.config.min_confidence {
                    acc_before = acc_before.wrapping_add(best_idx);
                }
            }
        }
        black_box(acc_before);
        let before_elapsed = t_before.elapsed();

        // After (zero-alloc RenderingTypePredictor::predict)
        let t_after = Instant::now();
        let mut acc_after = 0usize;
        for i in 0..N {
            let u = &urls[i & 255];
            if let Some(p) = pred.predict(u, t0 + (i as u64 % 30)) {
                acc_after = acc_after.wrapping_add(p.rendering_type.index());
            }
        }
        black_box(acc_after);
        let after_elapsed = t_after.elapsed();

        let before_ns = before_elapsed.as_nanos() as f64 / N as f64;
        let after_ns = after_elapsed.as_nanos() as f64 / N as f64;
        println!(
            "\nBENCH RenderingTypePredictor (N = {N}): before(alloc) = {:.1} ns/op ({:.3} ms) | after(zero-alloc) = {:.1} ns/op ({:.3} ms) | speedup = {:.2}x",
            before_ns,
            before_elapsed.as_secs_f64() * 1_000.0,
            after_ns,
            after_elapsed.as_secs_f64() * 1_000.0,
            before_ns / after_ns.max(0.1),
        );
    }
}
