//! `rustscrapling doctor --bench` (Roadmap #380 P0-2): one-command anonymized
//! benchmark battery with Cold/Warm p50/p95 latency, per-stage `stages_ms`
//! breakdown, peak RSS, strict #380 failure taxonomy, and GitHub-Issue-ready
//! Markdown/JSON reporting.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use rustscrapling_extract::{extract, ExtractOptions};
use rustscrapling_http::{HttpClient, HttpOptions, HttpRequest};
use serde_json::{json, Value};

/// Monotonically incremented whenever the embedded static battery changes so
/// reports from different batteries are never conflated.
pub const BATTERY_VERSION: u32 = 1;

/// Roadmap #380 speed winning threshold: warm p50 strictly under 1,000 ms.
pub const COMPARE_SPEED_WARM_P50_TARGET_MS: u64 = 1_000;
/// Minimum overall battery success rate required to claim a speed win without sacrificing quality.
pub const COMPARE_SPEED_MIN_SUCCESS_PCT: f64 = 80.0;
/// Minimum local adversarial (`hostile`) battery success rate before leaving `not_yet_winning`.
pub const COMPARE_ADVERSARIAL_TARGET_PCT: f64 = 80.0;
/// Minimum JP freshness / discovery category success rate to claim `parity` on `discovery_search`.
pub const COMPARE_DISCOVERY_TARGET_PCT: f64 = 80.0;
/// Roadmap #380 compact skill size budget (`rscr skills get --compact` < 1 KB).
pub const COMPARE_COMPACT_SKILL_MAX_BYTES: usize = 1_024;

// No doc comments on variants: clap would switch `--help` to its long layout,
// which `scripts/check_docs_cli_schema.py` does not read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum DoctorBenchFormat {
    #[default]
    Md,
    Json,
}

#[derive(Args, Debug, Clone)]
pub struct DoctorArgs {
    /// Run the anonymized static benchmark battery and print a shareable report.
    #[arg(long)]
    pub bench: bool,
    /// Run both cold (fresh client) and warm (reused client) passes when --bench is set.
    #[arg(
        long,
        default_value_t = true,
        num_args = 0..=1,
        default_missing_value = "true"
    )]
    pub cold_warm: bool,
    /// Output format for --bench reports (md or json).
    #[arg(long, value_enum, default_value_t = DoctorBenchFormat::Md)]
    pub format: DoctorBenchFormat,
    /// Write the --bench report to a file instead of stdout.
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Per-case timeout in seconds for --bench.
    #[arg(long, default_value_t = 15)]
    pub timeout: u64,
    /// Optional category filter (comma-separated, e.g. general_web,jp_news).
    #[arg(long)]
    pub category: Option<String>,
    /// Include the 7-axis Exa/Firecrawl comparison scorecard (Roadmap #380) in --bench reports.
    #[arg(long)]
    pub compare: bool,
    /// Optional base URL override for deterministic localhost testing (`<base>/<case_id>`).
    #[arg(long, hide = true)]
    pub battery_url: Option<String>,
}

/// Static benchmark case in the embedded battery. URLs are never emitted in
/// anonymized reports; only `id` and `category` appear in output.
#[derive(Debug, Clone, Copy)]
pub struct BatteryCase {
    pub id: &'static str,
    pub category: &'static str,
    pub url: &'static str,
    pub expected_text: &'static str,
    pub min_text_chars: usize,
    pub allowed_status: &'static [u16],
}

pub const STATIC_BATTERY: &[BatteryCase] = &[
    BatteryCase {
        id: "gw_01",
        category: "general_web",
        url: "https://docs.python.org/3/library/json.html",
        expected_text: "JSON encoder and decoder",
        min_text_chars: 200,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "gw_02",
        category: "general_web",
        url: "https://doc.rust-lang.org/book/ch01-00-getting-started.html",
        expected_text: "Getting Started",
        min_text_chars: 200,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "jp_01",
        category: "jp_news",
        url: "https://www3.nhk.or.jp/news/",
        expected_text: "ニュース",
        min_text_chars: 150,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "xs_01",
        category: "x_search",
        url: "https://xcancel.com/search?f=tweets&q=rustlang",
        expected_text: "rust",
        min_text_chars: 120,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "xp_01",
        category: "x_profile",
        url: "https://xcancel.com/rustlang",
        expected_text: "Rust",
        min_text_chars: 120,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "xt_01",
        category: "x_trends",
        url: "https://trends24.in/japan/",
        expected_text: "Trends",
        min_text_chars: 120,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "rd_01",
        category: "reddit",
        url: "https://old.reddit.com/r/rust/",
        expected_text: "rust",
        min_text_chars: 200,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "hs_01",
        category: "hostile",
        url: "https://nowsecure.nl/",
        expected_text: "nowsecure",
        min_text_chars: 100,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "of_01",
        category: "official",
        url: "https://www.digital.go.jp/",
        expected_text: "デジタル庁",
        min_text_chars: 200,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "rj_01",
        category: "research_ja",
        url: "https://ja.wikipedia.org/wiki/Rust_(%E3%83%97%E3%83%AD%E3%82%B0%E3%83%A9%E3%83%9F%E3%83%B3%E3%82%B0%E8%A8%80%E8%AA%9E)",
        expected_text: "Rust",
        min_text_chars: 200,
        allowed_status: &[200],
    },
    BatteryCase {
        id: "re_01",
        category: "research_en",
        url: "https://developer.mozilla.org/en-US/docs/Web/HTML/Element/article",
        expected_text: "article",
        min_text_chars: 200,
        allowed_status: &[200],
    },
];

/// Strict #380 failure taxonomy ported from `bench/fair/verdict.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BenchStatus {
    Ok,
    Timeout,
    BotWall,
    RateLimited,
    Soft404,
    ThinSuccess,
    UpstreamEmpty,
    RouteError,
    Other,
}

impl BenchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Timeout => "timeout",
            Self::BotWall => "bot_wall",
            Self::RateLimited => "rate_limited",
            Self::Soft404 => "soft_404",
            Self::ThinSuccess => "thin_success",
            Self::UpstreamEmpty => "upstream_empty",
            Self::RouteError => "route_error",
            Self::Other => "other",
        }
    }
}

const CAPTCHA_MARKERS: &[&str] = &[
    "just a moment",
    "verify you are human",
    "verifying you are human",
    "checking your browser",
    "checking if the site connection is secure",
    "attention required",
    "enable javascript and cookies to continue",
    "are you a robot",
    "press & hold to confirm you are a human",
    "please complete the security check",
    "cf-chl-",
    "g-recaptcha",
    "h-captcha",
    "unusual traffic",
    "ボットではないことを確認",
    "人間であることを確認",
];

const CONSENT_MARKERS: &[&str] = &[
    "before you continue to",
    "accept all cookies",
    "we value your privacy",
    "consent.youtube.com",
    "同意して続行",
    "cookieの使用に同意",
];

const BLOCK_MARKERS: &[&str] = &[
    "access denied",
    "you have been blocked",
    "request blocked",
    "forbidden",
    "アクセスが拒否",
];

const SOFT_404_MARKERS: &[&str] = &[
    "404 not found",
    "page not found",
    "page cannot be found",
    "this page doesn't exist",
    "this page does not exist",
    "the page you requested could not be found",
    "sorry, that page",
    "ページが見つかりません",
    "お探しのページは見つかりませんでした",
];

const JS_SHELL_MARKERS: &[&str] = &[
    "you need to enable javascript",
    "please enable javascript",
    "javascript is required",
    "javascript must be enabled",
    "enable javascript to run this app",
    "enable javascript to view this page",
    "javascriptを有効にしてください",
];

const DNS_HINTS: &[&str] = &[
    "could not resolve host",
    "name resolution",
    "name or service not known",
    "err_name_not_resolved",
    "getaddrinfo",
    "dns error",
    "failed to lookup address",
    "no address associated",
    "nodename nor servname",
    "temporary failure in name resolution",
    "ns_error_unknown_host",
    "dns_probe",
];

const ROUTE_HINTS: &[&str] = &[
    "connection refused",
    "err_connection_refused",
    "err_connection_reset",
    "err_connection_closed",
    "err_connection_timed_out",
    "err_internet_disconnected",
    "err_network_changed",
    "err_address_unreachable",
    "err_proxy",
    "network is unreachable",
    "no route to host",
    "failed to connect",
    "could not connect",
    "connection reset",
    "ssl connect error",
    "err_ssl",
    "err_cert",
    "tls handshake",
    "ns_error_net",
    "ns_error_connection_refused",
];

const TIMEOUT_HINTS: &[&str] = &["timeout", "timed out", "time out", "deadline"];

fn contains_any(haystack_lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack_lower.contains(needle))
}

fn classify_transport_error(error_kind: Option<&str>, error_msg: Option<&str>) -> BenchStatus {
    if let Some(kind) = error_kind {
        let k = kind.to_ascii_lowercase();
        if k == "timeout" {
            return BenchStatus::Timeout;
        }
        if matches!(
            k.as_str(),
            "dns" | "route" | "connection_refused" | "connection_reset" | "tls_handshake" | "proxy"
        ) {
            return BenchStatus::RouteError;
        }
    }
    let msg_lower = error_msg.unwrap_or_default().to_ascii_lowercase();
    if contains_any(&msg_lower, TIMEOUT_HINTS) {
        return BenchStatus::Timeout;
    }
    if contains_any(&msg_lower, DNS_HINTS) || contains_any(&msg_lower, ROUTE_HINTS) {
        return BenchStatus::RouteError;
    }
    BenchStatus::Other
}

/// Classify a single benchmark attempt under the strict #380 taxonomy.
///
/// Rule (#380): HTTP 200 with thin body (`< min_text_chars` or JS-shell
/// boilerplate) or soft-404 markers ALWAYS counts as a failure (`thin_success`
/// / `soft_404`), never `ok`.
pub fn classify_case_outcome(
    status: Option<u16>,
    text: &str,
    error_kind: Option<&str>,
    error_msg: Option<&str>,
    expected_text: &str,
    min_text_chars: usize,
    allowed_status: &[u16],
) -> BenchStatus {
    let trimmed = text.trim();
    let text_chars = trimmed.chars().count();

    if (error_kind.is_some() || error_msg.is_some()) && status.is_none() && text_chars == 0 {
        return classify_transport_error(error_kind, error_msg);
    }

    let low = trimmed.to_lowercase();
    let expected_found = !expected_text.is_empty() && low.contains(&expected_text.to_lowercase());

    if status == Some(429) {
        return BenchStatus::RateLimited;
    }

    if contains_any(&low, CAPTCHA_MARKERS) {
        return BenchStatus::BotWall;
    }

    if !expected_found && contains_any(&low, CONSENT_MARKERS) {
        return BenchStatus::BotWall;
    }

    if let Some(code) = status {
        if matches!(code, 401 | 403 | 451) {
            return BenchStatus::BotWall;
        }
        if matches!(code, 404 | 410) {
            return BenchStatus::Soft404;
        }
        if (400..500).contains(&code) {
            return BenchStatus::BotWall;
        }
        if code >= 500 {
            return if text_chars == 0 {
                BenchStatus::UpstreamEmpty
            } else {
                BenchStatus::Other
            };
        }
        if code == 0 {
            return BenchStatus::Other;
        }
        if !allowed_status.contains(&code) {
            return if text_chars == 0 {
                BenchStatus::UpstreamEmpty
            } else {
                BenchStatus::Other
            };
        }
    } else {
        return BenchStatus::Other;
    }

    if !expected_found && contains_any(&low, BLOCK_MARKERS) && text_chars < 2000 {
        return BenchStatus::BotWall;
    }

    if !expected_found && contains_any(&low, SOFT_404_MARKERS) && text_chars < 2000 {
        return BenchStatus::Soft404;
    }

    if text_chars == 0 {
        return BenchStatus::UpstreamEmpty;
    }

    if (!expected_found || text_chars < min_text_chars) && contains_any(&low, JS_SHELL_MARKERS) {
        return BenchStatus::ThinSuccess;
    }

    if text_chars < min_text_chars || !expected_found {
        return BenchStatus::ThinSuccess;
    }

    BenchStatus::Ok
}

/// Nearest-rank percentile matching `bench/fair/report.py::percentile`.
pub fn nearest_rank_percentile(sorted_vals: &[u64], p: f64) -> Option<u64> {
    if sorted_vals.is_empty() {
        return None;
    }
    let n = sorted_vals.len();
    let rank = ((p / 100.0) * (n as f64)).ceil() as usize;
    let idx = rank.clamp(1, n) - 1;
    Some(sorted_vals[idx])
}

/// Read peak RSS (in KiB) from `/proc/self/status` (`VmHWM`) on Linux, or via
/// `getrusage(RUSAGE_SELF)` fallback on other Unix targets.
pub fn peak_rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
            if let Some(kib) = parse_proc_status_vm_hwm_kib(&status) {
                return Some(kib);
            }
        }
    }
    #[cfg(unix)]
    {
        getrusage_maxrss_kib()
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_status_vm_hwm_kib(status_text: &str) -> Option<u64> {
    for line in status_text.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            if let Some(num) = rest.split_whitespace().next() {
                if let Ok(val) = num.parse::<u64>() {
                    return Some(val);
                }
            }
        }
    }
    None
}

#[cfg(unix)]
fn getrusage_maxrss_kib() -> Option<u64> {
    #[repr(C)]
    struct Timeval {
        tv_sec: isize,
        tv_usec: isize,
    }
    #[repr(C)]
    struct Rusage {
        ru_utime: Timeval,
        ru_stime: Timeval,
        ru_maxrss: isize,
        _rest: [isize; 13],
    }
    extern "C" {
        fn getrusage(who: i32, usage: *mut Rusage) -> i32;
    }
    const RUSAGE_SELF: i32 = 0;
    let mut usage = std::mem::MaybeUninit::<Rusage>::zeroed();
    // SAFETY: `usage` points to valid writable memory of `Rusage` layout.
    let rc = unsafe { getrusage(RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `getrusage` succeeded and initialized `usage`.
    let usage = unsafe { usage.assume_init() };
    if usage.ru_maxrss <= 0 {
        return None;
    }
    let raw = usage.ru_maxrss as u64;
    #[cfg(target_os = "macos")]
    {
        Some(raw / 1024)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(raw)
    }
}

#[derive(Debug, Clone)]
pub struct BenchCaseResult {
    pub case_id: String,
    pub category: String,
    pub pass: &'static str,
    pub status: BenchStatus,
    pub fetch_ms: u64,
    pub extract_ms: u64,
    pub total_ms: u64,
    pub text_chars: usize,
}

#[derive(Debug, Clone)]
pub struct BenchEnvInfo {
    pub os: String,
    pub arch: String,
    pub rscr_version: String,
    pub battery_version: u32,
    pub chrome_installed: bool,
    pub obscura_installed: bool,
    pub chrome_sandbox_usable: bool,
    pub chrome_no_sandbox_env: bool,
    pub cold_warm: bool,
    pub timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct PassLatencyStats {
    pub count: usize,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub fetch_p50_ms: Option<u64>,
    pub extract_p50_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct CategorySummary {
    pub category: String,
    pub total: usize,
    pub ok: usize,
    pub success_rate_pct: f64,
    pub cold_p50_ms: Option<u64>,
    pub cold_p95_ms: Option<u64>,
    pub warm_p50_ms: Option<u64>,
    pub warm_p95_ms: Option<u64>,
    pub failures: BTreeMap<String, usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareVerdict {
    Winning,
    Parity,
    NotYetWinning,
}

impl CompareVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Winning => "winning",
            Self::Parity => "parity",
            Self::NotYetWinning => "not_yet_winning",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComparisonAxis {
    pub id: &'static str,
    pub label_ja: &'static str,
    pub label_en: &'static str,
    pub baseline: &'static str,
    pub status: CompareVerdict,
    pub measured: String,
    pub threshold: &'static str,
    pub notes: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComparisonScorecard {
    pub roadmap_ref: &'static str,
    pub axes: Vec<ComparisonAxis>,
}

impl ComparisonScorecard {
    pub fn count_by_status(&self, verdict: CompareVerdict) -> usize {
        self.axes.iter().filter(|a| a.status == verdict).count()
    }

    #[cfg(test)]
    pub fn axis(&self, id: &str) -> Option<&ComparisonAxis> {
        self.axes.iter().find(|a| a.id == id)
    }

    pub fn to_json(&self) -> Value {
        let axes_json: Vec<Value> = self
            .axes
            .iter()
            .map(|a| {
                json!({
                    "id": a.id,
                    "label_ja": a.label_ja,
                    "label_en": a.label_en,
                    "baseline": a.baseline,
                    "status": a.status.as_str(),
                    "measured": a.measured,
                    "threshold": a.threshold,
                    "notes": a.notes,
                })
            })
            .collect();
        json!({
            "roadmap_ref": self.roadmap_ref,
            "summary": {
                "total_axes": self.axes.len(),
                "winning": self.count_by_status(CompareVerdict::Winning),
                "parity": self.count_by_status(CompareVerdict::Parity),
                "not_yet_winning": self.count_by_status(CompareVerdict::NotYetWinning),
            },
            "axes": axes_json,
        })
    }

    pub fn to_markdown(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!(
            "### 7-Axis Exa / Firecrawl Comparison Scorecard (Roadmap {})\n\n",
            self.roadmap_ref
        ));
        md.push_str(&format!(
            "Summary: `winning`: {} / `parity`: {} / `not_yet_winning`: {} ({} axes)\n\n",
            self.count_by_status(CompareVerdict::Winning),
            self.count_by_status(CompareVerdict::Parity),
            self.count_by_status(CompareVerdict::NotYetWinning),
            self.axes.len(),
        ));
        md.push_str("| Axis | Baseline | Status | Measured | Notes |\n");
        md.push_str("|---|---|---|---|---|\n");
        for axis in &self.axes {
            md.push_str(&format!(
                "| {} (`{}`) | {} | `{}` | {} | {} |\n",
                axis.label_ja,
                axis.id,
                axis.baseline,
                axis.status.as_str(),
                axis.measured,
                axis.notes,
            ));
        }
        md.push('\n');
        md
    }
}

#[derive(Debug, Clone)]
pub struct BenchReport {
    pub env: BenchEnvInfo,
    pub peak_rss_kib: Option<u64>,
    pub cold: PassLatencyStats,
    pub warm: Option<PassLatencyStats>,
    pub total_fetch_ms: u64,
    pub total_extract_ms: u64,
    pub total_ms: u64,
    pub categories: Vec<CategorySummary>,
    pub failure_breakdown: BTreeMap<String, usize>,
    pub cases: Vec<BenchCaseResult>,
    pub comparison_scorecard: Option<ComparisonScorecard>,
}

fn compute_pass_stats(results: &[&BenchCaseResult]) -> PassLatencyStats {
    let mut totals: Vec<u64> = results.iter().map(|r| r.total_ms).collect();
    let mut fetches: Vec<u64> = results.iter().map(|r| r.fetch_ms).collect();
    let mut extracts: Vec<u64> = results.iter().map(|r| r.extract_ms).collect();
    totals.sort_unstable();
    fetches.sort_unstable();
    extracts.sort_unstable();
    PassLatencyStats {
        count: results.len(),
        p50_ms: nearest_rank_percentile(&totals, 50.0),
        p95_ms: nearest_rank_percentile(&totals, 95.0),
        fetch_p50_ms: nearest_rank_percentile(&fetches, 50.0),
        extract_p50_ms: nearest_rank_percentile(&extracts, 50.0),
    }
}

pub fn aggregate_report(
    env: BenchEnvInfo,
    cases: Vec<BenchCaseResult>,
    peak_rss_kib: Option<u64>,
    total_ms: u64,
) -> BenchReport {
    let cold_refs: Vec<&BenchCaseResult> = cases.iter().filter(|c| c.pass == "cold").collect();
    let warm_refs: Vec<&BenchCaseResult> = cases.iter().filter(|c| c.pass == "warm").collect();
    let cold = compute_pass_stats(&cold_refs);
    let warm = if warm_refs.is_empty() {
        None
    } else {
        Some(compute_pass_stats(&warm_refs))
    };

    let total_fetch_ms: u64 = cases.iter().map(|c| c.fetch_ms).sum();
    let total_extract_ms: u64 = cases.iter().map(|c| c.extract_ms).sum();

    let mut by_cat: BTreeMap<String, Vec<&BenchCaseResult>> = BTreeMap::new();
    let mut failure_breakdown: BTreeMap<String, usize> = BTreeMap::new();
    for item in &cases {
        by_cat.entry(item.category.clone()).or_default().push(item);
        if item.status != BenchStatus::Ok {
            *failure_breakdown
                .entry(item.status.as_str().to_string())
                .or_insert(0) += 1;
        }
    }

    let mut categories = Vec::with_capacity(by_cat.len());
    for (category, rows) in by_cat {
        let total = rows.len();
        let ok = rows.iter().filter(|r| r.status == BenchStatus::Ok).count();
        let success_rate_pct = if total == 0 {
            0.0
        } else {
            ((ok as f64) * 1000.0 / (total as f64)).round() / 10.0
        };
        let mut cold_ms: Vec<u64> = rows
            .iter()
            .filter(|r| r.pass == "cold")
            .map(|r| r.total_ms)
            .collect();
        let mut warm_ms: Vec<u64> = rows
            .iter()
            .filter(|r| r.pass == "warm")
            .map(|r| r.total_ms)
            .collect();
        cold_ms.sort_unstable();
        warm_ms.sort_unstable();
        let mut failures = BTreeMap::new();
        for r in &rows {
            if r.status != BenchStatus::Ok {
                *failures.entry(r.status.as_str().to_string()).or_insert(0) += 1;
            }
        }
        categories.push(CategorySummary {
            category,
            total,
            ok,
            success_rate_pct,
            cold_p50_ms: nearest_rank_percentile(&cold_ms, 50.0),
            cold_p95_ms: nearest_rank_percentile(&cold_ms, 95.0),
            warm_p50_ms: nearest_rank_percentile(&warm_ms, 50.0),
            warm_p95_ms: nearest_rank_percentile(&warm_ms, 95.0),
            failures,
        });
    }

    BenchReport {
        env,
        peak_rss_kib,
        cold,
        warm,
        total_fetch_ms,
        total_extract_ms,
        total_ms,
        categories,
        failure_breakdown,
        cases,
        comparison_scorecard: None,
    }
}

impl BenchReport {
    /// Evaluate the 7-axis Exa/Firecrawl comparison scorecard (Roadmap #380)
    /// dynamically from the measured benchmark report and binary-bundled metadata.
    pub fn evaluate_comparison_scorecard(&self) -> ComparisonScorecard {
        let total_cases = self.cases.len();
        let ok_cases = self
            .cases
            .iter()
            .filter(|c| c.status == BenchStatus::Ok)
            .count();
        let overall_success_pct = if total_cases == 0 {
            0.0
        } else {
            ((ok_cases as f64) * 1000.0 / (total_cases as f64)).round() / 10.0
        };

        // 1. 発見・検索 (discovery_search)
        const DISCOVERY_CATS: &[&str] = &[
            "jp_news",
            "x_search",
            "x_trends",
            "research_ja",
            "research_en",
            "official",
        ];
        let mut disc_total = 0usize;
        let mut disc_ok = 0usize;
        for cat in &self.categories {
            if DISCOVERY_CATS.contains(&cat.category.as_str()) {
                disc_total += cat.total;
                disc_ok += cat.ok;
            }
        }
        let (discovery_status, discovery_measured, discovery_notes) = if disc_total == 0 {
            (
                CompareVerdict::NotYetWinning,
                "discovery categories not run".to_string(),
                "JP freshness (Yahoo Realtime leg) & discovery->fetch->ledger pipeline unmeasured in this filtered run; English semantic-index gap vs Exa/Tavily not yet measured/won.".to_string(),
            )
        } else {
            let pct = ((disc_ok as f64) * 1000.0 / (disc_total as f64)).round() / 10.0;
            let status = if pct >= COMPARE_DISCOVERY_TARGET_PCT {
                CompareVerdict::Parity
            } else {
                CompareVerdict::NotYetWinning
            };
            (
                status,
                format!("discovery/JP cases {disc_ok}/{disc_total} ({pct:.1}%)"),
                "Strong on JP freshness (Yahoo Realtime leg) & local discovery->fetch->ledger pipeline; English semantic-index gap vs Exa/Tavily is not yet measured/won.".to_string(),
            )
        };

        // 2. 敵対的ページ取得 (adversarial_fetch)
        let hostile_cat = self.categories.iter().find(|c| c.category == "hostile");
        let (adversarial_status, adversarial_measured, adversarial_notes) = match hostile_cat {
            Some(cat) if cat.total > 0 => {
                if cat.success_rate_pct >= COMPARE_ADVERSARIAL_TARGET_PCT {
                    (
                        CompareVerdict::Parity,
                        format!(
                            "hostile {}/{} ({:.1}%)",
                            cat.ok, cat.total, cat.success_rate_pct
                        ),
                        "Meets local adversarial battery target; hosted residential-IP + CAPTCHA solvers (Firecrawl/Bright Data) still hold an edge on heavy paid anti-bot walls.".to_string(),
                    )
                } else {
                    (
                        CompareVerdict::NotYetWinning,
                        format!(
                            "hostile {}/{} ({:.1}%)",
                            cat.ok, cat.total, cat.success_rate_pct
                        ),
                        format!(
                            "Below {:.0}% local adversarial target vs hosted residential-IP + CAPTCHA solvers (Firecrawl/Bright Data).",
                            COMPARE_ADVERSARIAL_TARGET_PCT
                        ),
                    )
                }
            }
            _ => (
                CompareVerdict::NotYetWinning,
                "hostile category not run".to_string(),
                "Local adversarial battery not executed in this run; hosted residential-IP + CAPTCHA solvers (Firecrawl/Bright Data) remain ahead on anti-bot walls.".to_string(),
            ),
        };

        // 3. 速度 (speed)
        let (speed_status, speed_measured, speed_notes) = match self
            .warm
            .as_ref()
            .and_then(|w| w.p50_ms)
        {
            Some(warm_p50) => {
                let fast_enough = warm_p50 < COMPARE_SPEED_WARM_P50_TARGET_MS;
                let quality_preserved =
                    total_cases > 0 && overall_success_pct >= COMPARE_SPEED_MIN_SUCCESS_PCT;
                let status = if fast_enough && quality_preserved {
                    CompareVerdict::Winning
                } else {
                    CompareVerdict::NotYetWinning
                };
                let notes = if status == CompareVerdict::Winning {
                    "Warm p50 is under 1,000 ms with battery success rate preserved (auto / research search-stage target).".to_string()
                } else if !fast_enough {
                    format!(
                        "Warm p50 ({warm_p50} ms) is at or above the {COMPARE_SPEED_WARM_P50_TARGET_MS} ms target."
                    )
                } else {
                    format!(
                        "Warm p50 ({warm_p50} ms) is fast, but overall success rate ({overall_success_pct:.1}%) is below the {COMPARE_SPEED_MIN_SUCCESS_PCT:.0}% quality floor."
                    )
                };
                (
                    status,
                    format!("warm p50 {warm_p50} ms, ok {ok_cases}/{total_cases} ({overall_success_pct:.1}%)"),
                    notes,
                )
            }
            None => {
                let cold_p50 = self
                    .cold
                    .p50_ms
                    .map(|v| format!("{v} ms"))
                    .unwrap_or_else(|| "n/a".to_string());
                (
                    CompareVerdict::NotYetWinning,
                    format!("warm pass disabled (cold p50 {cold_p50})"),
                    "Run with --cold-warm true to measure warm p50 against the < 1,000 ms target."
                        .to_string(),
                )
            }
        };

        // 4. コスト (cost)
        let cost_axis = ComparisonAxis {
            id: "cost",
            label_ja: "コスト",
            label_en: "Cost",
            baseline: "Exa / Firecrawl per-request API",
            status: CompareVerdict::Winning,
            measured: "$0 marginal API cost; unlimited local runs".to_string(),
            threshold: "$0 marginal API cost",
            notes: "Zero per-request API fees or credit caps; runs locally with no hosted meter."
                .to_string(),
        };

        // 5. プライバシー (privacy)
        let privacy_axis = ComparisonAxis {
            id: "privacy",
            label_ja: "プライバシー",
            label_en: "Privacy",
            baseline: "Hosted SaaS scrapers",
            status: CompareVerdict::Winning,
            measured: "100% local execution + brain/ledger provenance".to_string(),
            threshold: "100% local execution, zero third-party telemetry",
            notes: "Queries, fetched bodies, and SHA-256 brain/ledger provenance stay on-device; bench output is strictly anonymized."
                .to_string(),
        };

        // 6. 配置 (deployment)
        let rss_label = match self.peak_rss_kib {
            Some(kib) => format!("{:.1} MiB peak RSS", (kib as f64) / 1024.0),
            None => "peak RSS n/a".to_string(),
        };
        let deployment_axis = ComparisonAxis {
            id: "deployment",
            label_ja: "配置",
            label_en: "Deployment",
            baseline: "Cloud API + SDK runtime",
            status: CompareVerdict::Winning,
            measured: format!("single binary ({}/{}, {rss_label})", self.env.os, self.env.arch),
            threshold: "Single binary + shared MCP across agents",
            notes: "Single binary on Linux/macOS, Raspberry Pi / ARM Android, or Tailscale + MCP shared across agents."
                .to_string(),
        };

        // 7. エージェント適合 (agent_fit)
        let compact_bytes = crate::skills_bundle::render_skill(None, true)
            .map(|s| s.len())
            .unwrap_or(usize::MAX);
        let version_locked = crate::skills_bundle::BUNDLED_VERSION == self.env.rscr_version;
        let agent_fit_status = if compact_bytes < COMPARE_COMPACT_SKILL_MAX_BYTES && version_locked
        {
            CompareVerdict::Winning
        } else {
            CompareVerdict::Parity
        };
        let agent_fit_measured = if compact_bytes == usize::MAX {
            "compact skill unavailable".to_string()
        } else {
            format!(
                "compact skill {compact_bytes} B (< {COMPARE_COMPACT_SKILL_MAX_BYTES} B), version-locked={version_locked}, typed JSON errors"
            )
        };
        let agent_fit_notes = if agent_fit_status == CompareVerdict::Winning {
            "Binary-bundled version-locked Skills (`rscr skills get --compact` < 1 KB) + typed JSON errors and exit codes.".to_string()
        } else {
            "Bundled Skills or version-lock check exceeded compact budget; typed JSON errors still active.".to_string()
        };

        ComparisonScorecard {
            roadmap_ref: "#380",
            axes: vec![
                ComparisonAxis {
                    id: "discovery_search",
                    label_ja: "発見・検索",
                    label_en: "Discovery & Search",
                    baseline: "Exa / Tavily",
                    status: discovery_status,
                    measured: discovery_measured,
                    threshold: "JP freshness + discovery->fetch->ledger; EN semantic index parity",
                    notes: discovery_notes,
                },
                ComparisonAxis {
                    id: "adversarial_fetch",
                    label_ja: "敵対的ページ取得",
                    label_en: "Adversarial Page Fetch",
                    baseline: "Firecrawl / Bright Data",
                    status: adversarial_status,
                    measured: adversarial_measured,
                    threshold: "hostile battery >= 80.0% pass rate",
                    notes: adversarial_notes,
                },
                ComparisonAxis {
                    id: "speed",
                    label_ja: "速度",
                    label_en: "Speed",
                    baseline: "Exa / Firecrawl API",
                    status: speed_status,
                    measured: speed_measured,
                    threshold: "warm p50 < 1,000 ms with >= 80.0% success rate",
                    notes: speed_notes,
                },
                cost_axis,
                privacy_axis,
                deployment_axis,
                ComparisonAxis {
                    id: "agent_fit",
                    label_ja: "エージェント適合",
                    label_en: "Agent Fit",
                    baseline: "External docs + unstructured errors",
                    status: agent_fit_status,
                    measured: agent_fit_measured,
                    threshold:
                        "rscr skills get --compact < 1,024 B + version-locked + typed JSON errors",
                    notes: agent_fit_notes,
                },
            ],
        }
    }

    pub fn with_comparison_scorecard(mut self) -> Self {
        self.comparison_scorecard = Some(self.evaluate_comparison_scorecard());
        self
    }
    /// Strictly anonymized JSON representation. Contains ONLY OS, arch, rscr
    /// version, browser tier availability, battery version, static case IDs,
    /// categories, status taxonomy, latencies, stages_ms, and peak RSS.
    pub fn to_json(&self) -> Value {
        let peak_rss_mb = self
            .peak_rss_kib
            .map(|kib| ((kib as f64) / 1024.0 * 10.0).round() / 10.0);
        let cold_json = json!({
            "count": self.cold.count,
            "p50_ms": self.cold.p50_ms,
            "p95_ms": self.cold.p95_ms,
            "fetch_p50_ms": self.cold.fetch_p50_ms,
            "extract_p50_ms": self.cold.extract_p50_ms,
        });
        let warm_json = self.warm.as_ref().map(|w| {
            json!({
                "count": w.count,
                "p50_ms": w.p50_ms,
                "p95_ms": w.p95_ms,
                "fetch_p50_ms": w.fetch_p50_ms,
                "extract_p50_ms": w.extract_p50_ms,
            })
        });
        let categories_json: Vec<Value> = self
            .categories
            .iter()
            .map(|c| {
                json!({
                    "category": c.category,
                    "total": c.total,
                    "ok": c.ok,
                    "success_rate_pct": c.success_rate_pct,
                    "cold_p50_ms": c.cold_p50_ms,
                    "cold_p95_ms": c.cold_p95_ms,
                    "warm_p50_ms": c.warm_p50_ms,
                    "warm_p95_ms": c.warm_p95_ms,
                    "failures": c.failures,
                })
            })
            .collect();
        let cases_json: Vec<Value> = self
            .cases
            .iter()
            .map(|r| {
                json!({
                    "case_id": r.case_id,
                    "category": r.category,
                    "pass": r.pass,
                    "status": r.status.as_str(),
                    "text_chars": r.text_chars,
                    "stages_ms": {
                        "fetch_ms": r.fetch_ms,
                        "extract_ms": r.extract_ms,
                        "total_ms": r.total_ms,
                    }
                })
            })
            .collect();
        let mut root = json!({
            "schema_version": 1,
            "report_kind": "doctor_bench",
            "anonymized": true,
            "battery_version": self.env.battery_version,
            "environment": {
                "os": self.env.os,
                "arch": self.env.arch,
                "rscr_version": self.env.rscr_version,
                "chrome_installed": self.env.chrome_installed,
                "obscura_installed": self.env.obscura_installed,
                "chrome_sandbox_usable": self.env.chrome_sandbox_usable,
                "chrome_no_sandbox_env": self.env.chrome_no_sandbox_env,
                "cold_warm": self.env.cold_warm,
                "timeout_secs": self.env.timeout_secs,
            },
            "peak_rss_kib": self.peak_rss_kib,
            "peak_rss_mb": peak_rss_mb,
            "latency_ms": {
                "cold": cold_json,
                "warm": warm_json,
            },
            "stages_ms": {
                "fetch_ms": self.total_fetch_ms,
                "extract_ms": self.total_extract_ms,
                "total_ms": self.total_ms,
            },
            "categories": categories_json,
            "failure_breakdown": self.failure_breakdown,
            "cases": cases_json,
        });
        if let Some(scorecard) = &self.comparison_scorecard {
            if let Some(obj) = root.as_object_mut() {
                obj.insert("comparison_scorecard".to_string(), scorecard.to_json());
            }
        }
        root
    }

    /// Render a GitHub-Issue-ready Markdown report with environment table,
    /// per-category table, failure breakdown, and collapsible JSON summary.
    pub fn to_markdown(&self) -> String {
        fn opt_ms(v: Option<u64>) -> String {
            v.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string())
        }
        fn pair_ms(p50: Option<u64>, p95: Option<u64>) -> String {
            match (p50, p95) {
                (Some(a), Some(b)) => format!("{a} / {b}"),
                _ => "-".to_string(),
            }
        }

        let peak_rss = match self.peak_rss_kib {
            Some(kib) => format!("{:.1} MiB ({kib} KiB)", (kib as f64) / 1024.0),
            None => "unavailable".to_string(),
        };

        let mut md = String::new();
        md.push_str("## rscr doctor --bench Report\n\n");
        md.push_str("### Environment\n\n");
        md.push_str("| Field | Value |\n|---|---|\n");
        md.push_str(&format!(
            "| OS / Arch | `{}/{}` |\n",
            self.env.os, self.env.arch
        ));
        md.push_str(&format!("| rscr Version | `{}` |\n", self.env.rscr_version));
        md.push_str(&format!(
            "| Battery Version | `v{}` |\n",
            self.env.battery_version
        ));
        md.push_str(&format!(
            "| Browser Tiers | chrome={}, obscura={}, sandbox={} |\n",
            self.env.chrome_installed, self.env.obscura_installed, self.env.chrome_sandbox_usable
        ));
        md.push_str(&format!("| Cold / Warm | `{}` |\n", self.env.cold_warm));
        md.push_str(&format!("| Timeout | `{}s` |\n", self.env.timeout_secs));
        md.push_str(&format!("| Peak RSS | {peak_rss} |\n"));
        md.push_str(&format!(
            "| Cold Latency (p50 / p95) | {} ms |\n",
            pair_ms(self.cold.p50_ms, self.cold.p95_ms)
        ));
        if let Some(warm) = &self.warm {
            md.push_str(&format!(
                "| Warm Latency (p50 / p95) | {} ms |\n",
                pair_ms(warm.p50_ms, warm.p95_ms)
            ));
        }
        md.push_str(&format!(
            "| Stages Total (`fetch_ms` / `extract_ms` / `total_ms`) | {} / {} / {} ms |\n\n",
            self.total_fetch_ms, self.total_extract_ms, self.total_ms
        ));

        md.push_str("### Per-Category Results\n\n");
        md.push_str(
            "| Category | Runs | OK | Success % | Cold p50/p95 (ms) | Warm p50/p95 (ms) |\n",
        );
        md.push_str("|---|---:|---:|---:|---:|---:|\n");
        for cat in &self.categories {
            md.push_str(&format!(
                "| `{}` | {} | {} | {:.1}% | {} | {} |\n",
                cat.category,
                cat.total,
                cat.ok,
                cat.success_rate_pct,
                pair_ms(cat.cold_p50_ms, cat.cold_p95_ms),
                pair_ms(cat.warm_p50_ms, cat.warm_p95_ms),
            ));
        }
        md.push('\n');

        md.push_str("### Failure Breakdown\n\n");
        if self.failure_breakdown.is_empty() {
            md.push_str("No failures recorded.\n\n");
        } else {
            md.push_str("| Status | Count |\n|---|---:|\n");
            for (status, count) in &self.failure_breakdown {
                md.push_str(&format!("| `{status}` | {count} |\n"));
            }
            md.push('\n');
        }

        md.push_str("### Stage Latency Breakdown (ms)\n\n");
        md.push_str("| Pass | Count | Total p50 | Total p95 | Fetch p50 | Extract p50 |\n");
        md.push_str("|---|---:|---:|---:|---:|---:|\n");
        md.push_str(&format!(
            "| `cold` | {} | {} | {} | {} | {} |\n",
            self.cold.count,
            opt_ms(self.cold.p50_ms),
            opt_ms(self.cold.p95_ms),
            opt_ms(self.cold.fetch_p50_ms),
            opt_ms(self.cold.extract_p50_ms),
        ));
        if let Some(warm) = &self.warm {
            md.push_str(&format!(
                "| `warm` | {} | {} | {} | {} | {} |\n",
                warm.count,
                opt_ms(warm.p50_ms),
                opt_ms(warm.p95_ms),
                opt_ms(warm.fetch_p50_ms),
                opt_ms(warm.extract_p50_ms),
            ));
        }
        md.push('\n');

        if let Some(scorecard) = &self.comparison_scorecard {
            md.push_str(&scorecard.to_markdown());
        }

        let json_pretty =
            serde_json::to_string_pretty(&self.to_json()).unwrap_or_else(|_| "{}".to_string());
        md.push_str("<details>\n<summary>Anonymized JSON Summary</summary>\n\n```json\n");
        md.push_str(&json_pretty);
        md.push_str("\n```\n\n</details>\n");
        md
    }
}

fn select_battery_cases(category_filter: Option<&str>) -> Result<Vec<BatteryCase>, String> {
    let Some(raw) = category_filter.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(STATIC_BATTERY.to_vec());
    };
    let wanted: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let matched: Vec<BatteryCase> = STATIC_BATTERY
        .iter()
        .copied()
        .filter(|c| wanted.iter().any(|w| w == c.category))
        .collect();
    if matched.is_empty() {
        return Err(format!(
            "unknown --category '{raw}'; valid categories: general_web, jp_news, x_search, x_profile, x_trends, reddit, hostile, official, research_ja, research_en"
        ));
    }
    Ok(matched)
}

async fn run_single_case(
    client: &HttpClient,
    case: &BatteryCase,
    target_url: &str,
    pass: &'static str,
    timeout: Duration,
) -> BenchCaseResult {
    let total_started = Instant::now();
    let fetch_started = Instant::now();
    let req = HttpRequest::get(target_url.to_string());
    let outcome = tokio::time::timeout(timeout, client.request(req)).await;
    let fetch_ms = fetch_started.elapsed().as_millis() as u64;

    match outcome {
        Err(_) => BenchCaseResult {
            case_id: case.id.to_string(),
            category: case.category.to_string(),
            pass,
            status: BenchStatus::Timeout,
            fetch_ms,
            extract_ms: 0,
            total_ms: total_started.elapsed().as_millis() as u64,
            text_chars: 0,
        },
        Ok(Err(err)) => {
            let status = classify_case_outcome(
                err.status,
                "",
                Some(err.kind.as_str()),
                Some(&err.message),
                case.expected_text,
                case.min_text_chars,
                case.allowed_status,
            );
            BenchCaseResult {
                case_id: case.id.to_string(),
                category: case.category.to_string(),
                pass,
                status,
                fetch_ms,
                extract_ms: 0,
                total_ms: total_started.elapsed().as_millis() as u64,
                text_chars: 0,
            }
        }
        Ok(Ok(resp)) => {
            let extract_started = Instant::now();
            let (decoded, _) = rustscrapling_http::decode_body_owned(
                &resp.headers,
                resp.body.clone(),
                &resp.final_url,
            );
            let extracted_text = match extract(
                &decoded,
                ExtractOptions {
                    page_url: Some(&resp.final_url),
                    query: None,
                    content_language: None,
                },
            ) {
                Ok(page) => {
                    if page.text.trim().is_empty() {
                        decoded.clone()
                    } else {
                        page.text
                    }
                }
                Err(_) => decoded.clone(),
            };
            let extract_ms = extract_started.elapsed().as_millis() as u64;
            let text_chars = extracted_text.trim().chars().count();
            let status = classify_case_outcome(
                Some(resp.status),
                &extracted_text,
                None,
                None,
                case.expected_text,
                case.min_text_chars,
                case.allowed_status,
            );
            BenchCaseResult {
                case_id: case.id.to_string(),
                category: case.category.to_string(),
                pass,
                status,
                fetch_ms,
                extract_ms,
                total_ms: total_started.elapsed().as_millis() as u64,
                text_chars,
            }
        }
    }
}

fn collect_env_info(args: &DoctorArgs) -> BenchEnvInfo {
    let chrome = crate::browser_adapter::chrome_executable();
    let obscura = rustscrapling_browser::installed::obscura_executable();
    let sandbox = rustscrapling_browser::check_sandbox_availability();
    let no_sandbox_env = rustscrapling_browser::chrome_no_sandbox_from_env();
    BenchEnvInfo {
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
        rscr_version: env!("CARGO_PKG_VERSION").to_string(),
        battery_version: BATTERY_VERSION,
        chrome_installed: chrome.is_some(),
        obscura_installed: obscura.is_some(),
        chrome_sandbox_usable: sandbox.usable,
        chrome_no_sandbox_env: no_sandbox_env,
        cold_warm: args.cold_warm,
        timeout_secs: args.timeout,
    }
}

fn make_bench_http_client(timeout: Duration, allow_local: bool) -> Result<HttpClient, String> {
    let mut opts = HttpOptions {
        direct: allow_local,
        timeout,
        read_timeout: timeout,
        block_internal_destinations: !allow_local,
        ..HttpOptions::default()
    };
    if !allow_local {
        crate::policy::guard_http(&mut opts);
    }
    HttpClient::new(opts).map_err(|e| format!("initializing benchmark HTTP client: {e}"))
}

pub fn run_bench(args: &DoctorArgs) -> Result<BenchReport, String> {
    if args.timeout == 0 {
        return Err("--timeout must be positive".to_string());
    }
    let cases = select_battery_cases(args.category.as_deref())?;
    let env = collect_env_info(args);
    let timeout = Duration::from_secs(args.timeout);
    let allow_local = args.battery_url.is_some();
    let mock_base = args
        .battery_url
        .as_deref()
        .map(|s| s.trim_end_matches('/').to_string());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("creating benchmark runtime: {e}"))?;

    let bench_started = Instant::now();
    let results = rt.block_on(async {
        let mut all_results = Vec::with_capacity(if args.cold_warm {
            cases.len() * 2
        } else {
            cases.len()
        });

        // Cold pass: fresh HttpClient per case so no pooled connections are reused.
        for case in &cases {
            let client = make_bench_http_client(timeout, allow_local)?;
            let target = match &mock_base {
                Some(base) => format!("{base}/{}", case.id),
                None => case.url.to_string(),
            };
            let res = run_single_case(&client, case, &target, "cold", timeout).await;
            all_results.push(res);
        }

        // Warm pass: single shared HttpClient across all cases.
        if args.cold_warm {
            let warm_client = make_bench_http_client(timeout, allow_local)?;
            for case in &cases {
                let target = match &mock_base {
                    Some(base) => format!("{base}/{}", case.id),
                    None => case.url.to_string(),
                };
                let res = run_single_case(&warm_client, case, &target, "warm", timeout).await;
                all_results.push(res);
            }
        }

        Ok::<Vec<BenchCaseResult>, String>(all_results)
    })?;

    let total_ms = bench_started.elapsed().as_millis() as u64;
    let rss = peak_rss_kib();
    let mut report = aggregate_report(env, results, rss, total_ms);
    if args.compare {
        report = report.with_comparison_scorecard();
    }
    Ok(report)
}

/// Entry point for `Command::Doctor(DoctorArgs)`.
/// Preserves 100% backward compatibility when invoked without `--bench`.
pub fn run_doctor_command(args: DoctorArgs) -> Result<(), String> {
    if !args.bench {
        return crate::install::run_doctor();
    }
    let report = run_bench(&args)?;
    let rendered = match args.format {
        DoctorBenchFormat::Md => report.to_markdown(),
        DoctorBenchFormat::Json => {
            serde_json::to_string_pretty(&report.to_json()).map_err(|e| e.to_string())? + "\n"
        }
    };
    if let Some(out_path) = &args.out {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating output directory: {e}"))?;
            }
        }
        std::fs::write(out_path, &rendered)
            .map_err(|e| format!("writing benchmark report to {}: {e}", out_path.display()))?;
    } else {
        print!("{rendered}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_args::{Cli, Command};
    use crate::research::runner::{build_research_summary, ResearchStagesMs};
    use crate::research::{SearchAttempt, SearchAttemptOutcome, SearchMetadata};
    use clap::Parser;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn taxonomy_classifies_all_failure_modes_and_ok() {
        let rich_body = format!(
            "Rust documentation article: {}",
            "Detailed content about Rust ownership and borrowing. ".repeat(8)
        );
        assert_eq!(
            classify_case_outcome(Some(200), &rich_body, None, None, "ownership", 200, &[200]),
            BenchStatus::Ok
        );

        // Strict #380: HTTP 200 with thin body (< min_text_chars) is NEVER ok.
        assert_eq!(
            classify_case_outcome(Some(200), "ownership", None, None, "ownership", 200, &[200]),
            BenchStatus::ThinSuccess
        );

        // Strict #380: HTTP 200 with JS-shell boilerplate is thin_success.
        assert_eq!(
            classify_case_outcome(
                Some(200),
                "Please enable JavaScript to view this page.",
                None,
                None,
                "ownership",
                200,
                &[200]
            ),
            BenchStatus::ThinSuccess
        );

        // Strict #380: HTTP 200 soft-404 page is soft_404.
        assert_eq!(
            classify_case_outcome(
                Some(200),
                "404 Not Found - The page you requested could not be found.",
                None,
                None,
                "ownership",
                50,
                &[200]
            ),
            BenchStatus::Soft404
        );

        // Bot wall (CAPTCHA / Cloudflare challenge) on HTTP 200.
        assert_eq!(
            classify_case_outcome(
                Some(200),
                "Just a moment... Verify you are human before continuing.",
                None,
                None,
                "ownership",
                50,
                &[200]
            ),
            BenchStatus::BotWall
        );

        // Rate limited (HTTP 429).
        assert_eq!(
            classify_case_outcome(
                Some(429),
                "Too Many Requests",
                None,
                None,
                "ownership",
                50,
                &[200]
            ),
            BenchStatus::RateLimited
        );

        // Empty body on HTTP 200 is upstream_empty.
        assert_eq!(
            classify_case_outcome(Some(200), "   \n  ", None, None, "ownership", 50, &[200]),
            BenchStatus::UpstreamEmpty
        );

        // Transport timeout.
        assert_eq!(
            classify_case_outcome(
                None,
                "",
                Some("timeout"),
                Some("request timed out"),
                "ownership",
                50,
                &[200]
            ),
            BenchStatus::Timeout
        );

        // Transport DNS/route error.
        assert_eq!(
            classify_case_outcome(
                None,
                "",
                Some("dns"),
                Some("failed to lookup address"),
                "ownership",
                50,
                &[200]
            ),
            BenchStatus::RouteError
        );
    }

    #[test]
    fn nearest_rank_percentiles_cold_and_warm() {
        assert_eq!(nearest_rank_percentile(&[], 50.0), None);
        assert_eq!(nearest_rank_percentile(&[42], 50.0), Some(42));
        assert_eq!(nearest_rank_percentile(&[42], 95.0), Some(42));

        let vals = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100];
        assert_eq!(nearest_rank_percentile(&vals, 50.0), Some(50));
        assert_eq!(nearest_rank_percentile(&vals, 95.0), Some(100));

        let env = BenchEnvInfo {
            os: "linux".into(),
            arch: "x86_64".into(),
            rscr_version: "0.2.0".into(),
            battery_version: BATTERY_VERSION,
            chrome_installed: false,
            obscura_installed: true,
            chrome_sandbox_usable: true,
            chrome_no_sandbox_env: false,
            cold_warm: true,
            timeout_secs: 15,
        };
        let cases = vec![
            BenchCaseResult {
                case_id: "gw_01".into(),
                category: "general_web".into(),
                pass: "cold",
                status: BenchStatus::Ok,
                fetch_ms: 100,
                extract_ms: 10,
                total_ms: 110,
                text_chars: 500,
            },
            BenchCaseResult {
                case_id: "gw_02".into(),
                category: "general_web".into(),
                pass: "cold",
                status: BenchStatus::Ok,
                fetch_ms: 200,
                extract_ms: 20,
                total_ms: 220,
                text_chars: 600,
            },
            BenchCaseResult {
                case_id: "gw_01".into(),
                category: "general_web".into(),
                pass: "warm",
                status: BenchStatus::Ok,
                fetch_ms: 30,
                extract_ms: 8,
                total_ms: 38,
                text_chars: 500,
            },
            BenchCaseResult {
                case_id: "gw_02".into(),
                category: "general_web".into(),
                pass: "warm",
                status: BenchStatus::ThinSuccess,
                fetch_ms: 40,
                extract_ms: 5,
                total_ms: 45,
                text_chars: 12,
            },
        ];
        let report = aggregate_report(env, cases, Some(65536), 413);
        assert_eq!(report.cold.p50_ms, Some(110));
        assert_eq!(report.cold.p95_ms, Some(220));
        let warm = report.warm.as_ref().expect("warm stats");
        assert_eq!(warm.p50_ms, Some(38));
        assert_eq!(warm.p95_ms, Some(45));
        assert_eq!(report.categories.len(), 1);
        assert_eq!(report.categories[0].ok, 3);
        assert_eq!(report.categories[0].total, 4);
        assert_eq!(report.categories[0].success_rate_pct, 75.0);
    }

    #[test]
    fn anonymization_invariant_no_urls_ips_queries_or_bodies_leak() {
        // Start a deterministic localhost mock server returning sensitive tokens in body/headers.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            for _ in 0..4 {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf);
                    let body = format!(
                        "<html><body><article><h1>JSON encoder and decoder</h1><p>{}</p><p>SECRET_TOKEN_XYZ=99999 cookie=session_secret_abc 192.168.1.42</p></article></body></html>",
                        "Getting Started with deterministic local benchmark content. ".repeat(8)
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nSet-Cookie: sid=super_secret_cookie\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let args = DoctorArgs {
            bench: true,
            cold_warm: true,
            format: DoctorBenchFormat::Md,
            out: None,
            timeout: 5,
            category: Some("general_web".to_string()),
            compare: false,
            battery_url: Some(format!("http://{addr}?api_key=leak_me&token=secret123")),
        };
        let report = run_bench(&args).expect("run_bench against mock server");
        let _ = server.join();

        let md = report.to_markdown();
        let json_str = serde_json::to_string_pretty(&report.to_json()).expect("serialize json");

        for output in [&md, &json_str] {
            assert!(!output.contains("127.0.0.1"), "IP leaked: {output}");
            assert!(!output.contains("192.168.1.42"), "body IP leaked: {output}");
            assert!(!output.contains("api_key"), "query param leaked: {output}");
            assert!(!output.contains("leak_me"), "query value leaked: {output}");
            assert!(!output.contains("secret123"), "token leaked: {output}");
            assert!(
                !output.contains("SECRET_TOKEN_XYZ"),
                "page body leaked: {output}"
            );
            assert!(
                !output.contains("super_secret_cookie"),
                "cookie leaked: {output}"
            );
            assert!(
                !output.contains("docs.python.org"),
                "static URL hostname leaked: {output}"
            );
            assert!(!output.contains("http://"), "raw URL leaked: {output}");
            assert!(!output.contains("https://"), "raw URL leaked: {output}");
            assert!(output.contains("gw_01"), "case_id missing");
            assert!(output.contains("general_web"), "category missing");
        }
    }

    #[test]
    fn doctor_cli_parsing_is_backward_compatible() {
        // Plain `rscr doctor` with no flags must parse with bench == false.
        let cli = Cli::try_parse_from(["rscr", "doctor"]).expect("parse plain doctor");
        match cli.command {
            Command::Doctor(args) => {
                assert!(!args.bench);
                assert!(args.cold_warm);
                assert_eq!(args.format, DoctorBenchFormat::Md);
                assert_eq!(args.timeout, 15);
                assert!(args.out.is_none());
                assert!(args.category.is_none());
            }
            _ => panic!("expected Command::Doctor"),
        }

        // `rscr doctor --bench --format md`
        let cli_bench = Cli::try_parse_from([
            "rscr",
            "doctor",
            "--bench",
            "--format",
            "md",
            "--category",
            "general_web",
            "--timeout",
            "10",
        ])
        .expect("parse doctor --bench");
        match cli_bench.command {
            Command::Doctor(args) => {
                assert!(args.bench);
                assert!(args.cold_warm);
                assert_eq!(args.format, DoctorBenchFormat::Md);
                assert_eq!(args.timeout, 10);
                assert_eq!(args.category.as_deref(), Some("general_web"));
            }
            _ => panic!("expected Command::Doctor"),
        }

        // `rscr doctor --bench --format json --cold-warm false`
        let cli_json = Cli::try_parse_from([
            "rscr",
            "doctor",
            "--bench",
            "--format",
            "json",
            "--cold-warm",
            "false",
        ])
        .expect("parse doctor --bench --format json --cold-warm false");
        match cli_json.command {
            Command::Doctor(args) => {
                assert!(args.bench);
                assert!(!args.cold_warm);
                assert_eq!(args.format, DoctorBenchFormat::Json);
            }
            _ => panic!("expected Command::Doctor"),
        }
    }

    #[test]
    fn research_summary_serializes_stages_ms_and_attempt_elapsed_ms() {
        let meta = SearchMetadata {
            engine: Some("ddg".to_string()),
            attempts: vec![SearchAttempt {
                engine: "ddg".to_string(),
                outcome: SearchAttemptOutcome::Ok,
                status: Some(200),
                hits: 5,
                reason: None,
                elapsed_ms: 87,
            }],
        };
        let stages = ResearchStagesMs {
            query_expand_ms: 4,
            provider_fanout_ms: 90,
            dedup_rank_ms: 2,
            search_stage_total_ms: 96,
            fetch_ms: 310,
            extract_ms: 24,
            total_ms: 430,
        };
        let summary = build_research_summary(&meta, 5, 4, 1, 0, &stages);
        assert_eq!(summary["event"], "research_summary");
        assert_eq!(summary["search"]["attempts"][0]["elapsed_ms"], 87);
        assert_eq!(summary["stages_ms"]["query_expand_ms"], 4);
        assert_eq!(summary["stages_ms"]["provider_fanout_ms"], 90);
        assert_eq!(summary["stages_ms"]["dedup_rank_ms"], 2);
        assert_eq!(summary["stages_ms"]["search_stage_total_ms"], 96);
        assert_eq!(summary["stages_ms"]["fetch_ms"], 310);
        assert_eq!(summary["stages_ms"]["extract_ms"], 24);
        assert_eq!(summary["stages_ms"]["total_ms"], 430);
    }

    #[test]
    fn battery_covers_all_roadmap_380_categories() {
        let required = [
            "general_web",
            "jp_news",
            "x_search",
            "x_profile",
            "x_trends",
            "reddit",
            "hostile",
            "official",
            "research_ja",
            "research_en",
        ];
        for cat in required {
            assert!(
                STATIC_BATTERY.iter().any(|c| c.category == cat),
                "missing required #380 category: {cat}"
            );
        }
        assert_eq!(BATTERY_VERSION, 1);
    }

    #[test]
    fn proc_status_vm_hwm_parser_extracts_kib() {
        let sample = "Name:\trustscrapling\nVmPeak:\t  123456 kB\nVmHWM:\t   48120 kB\nVmRSS:\t   40000 kB\n";
        assert_eq!(parse_proc_status_vm_hwm_kib(sample), Some(48120));
        assert_eq!(parse_proc_status_vm_hwm_kib("Name:\tfoo\n"), None);
    }

    fn sample_bench_env() -> BenchEnvInfo {
        BenchEnvInfo {
            os: "linux".into(),
            arch: "x86_64".into(),
            rscr_version: env!("CARGO_PKG_VERSION").into(),
            battery_version: BATTERY_VERSION,
            chrome_installed: false,
            obscura_installed: true,
            chrome_sandbox_usable: true,
            chrome_no_sandbox_env: false,
            cold_warm: true,
            timeout_secs: 15,
        }
    }

    fn sample_case(
        case_id: &str,
        category: &str,
        pass: &'static str,
        status: BenchStatus,
        total_ms: u64,
    ) -> BenchCaseResult {
        let extract_ms = total_ms.min(12);
        let fetch_ms = total_ms.saturating_sub(extract_ms);
        BenchCaseResult {
            case_id: case_id.into(),
            category: category.into(),
            pass,
            status,
            fetch_ms,
            extract_ms,
            total_ms,
            text_chars: if status == BenchStatus::Ok { 500 } else { 0 },
        }
    }

    #[test]
    fn compare_scorecard_emits_all_7_axes_in_markdown_and_json() {
        let cases = vec![
            sample_case("gw_01", "general_web", "cold", BenchStatus::Ok, 420),
            sample_case("gw_01", "general_web", "warm", BenchStatus::Ok, 180),
            sample_case("jp_01", "jp_news", "cold", BenchStatus::Ok, 510),
            sample_case("jp_01", "jp_news", "warm", BenchStatus::Ok, 240),
            sample_case("hs_01", "hostile", "cold", BenchStatus::Ok, 890),
            sample_case("hs_01", "hostile", "warm", BenchStatus::Ok, 320),
        ];
        let report = aggregate_report(sample_bench_env(), cases, Some(49152), 2560)
            .with_comparison_scorecard();

        let json = report.to_json();
        let scorecard_json = json
            .get("comparison_scorecard")
            .expect("comparison_scorecard present when enabled");
        assert_eq!(scorecard_json["roadmap_ref"], "#380");
        assert_eq!(scorecard_json["summary"]["total_axes"], 7);

        let axes = scorecard_json["axes"]
            .as_array()
            .expect("axes array in JSON");
        assert_eq!(axes.len(), 7);

        let expected_ids = [
            "discovery_search",
            "adversarial_fetch",
            "speed",
            "cost",
            "privacy",
            "deployment",
            "agent_fit",
        ];
        let expected_ja = [
            "発見・検索",
            "敵対的ページ取得",
            "速度",
            "コスト",
            "プライバシー",
            "配置",
            "エージェント適合",
        ];
        let md = report.to_markdown();
        assert!(md.contains("### 7-Axis Exa / Firecrawl Comparison Scorecard (Roadmap #380)"));

        for (id, ja) in expected_ids.iter().zip(expected_ja.iter()) {
            assert!(
                axes.iter().any(|a| a["id"] == *id),
                "missing axis '{id}' in JSON"
            );
            assert!(md.contains(id), "missing axis id '{id}' in Markdown");
            assert!(md.contains(ja), "missing Japanese label '{ja}' in Markdown");
        }

        // Fixed architectural wins + dynamic speed/agent_fit checks.
        let scorecard = report.comparison_scorecard.as_ref().expect("scorecard");
        assert_eq!(
            scorecard.axis("discovery_search").unwrap().status,
            CompareVerdict::Parity
        );
        assert!(scorecard
            .axis("discovery_search")
            .unwrap()
            .notes
            .contains("English semantic-index gap"));
        assert_eq!(
            scorecard.axis("adversarial_fetch").unwrap().status,
            CompareVerdict::Parity
        );
        assert_eq!(
            scorecard.axis("speed").unwrap().status,
            CompareVerdict::Winning
        );
        assert_eq!(
            scorecard.axis("cost").unwrap().status,
            CompareVerdict::Winning
        );
        assert_eq!(
            scorecard.axis("privacy").unwrap().status,
            CompareVerdict::Winning
        );
        assert_eq!(
            scorecard.axis("deployment").unwrap().status,
            CompareVerdict::Winning
        );
        assert_eq!(
            scorecard.axis("agent_fit").unwrap().status,
            CompareVerdict::Winning
        );
    }

    #[test]
    fn compare_speed_flips_across_1000ms_warm_p50_threshold() {
        let fast_cases = vec![
            sample_case("gw_01", "general_web", "cold", BenchStatus::Ok, 1200),
            sample_case("gw_01", "general_web", "warm", BenchStatus::Ok, 999),
        ];
        let fast_report = aggregate_report(sample_bench_env(), fast_cases, Some(32768), 2199)
            .with_comparison_scorecard();
        assert_eq!(
            fast_report
                .comparison_scorecard
                .as_ref()
                .unwrap()
                .axis("speed")
                .unwrap()
                .status,
            CompareVerdict::Winning
        );

        let slow_cases = vec![
            sample_case("gw_01", "general_web", "cold", BenchStatus::Ok, 1500),
            sample_case("gw_01", "general_web", "warm", BenchStatus::Ok, 1000),
        ];
        let slow_report = aggregate_report(sample_bench_env(), slow_cases, Some(32768), 2500)
            .with_comparison_scorecard();
        assert_eq!(
            slow_report
                .comparison_scorecard
                .as_ref()
                .unwrap()
                .axis("speed")
                .unwrap()
                .status,
            CompareVerdict::NotYetWinning
        );

        // Fast latency with broken success rate must NOT claim winning.
        let degraded_cases = vec![
            sample_case(
                "gw_01",
                "general_web",
                "cold",
                BenchStatus::ThinSuccess,
                120,
            ),
            sample_case("gw_01", "general_web", "warm", BenchStatus::ThinSuccess, 80),
        ];
        let degraded_report =
            aggregate_report(sample_bench_env(), degraded_cases, Some(32768), 200)
                .with_comparison_scorecard();
        assert_eq!(
            degraded_report
                .comparison_scorecard
                .as_ref()
                .unwrap()
                .axis("speed")
                .unwrap()
                .status,
            CompareVerdict::NotYetWinning
        );
    }

    #[test]
    fn compare_adversarial_fetch_marks_not_yet_winning_below_threshold() {
        let cases = vec![
            sample_case("gw_01", "general_web", "cold", BenchStatus::Ok, 300),
            sample_case("gw_01", "general_web", "warm", BenchStatus::Ok, 120),
            sample_case("hs_01", "hostile", "cold", BenchStatus::BotWall, 650),
            sample_case("hs_01", "hostile", "warm", BenchStatus::BotWall, 540),
        ];
        let report = aggregate_report(sample_bench_env(), cases, Some(40960), 1610)
            .with_comparison_scorecard();
        let adv = report
            .comparison_scorecard
            .as_ref()
            .unwrap()
            .axis("adversarial_fetch")
            .unwrap();
        assert_eq!(adv.status, CompareVerdict::NotYetWinning);
        assert!(adv.measured.contains("0/2 (0.0%)"));

        let md = report.to_markdown();
        assert!(md.contains("`not_yet_winning`"));
    }

    #[test]
    fn compare_flag_is_backward_compatible_when_omitted() {
        // Default CLI parsing keeps compare == false.
        let cli_default = Cli::try_parse_from(["rscr", "doctor", "--bench"])
            .expect("parse doctor --bench without --compare");
        match cli_default.command {
            Command::Doctor(args) => {
                assert!(args.bench);
                assert!(!args.compare);
            }
            _ => panic!("expected Command::Doctor"),
        }

        // Explicit `--compare` sets compare == true.
        let cli_compare =
            Cli::try_parse_from(["rscr", "doctor", "--bench", "--compare", "--format", "json"])
                .expect("parse doctor --bench --compare --format json");
        match cli_compare.command {
            Command::Doctor(args) => {
                assert!(args.bench);
                assert!(args.compare);
                assert_eq!(args.format, DoctorBenchFormat::Json);
            }
            _ => panic!("expected Command::Doctor"),
        }

        // Without `--compare`, JSON and Markdown omit the scorecard completely.
        let cases = vec![
            sample_case("gw_01", "general_web", "cold", BenchStatus::Ok, 250),
            sample_case("gw_01", "general_web", "warm", BenchStatus::Ok, 110),
        ];
        let report = aggregate_report(sample_bench_env(), cases, Some(32768), 360);
        assert!(report.comparison_scorecard.is_none());
        let json = report.to_json();
        assert!(json.get("comparison_scorecard").is_none());
        let md = report.to_markdown();
        assert!(!md.contains("Comparison Scorecard"));
    }
}
