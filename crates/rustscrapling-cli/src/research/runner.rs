//! `rustscrapling research` orchestration and output rendering.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustscrapling_extract::WarcWriter;
use rustscrapling_fetch::{FetchOptions, FetchTier, Fetcher};
use rustscrapling_http::{HttpClient, HttpOptions};
use rustscrapling_spider::AdaptiveStoppingTracker;
use serde_json::json;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::conflict::{
    conflicts_to_json, detect_numeric_conflicts, format_conflicts_markdown, ConflictDetectorConfig,
    ConflictSourceInput,
};
use super::fetch::{
    discover_research_fetch_handlers, fetch_one_timed, format_provider_http_error,
    format_provider_status_error, skipped, Fetched, ResearchBackend, Skipped,
};
use super::fusion::{select_query_adaptive_mmr_urls, FusionMmrConfig};

use super::search_builtin::{
    build_search_endpoint_url, parse_provider_json, search_builtin_engines_with_policy,
    search_swarm_engines, BuiltinEngineSpec, BuiltinSearchError, CommandSearchProvider,
    SearchAttempt, SearchAttemptOutcome, SearchHit, SearchMetadata, SearchProvider,
    SearchQuorumPolicy, SwarmPolicy,
};
use super::url_select::{
    canonicalize_url, deduplicate_urls, host_of_url, select_primary_hop_urls, text_token_hashes,
    token_hash_jaccard, AuthorityUrlInput,
};
use super::{
    apply_research_preset, daemon_compatible, research_http_tier_budget, ResearchArgs,
    ResearchFormat, ResearchTier, SearchEngineChoice,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResearchStagesMs {
    pub(crate) query_expand_ms: u64,
    pub(crate) provider_fanout_ms: u64,
    pub(crate) dedup_rank_ms: u64,
    pub(crate) search_stage_total_ms: u64,
    pub(crate) fetch_ms: u64,
    pub(crate) extract_ms: u64,
    pub(crate) total_ms: u64,
}

impl ResearchStagesMs {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        json!({
            "query_expand_ms": self.query_expand_ms,
            "provider_fanout_ms": self.provider_fanout_ms,
            "dedup_rank_ms": self.dedup_rank_ms,
            "search_stage_total_ms": self.search_stage_total_ms,
            "fetch_ms": self.fetch_ms,
            "extract_ms": self.extract_ms,
            "total_ms": self.total_ms,
        })
    }
}

pub(crate) fn build_research_summary(
    search_meta: &SearchMetadata,
    urls_total: usize,
    urls_emitted: usize,
    urls_skipped: usize,
    primary_hops_followed: usize,
    stages_ms: &ResearchStagesMs,
) -> serde_json::Value {
    json!({
        "schema_version": 1,
        "event": "research_summary",
        "search": search_meta.to_json(),
        "urls_total": urls_total,
        "urls_emitted": urls_emitted,
        "urls_skipped": urls_skipped,
        "primary_hops_followed": primary_hops_followed,
        "stages_ms": stages_ms.to_json(),
    })
}

/// Soft-quorum target for concurrent URL fetching: once at least this many
/// URLs succeed, a bounded tail grace window is armed so 1-2 stalling tail URLs
/// never hold up the entire research response.
pub(super) fn compute_fetch_quorum_target(total_urls: usize) -> usize {
    if total_urls <= 2 {
        total_urls
    } else {
        ((total_urls * 3) / 4).max(3).min(total_urls)
    }
}

/// Bounded tail-latency grace window after fetch quorum succeeds.
pub(super) fn compute_tail_grace_duration(timeout: Duration) -> Duration {
    (timeout / 4).clamp(Duration::from_millis(250), Duration::from_millis(1200))
}

/// Adaptive per-leg timeout budgeter for concurrent research fetches and 1-hop
/// `imozuru` follow-ups so one slow domain never starves queued sibling legs.
#[derive(Debug, Clone)]
pub(super) struct AdaptiveLegBudget {
    total_budget: Duration,
    concurrency: usize,
    min_leg_floor: Duration,
    completed_ms: Vec<u64>,
    slow_hosts: HashSet<String>,
}

impl AdaptiveLegBudget {
    pub(super) fn new(total_budget: Duration, concurrency: usize) -> Self {
        let floor = (total_budget / 5)
            .clamp(Duration::from_millis(500), Duration::from_millis(2000))
            .min(total_budget.max(Duration::from_millis(1)));
        Self {
            total_budget,
            concurrency: concurrency.max(1),
            min_leg_floor: floor,
            completed_ms: Vec::with_capacity(16),
            slow_hosts: HashSet::new(),
        }
    }

    pub(super) fn record_completion(&mut self, host: &str, elapsed_ms: u64, timed_out: bool) {
        if timed_out {
            if !host.is_empty() {
                self.slow_hosts.insert(host.to_ascii_lowercase());
            }
            return;
        }
        self.completed_ms.push(elapsed_ms);
        if self.completed_ms.len() >= 2 && !host.is_empty() {
            let median = self.median_ms();
            if median > 0 && elapsed_ms > median.saturating_mul(3).max(2500) {
                self.slow_hosts.insert(host.to_ascii_lowercase());
            }
        }
    }

    fn median_ms(&self) -> u64 {
        if self.completed_ms.is_empty() {
            return 0;
        }
        let mut sorted = self.completed_ms.clone();
        sorted.sort_unstable();
        sorted[sorted.len() / 2]
    }

    /// Compute the timeout budget for one fetch leg given its host, how many
    /// sibling legs are queued/in-flight in the wave, and how much wall time has
    /// already elapsed in the fetch stage.
    pub(super) fn budget_for_leg(
        &self,
        host: &str,
        remaining_legs: usize,
        elapsed: Duration,
    ) -> Duration {
        if self.total_budget.is_zero() {
            return Duration::ZERO;
        }
        let waves = remaining_legs.max(1).div_ceil(self.concurrency) as u32;
        let fair_cap = if waves > 1 {
            (self.total_budget / waves).max(self.min_leg_floor)
        } else {
            self.total_budget
        };

        let remaining_headroom = self
            .total_budget
            .saturating_sub(elapsed)
            .max(self.min_leg_floor);
        let mut budget = fair_cap.min(remaining_headroom);

        // Once sibling legs have established a baseline latency, tighten subsequent
        // legs (e.g. 1-hop follow-ups / backfill) against extreme stragglers while
        // preserving generous 3x median headroom.
        if self.completed_ms.len() >= 2 {
            let median = self.median_ms().max(250);
            let adaptive_cap = Duration::from_millis(median.saturating_mul(4))
                .max(self.min_leg_floor)
                .min(self.total_budget);
            budget = budget.min(adaptive_cap);
        }

        if !host.is_empty() && self.slow_hosts.contains(&host.to_ascii_lowercase()) {
            budget = (budget / 2).max(self.min_leg_floor);
        }

        budget.min(self.total_budget)
    }
}

pub fn run(mut args: ResearchArgs) -> Result<(), String> {
    apply_research_preset(&mut args);
    let lb = args.limitbreak.resolve()?;
    let filters = Arc::new(crate::research_filters::ResolvedResearchFilters::resolve(
        &args.filters,
    )?);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("creating tokio runtime: {e}"))?;

    rt.block_on(async move {
        let total_started = Instant::now();
        let mut stages_ms = ResearchStagesMs::default();

        let effective_query = filters.build_provider_query(&args.query);
        let mut candidate_urls = args.urls.clone();
        let mut lang_buckets: Vec<(String, Vec<String>)> = Vec::new();
        let provider_cmd = args
            .provider_cmd
            .clone()
            .or_else(|| std::env::var("RUSTSCRAPLING_SEARCH_PROVIDER_CMD").ok());
        let provider_url = args
            .provider_url
            .clone()
            .or_else(|| std::env::var("RUSTXNG_ENDPOINT").ok())
            .or_else(|| std::env::var("RUSTSCRAPLING_SEARCH_PROVIDER_URL").ok());

        let mut search_meta = SearchMetadata {
            engine: None,
            attempts: Vec::new(),
        };
        let mut search_hits: Vec<SearchHit> = Vec::new();
        let search_limit = args.max_urls.saturating_add(6);

        let mut options = HttpOptions {
            direct: args.direct,
            timeout: std::time::Duration::from_secs(args.timeout),
            ..HttpOptions::default()
        };
        crate::policy::guard_http(&mut options);
        let http = HttpClient::new(options)
            .map_err(|e| format!("initializing HTTP client: {e}"))?;

        let search_stage_started = Instant::now();
        let expand_started = Instant::now();
        let expanded_queries = if args.expand {
            crate::research::query_expand::expand_research_queries(
                &effective_query,
                args.language.as_deref(),
            )
        } else {
            Vec::new()
        };
        stages_ms.query_expand_ms = if args.expand {
            expand_started.elapsed().as_millis() as u64
        } else {
            0
        };

        let mut expanded_angle_counts: Option<serde_json::Value> = None;
        let fanout_started = Instant::now();
        if args.expand
            && !expanded_queries.is_empty()
            && (provider_cmd.is_some()
                || provider_url.is_some()
                || candidate_urls.is_empty()
                || args.search_engine.is_some())
        {
            let cfg = crate::research::query_expand::SearchConfig {
                provider_cmd: provider_cmd.clone(),
                provider_url: provider_url.clone(),
                search_engine: args.search_engine,
                categories: args.categories.clone(),
                language: args.language.clone(),
                direct: args.direct,
                timeout: args.timeout,
            };
            let per_angle_limit = (search_limit / 2).max(4);
            let (merged, meta) = crate::research::query_expand::run_expanded_search(
                &cfg,
                &http,
                &expanded_queries,
                per_angle_limit,
                search_limit,
            )
            .await?;
            search_meta = meta;
            expanded_angle_counts = Some(merged.angle_counts_json());
            candidate_urls.extend(merged.hits.iter().map(|h| h.url.clone()));
            search_hits.extend(merged.hits);
        } else {
            if let Some(cmd) = &provider_cmd {
                if filters.is_multilang() {
                    let per_provider_budget = Duration::from_secs(args.timeout.max(1));
                    let mut cmd_set = JoinSet::new();
                    for (idx, lang) in filters.langs.iter().cloned().enumerate() {
                        let cmd_tpl = cmd.replace("{lang}", &lang);
                        let q = effective_query.clone();
                        cmd_set.spawn(async move {
                            let started = Instant::now();
                            let task = tokio::task::spawn_blocking(move || {
                                let provider = CommandSearchProvider {
                                    cmd_template: cmd_tpl,
                                };
                                provider.search(&q, search_limit)
                            });
                            let (outcome, res) = match tokio::time::timeout(
                                per_provider_budget,
                                task,
                            )
                            .await
                            {
                                Ok(Ok(r)) => (SearchAttemptOutcome::NetworkError, r),
                                Ok(Err(e)) => (
                                    SearchAttemptOutcome::NetworkError,
                                    Err(format!("search provider task failed: {e}")),
                                ),
                                Err(_) => (
                                    SearchAttemptOutcome::Timeout,
                                    Err(format!(
                                        "provider_cmd timed out after {}ms",
                                        per_provider_budget.as_millis()
                                    )),
                                ),
                            };
                            (idx, lang, started.elapsed().as_millis() as u64, outcome, res)
                        });
                    }
                    type CommandSearchOutcome = (
                        usize,
                        String,
                        u64,
                        SearchAttemptOutcome,
                        Result<Vec<SearchHit>, String>,
                    );
                    let mut results: Vec<CommandSearchOutcome> = Vec::new();
                    while let Some(joined) = cmd_set.join_next().await {
                        match joined {
                            Ok(item) => results.push(item),
                            Err(e) => return Err(format!("search provider task failed: {e}")),
                        }
                    }
                    results.sort_by_key(|(idx, _, _, _, _)| *idx);
                    let mut last_err = None;
                    for (_, lang, elapsed_ms, err_outcome, res) in results {
                        match res {
                            Ok(hits) => {
                                search_meta.engine = Some("provider_cmd".to_string());
                                search_meta.attempts.push(SearchAttempt {
                                    engine: format!("provider_cmd[{lang}]"),
                                    outcome: SearchAttemptOutcome::Ok,
                                    status: None,
                                    hits: hits.len(),
                                    reason: None,
                                    elapsed_ms,
                                });
                                lang_buckets
                                    .push((lang, hits.iter().map(|h| h.url.clone()).collect()));
                                search_hits.extend(hits);
                            }
                            Err(e) => {
                                search_meta.attempts.push(SearchAttempt {
                                    engine: format!("provider_cmd[{lang}]"),
                                    outcome: err_outcome,
                                    status: None,
                                    hits: 0,
                                    reason: Some(e.clone()),
                                    elapsed_ms,
                                });
                                last_err = Some(e);
                            }
                        }
                    }
                    if lang_buckets.is_empty() {
                        if let Some(e) = last_err {
                            return Err(e);
                        }
                    }
                } else {
                    let started = Instant::now();
                    let provider = CommandSearchProvider {
                        cmd_template: cmd.clone(),
                    };
                    let hits = provider.search(&effective_query, search_limit)?;
                    search_meta.engine = Some("provider_cmd".to_string());
                    search_meta.attempts.push(SearchAttempt {
                        engine: "provider_cmd".to_string(),
                        outcome: SearchAttemptOutcome::Ok,
                        status: None,
                        hits: hits.len(),
                        reason: None,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    });
                    candidate_urls.extend(hits.iter().map(|h| h.url.clone()));
                    search_hits.extend(hits);
                }
            }
        // When `--swarm` is combined with an external provider (`--provider-url` /
        // `--provider-cmd`), launch Academic & Primary Knowledge Swarm legs
        // concurrently so they overlap with the external provider round-trip.
        let academic_swarm_handle = if args.swarm && (provider_url.is_some() || provider_cmd.is_some()) {
            let client = http.clone();
            let q = effective_query.clone();
            let lang = args.language.clone();
            let swarm_policy =
                SwarmPolicy::for_limit(search_limit, Duration::from_secs(args.timeout));
            Some(tokio::spawn(async move {
                let academic_specs = BuiltinEngineSpec::default_for(SearchEngineChoice::Academic);
                search_swarm_engines(
                    &client,
                    &academic_specs,
                    &q,
                    lang.as_deref(),
                    search_limit,
                    swarm_policy,
                )
                .await
            }))
        } else {
            None
        };

        if let Some(endpoint) = &provider_url {
            // User-configured search providers (--provider-url / RUSTXNG_ENDPOINT /
            // RUSTSCRAPLING_SEARCH_PROVIDER_URL) are exempt from RUSTSCRAPLING_PUBLIC_ONLY
            // so local RustXNG/SearXNG endpoints remain usable (#315). Fetched result URLs
            // and their redirects still go through the guarded `http` client above.
            let provider_options = HttpOptions {
                direct: args.direct || crate::policy::public_only(),
                timeout: std::time::Duration::from_secs(args.timeout),
                block_internal_destinations: false,
                ..HttpOptions::default()
            };
            let provider_http = Arc::new(
                HttpClient::new(provider_options)
                    .map_err(|e| format!("initializing search provider HTTP client: {e}"))?,
            );
            if filters.is_multilang() {
                let mut search_set = JoinSet::new();
                for (idx, lang) in filters.langs.iter().cloned().enumerate() {
                    let base_url = build_search_endpoint_url(
                        endpoint,
                        &effective_query,
                        args.categories.as_deref(),
                        Some(&lang),
                    )?;
                    let search_url = crate::research_filters::append_time_range_param(
                        &base_url,
                        filters.time_range,
                    )?;
                    let client = Arc::clone(&provider_http);
                    search_set.spawn(async move {
                        let started = Instant::now();
                        let resp = client
                            .get(search_url)
                            .await
                            .map_err(|e| format_provider_http_error(&e))?;
                        if !(200..300).contains(&resp.status) {
                            return Err(format_provider_status_error(resp.status));
                        }
                        let raw = String::from_utf8_lossy(&resp.body);
                        let hits = parse_provider_json(&raw, search_limit)?;
                        Ok::<_, String>((
                            idx,
                            lang,
                            resp.status,
                            started.elapsed().as_millis() as u64,
                            hits,
                        ))
                    });
                }
                let mut gathered: Vec<(usize, String, u16, u64, Vec<SearchHit>)> = Vec::new();
                let mut last_err: Option<String> = None;
                while let Some(joined) = search_set.join_next().await {
                    match joined {
                        Ok(Ok(item)) => gathered.push(item),
                        Ok(Err(e)) => last_err = Some(e),
                        Err(e) => last_err = Some(format!("search task failed: {e}")),
                    }
                }
                gathered.sort_by_key(|(idx, _, _, _, _)| *idx);
                if gathered.is_empty() {
                    if let Some(e) = last_err {
                        return Err(e);
                    }
                }
                for (_, lang, status, elapsed_ms, hits) in gathered {
                    search_meta.engine = Some("provider_url".to_string());
                    search_meta.attempts.push(SearchAttempt {
                        engine: format!("provider_url[{lang}]"),
                        outcome: SearchAttemptOutcome::Ok,
                        status: Some(status),
                        hits: hits.len(),
                        reason: None,
                        elapsed_ms,
                    });
                    lang_buckets.push((lang, hits.iter().map(|h| h.url.clone()).collect()));
                    search_hits.extend(hits);
                }
            } else {
                let base_url = build_search_endpoint_url(
                    endpoint,
                    &effective_query,
                    args.categories.as_deref(),
                    args.language.as_deref(),
                )?;
                let search_url = crate::research_filters::append_time_range_param(
                    &base_url,
                    filters.time_range,
                )?;
                let started = Instant::now();
                let resp = provider_http
                    .get(search_url)
                    .await
                    .map_err(|e| format_provider_http_error(&e))?;
                if !(200..300).contains(&resp.status) {
                    return Err(format_provider_status_error(resp.status));
                }
                let raw = String::from_utf8_lossy(&resp.body);
                let hits = parse_provider_json(&raw, search_limit)?;
                search_meta.engine = Some("provider_url".to_string());
                search_meta.attempts.push(SearchAttempt {
                    engine: "provider_url".to_string(),
                    outcome: SearchAttemptOutcome::Ok,
                    status: Some(resp.status),
                    hits: hits.len(),
                    reason: None,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                });
                candidate_urls.extend(hits.iter().map(|h| h.url.clone()));
                search_hits.extend(hits);
            }
        }

        // Priority: external providers (--provider-url / RUSTXNG_ENDPOINT / --provider-cmd)
        // keep their exact existing behavior. Otherwise, when no explicit --url seeds are
        // supplied (or --search-engine / --swarm is explicitly requested), use built-in keyless
        // search or Multi-Engine Swarm fan-out.
        if provider_cmd.is_none() && provider_url.is_none() {
            if candidate_urls.is_empty() || args.search_engine.is_some() || args.swarm {
                let choice = if args.swarm {
                    args.search_engine.unwrap_or(SearchEngineChoice::Swarm)
                } else {
                    args.search_engine.unwrap_or_default()
                };
                let specs = Arc::new(BuiltinEngineSpec::default_for(choice));
                let use_swarm = args.swarm || choice.is_swarm_mode();
                let swarm_policy =
                    SwarmPolicy::for_limit(search_limit, Duration::from_secs(args.timeout));
                let quorum_policy = SearchQuorumPolicy::for_limit(
                    search_limit,
                    Duration::from_secs(args.timeout),
                );
                if filters.is_multilang() {
                    let http_arc = Arc::new(http.clone());
                    let mut builtin_set = JoinSet::new();
                    for (idx, lang) in filters.langs.iter().cloned().enumerate() {
                        let client = Arc::clone(&http_arc);
                        let specs = Arc::clone(&specs);
                        let q = effective_query.clone();
                        builtin_set.spawn(async move {
                            let res = if use_swarm {
                                search_swarm_engines(
                                    &client,
                                    &specs,
                                    &q,
                                    Some(&lang),
                                    search_limit,
                                    swarm_policy,
                                )
                                .await
                            } else {
                                search_builtin_engines_with_policy(
                                    &client,
                                    &specs,
                                    &q,
                                    Some(&lang),
                                    search_limit,
                                    quorum_policy,
                                )
                                .await
                            };
                            (idx, lang, res)
                        });
                    }
                    let mut gathered = Vec::new();
                    let mut last_err: Option<BuiltinSearchError> = None;
                    while let Some(joined) = builtin_set.join_next().await {
                        if let Ok((idx, lang, res)) = joined {
                            match res {
                                Ok(r) => gathered.push((idx, lang, r)),
                                Err(err) => {
                                    search_meta.attempts.extend(err.attempts.clone());
                                    last_err = Some(err);
                                }
                            }
                        }
                    }
                    gathered.sort_by_key(|(idx, _, _)| *idx);
                    if gathered.is_empty() {
                        if let Some(err) = last_err {
                            stages_ms.provider_fanout_ms = fanout_started.elapsed().as_millis() as u64;
                            stages_ms.search_stage_total_ms = search_stage_started.elapsed().as_millis() as u64;
                            stages_ms.total_ms = total_started.elapsed().as_millis() as u64;
                            eprintln!(
                                "{}",
                                build_research_summary(&search_meta, 0, 0, 0, 0, &stages_ms)
                            );
                            return Err(err.to_string());
                        }
                    }
                    for (_, lang, res) in gathered {
                        if search_meta.engine.is_none() {
                            search_meta.engine = Some(if use_swarm {
                                "swarm".to_string()
                            } else {
                                res.engine.as_str().to_string()
                            });
                        }
                        search_meta.attempts.extend(res.attempts);
                        lang_buckets.push((lang, res.hits.iter().map(|h| h.url.clone()).collect()));
                        search_hits.extend(res.hits);
                    }
                } else {
                    let res = if use_swarm {
                        search_swarm_engines(
                            &http,
                            &specs,
                            &effective_query,
                            args.language.as_deref(),
                            search_limit,
                            swarm_policy,
                        )
                        .await
                    } else {
                        search_builtin_engines_with_policy(
                            &http,
                            &specs,
                            &effective_query,
                            args.language.as_deref(),
                            search_limit,
                            quorum_policy,
                        )
                        .await
                    };
                    match res {
                        Ok(res) => {
                            search_meta.engine = Some(if use_swarm {
                                "swarm".to_string()
                            } else {
                                res.engine.as_str().to_string()
                            });
                            search_meta.attempts = res.attempts;
                            candidate_urls.extend(res.hits.iter().map(|h| h.url.clone()));
                            search_hits.extend(res.hits);
                        }
                        Err(err) => {
                            search_meta.attempts = err.attempts.clone();
                            stages_ms.provider_fanout_ms = fanout_started.elapsed().as_millis() as u64;
                            stages_ms.search_stage_total_ms = search_stage_started.elapsed().as_millis() as u64;
                            stages_ms.total_ms = total_started.elapsed().as_millis() as u64;
                            eprintln!(
                                "{}",
                                build_research_summary(&search_meta, 0, 0, 0, 0, &stages_ms)
                            );
                            return Err(err.to_string());
                        }
                    }
                }
            } else if search_meta.engine.is_none() {
                search_meta.engine = Some("urls".to_string());
            }
        } else if let Some(handle) = academic_swarm_handle {
            // Collect Academic & Primary Knowledge Swarm legs that ran concurrently
            // with the external search provider.
            if let Ok(Ok(res)) = handle.await {
                search_meta.attempts.extend(res.attempts);
                candidate_urls.extend(res.hits.iter().map(|h| h.url.clone()));
                search_hits.extend(res.hits);
            }
        }
        }

        stages_ms.provider_fanout_ms = fanout_started.elapsed().as_millis() as u64;
        let dedup_rank_started = Instant::now();
        let mut failures: Vec<Skipped> = Vec::new();
        if filters.has_site_filter() {
            let mut kept_candidates = Vec::with_capacity(candidate_urls.len());
            for u in candidate_urls {
                match filters.check_site(&u) {
                    Ok(()) => kept_candidates.push(u),
                    Err(reason) => failures.push(skipped(&u, "filtered_site", reason)),
                }
            }
            candidate_urls = kept_candidates;
            for (_, bucket_urls) in &mut lang_buckets {
                let mut kept = Vec::with_capacity(bucket_urls.len());
                for u in bucket_urls.drain(..) {
                    match filters.check_site(&u) {
                        Ok(()) => kept.push(u),
                        Err(reason) => failures.push(skipped(&u, "filtered_site", reason)),
                    }
                }
                *bucket_urls = kept;
            }
        }

        const MAX_PER_HOST: usize = 2;
        let all_selected_urls: Vec<(String, Option<String>)> = if !lang_buckets.is_empty() {
            let mut combined: Vec<(String, Option<String>)> =
                deduplicate_urls(candidate_urls, args.max_urls)
                    .into_iter()
                    .map(|u| (u, None))
                    .collect();
            let remaining = args.max_urls.saturating_sub(combined.len());
            let mut existing: HashSet<String> =
                combined.iter().map(|(u, _)| canonicalize_url(u)).collect();
            for (u, lang) in crate::research_filters::select_multilang_urls(
                lang_buckets,
                remaining,
                MAX_PER_HOST,
            ) {
                if existing.insert(canonicalize_url(&u)) {
                    combined.push((u, lang));
                }
            }
            combined
        } else if search_hits.is_empty() {
            deduplicate_urls(candidate_urls, args.max_urls)
                .into_iter()
                .map(|u| (u, None))
                .collect()
        } else {
            let mut hit_meta: HashMap<String, (&str, &str)> =
                HashMap::with_capacity(search_hits.len());
            for hit in &search_hits {
                hit_meta
                    .entry(canonicalize_url(&hit.url))
                    .or_insert((hit.title.as_str(), hit.snippet.as_str()));
            }
            let inputs: Vec<AuthorityUrlInput> = candidate_urls
                .into_iter()
                .enumerate()
                .map(|(original_rank, url)| {
                    let canon = canonicalize_url(&url);
                    let (title, snippet) = hit_meta.get(&canon).copied().unwrap_or(("", ""));
                    AuthorityUrlInput {
                        url,
                        title: title.to_owned(),
                        snippet: snippet.to_owned(),
                        original_rank,
                    }
                })
                .collect();
            let cfg = FusionMmrConfig {
                limit: args.max_urls,
                max_per_host: MAX_PER_HOST,
                ..FusionMmrConfig::default()
            };
            select_query_adaptive_mmr_urls(&args.query, inputs, &cfg)
                .into_iter()
                .map(|sel| (sel.url, None))
                .collect()
        };
        let (urls, reserve_search_urls) = if args.follow_primary && args.max_urls >= 2 {
            let hop_reserve = (args.max_urls / 3).clamp(1, 3);
            let initial_cap = args.max_urls.saturating_sub(hop_reserve).max(1);
            let mut initial = all_selected_urls;
            let reserve = if initial.len() > initial_cap {
                initial.split_off(initial_cap)
            } else {
                Vec::new()
            };
            (initial, reserve)
        } else {
            (all_selected_urls, Vec::new())
        };
        let mut fetched_url_set: HashSet<String> = HashSet::with_capacity(urls.len());
        let mut host_counts: HashMap<String, usize> = HashMap::with_capacity(urls.len());
        for (u, _) in &urls {
            let canon = canonicalize_url(u);
            let host = super::host_from_canonical(&canon)
                .map(str::to_owned)
                .unwrap_or_else(|| host_of_url(u));
            fetched_url_set.insert(canon);
            *host_counts.entry(host).or_insert(0) += 1;
        }
        stages_ms.dedup_rank_ms = dedup_rank_started.elapsed().as_millis() as u64;
        stages_ms.search_stage_total_ms = search_stage_started.elapsed().as_millis() as u64;
        let mut total_urls = urls.len();
        if urls.is_empty() {
            for skip in &failures {
                eprintln!(
                    "{}",
                    json!({
                        "schema_version": 1,
                        "event": "research_skipped",
                        "url": skip.url,
                        "error_kind": skip.kind,
                        "message": skip.message,
                    })
                );
            }
            if !failures.is_empty() {
                stages_ms.total_ms = total_started.elapsed().as_millis() as u64;
                eprintln!(
                    "{}",
                    build_research_summary(&search_meta, 0, 0, failures.len(), 0, &stages_ms)
                );
                return Err(format!(
                    "no URL matched active filters ({} skipped; see the research_skipped lines)",
                    failures.len()
                ));
            }
            return Err("no URLs from search provider or --url; specify --provider-url (or RUSTXNG_ENDPOINT), --provider-cmd, or --url".into());
        }

        let tier = match args.tier {
            ResearchTier::Http => FetchTier::Http,
            ResearchTier::Auto => FetchTier::Auto,
        };
        let daemon_client = if daemon_compatible(&args) {
            crate::daemon::discover_compatible_client(lb.as_deref()).await?
        } else {
            None
        };
        let timeout = std::time::Duration::from_secs(args.timeout);
        let (backend, lane) = if let Some(client) = daemon_client {
            (Arc::new(ResearchBackend::Daemon(client)), None)
        } else {
            let mut fetcher = Fetcher::new(
                http,
                FetchOptions {
                    timeout: Some(timeout),
                    request_budget: Some(timeout),
                    http_tier_timeout: Some(research_http_tier_budget(timeout)),
                    archive_fallback: args.archive_fallback,
                    ..FetchOptions::default()
                },
            );
            if let Some(runtime) = &lb {
                fetcher = fetcher.with_limitbreak(Arc::clone(runtime));
            }
            // `auto` escalates to a browser when Obscura or Chrome is already
            // installed, without stalling multi-URL research on a 150 MiB download.
            let lane = match args.tier {
                ResearchTier::Auto => crate::browser_adapter::BrowserLane::open_configured(
                    crate::browser_adapter::BrowserLaneOptions {
                        chrome_no_sandbox: rustscrapling_browser::chrome_no_sandbox_from_env(),
                        disable_auto_install: true,
                        ..crate::browser_adapter::BrowserLaneOptions::default()
                    },
                ),
                ResearchTier::Http => None,
            };
            if let Some(lane) = &lane {
                fetcher = fetcher.with_browser(lane.backend());
            }
            (Arc::new(ResearchBackend::Direct(Box::new(fetcher))), lane)
        };
        let warc = match &args.warc {
            Some(path) => Some(Arc::new(WarcWriter::create(path)?)),
            None => None,
        };
        let sem = Arc::new(Semaphore::new(args.concurrency.max(1)));
        let query = Arc::new(args.query.clone());

        let mut fetched: Vec<Fetched> = Vec::new();
        let live_urls: Vec<(usize, String, Option<String>)> = urls
            .into_iter()
            .enumerate()
            .map(|(order, (url, lang))| (order, url, lang))
            .collect();

        let fetch_plugins = match backend.as_ref() {
            ResearchBackend::Direct(_) => discover_research_fetch_handlers(),
            ResearchBackend::Daemon(_) => None,
        };
        let fetch_stage_started = Instant::now();
        let total_live = live_urls.len();
        let quorum_target = compute_fetch_quorum_target(total_live);
        let tail_grace = compute_tail_grace_duration(timeout);
        let mut leg_budgeter = AdaptiveLegBudget::new(timeout, args.concurrency.max(1));
        let mut in_flight_urls: HashMap<usize, String> = HashMap::with_capacity(total_live);
        let mut join_set = JoinSet::new();
        for (order, url, lang) in live_urls {
            in_flight_urls.insert(order, url.clone());
            let host = host_of_url(&url);
            let leg_timeout = leg_budgeter.budget_for_leg(
                &host,
                total_live,
                fetch_stage_started.elapsed(),
            );
            let backend = Arc::clone(&backend);
            let sem = Arc::clone(&sem);
            let query = Arc::clone(&query);
            let warc = warc.clone();
            let filters = Arc::clone(&filters);
            let plugins = fetch_plugins.clone();
            join_set.spawn(async move {
                let _permit = sem
                    .acquire()
                    .await
                    .map_err(|_| (order, skipped(&url, "cancelled", "fetch queue closed")))?;
                let (digest, doc, signal, primary_links, timings) = match tokio::time::timeout(
                    leg_timeout,
                    fetch_one_timed(
                        &backend,
                        url.clone(),
                        tier,
                        leg_timeout,
                        &query,
                        warc.as_deref(),
                        &filters,
                        plugins,
                    ),
                )
                .await
                {
                    Ok(res) => res.map_err(|skip| (order, skip))?,
                    Err(_) => {
                        return Err((
                            order,
                            skipped(
                                &url,
                                "timeout",
                                format!("leg budget exceeded ({}ms)", leg_timeout.as_millis()),
                            ),
                        ));
                    }
                };
                Ok::<_, (usize, Skipped)>(Fetched {
                    order,
                    lang,
                    digest,
                    doc,
                    signal,
                    primary_links,
                    timings,
                })
            });
        }

        let mut tail_deadline: Option<tokio::time::Instant> = None;
        while !join_set.is_empty() {
            let next_res = match tail_deadline {
                Some(dl) => tokio::select! {
                    res = join_set.join_next() => Some(res),
                    _ = tokio::time::sleep_until(dl) => None,
                },
                None => Some(join_set.join_next().await),
            };
            let Some(maybe_res) = next_res else {
                // Soft-quorum tail-latency cutoff: abort slow tail URLs once a healthy
                // quorum has succeeded and the bounded tail grace window has elapsed.
                join_set.abort_all();
                let mut remaining: Vec<(usize, String)> = in_flight_urls.drain().collect();
                remaining.sort_by_key(|(order, _)| *order);
                for (_, rem_url) in remaining {
                    leg_budgeter.record_completion(&host_of_url(&rem_url), 0, true);
                    failures.push(skipped(
                        &rem_url,
                        "tail_timeout",
                        format!(
                            "cancelled slow tail fetch after {}ms grace once quorum ({}/{}) succeeded",
                            tail_grace.as_millis(),
                            fetched.len(),
                            total_live
                        ),
                    ));
                }
                break;
            };
            let Some(res) = maybe_res else {
                break;
            };
            match res {
                Ok(Ok(item)) => {
                    in_flight_urls.remove(&item.order);
                    leg_budgeter.record_completion(
                        &host_of_url(&item.doc.source_url),
                        item.timings.fetch_ms,
                        false,
                    );
                    fetched.push(item);
                    if tail_deadline.is_none()
                        && total_live > 2
                        && fetched.len() >= quorum_target
                        && !join_set.is_empty()
                    {
                        tail_deadline = Some(tokio::time::Instant::now() + tail_grace);
                    }
                }
                Ok(Err((order, skip))) => {
                    in_flight_urls.remove(&order);
                    leg_budgeter.record_completion(
                        &host_of_url(&skip.url),
                        0,
                        skip.kind == "timeout" || skip.kind == "tail_timeout",
                    );
                    failures.push(skip);
                }
                Err(e) => failures.push(skipped("", "task_failed", e.to_string())),
            }
        }
        // Preserve the search ranking despite concurrent completion.
        fetched.sort_by_key(|f| f.order);

        let mut adaptive_stopper = AdaptiveStoppingTracker::from_query(&args.query);
        for item in &fetched {
            let cap: usize = item.doc.blocks.iter().map(|b| b.text.len() + 1).sum();
            let mut body = String::with_capacity(cap);
            for b in &item.doc.blocks {
                if !body.is_empty() {
                    body.push('\n');
                }
                body.push_str(&b.text);
            }
            let _ = adaptive_stopper.observe_document(&body);
        }

        let mut primary_hops_followed = 0usize;
        if args.follow_primary && !adaptive_stopper.should_stop() {
            for item in &fetched {
                fetched_url_set.insert(canonicalize_url(&item.doc.source_url));
            }
            let remaining_budget = args.max_urls.saturating_sub(total_urls);
            let hop_targets = select_primary_hop_urls(
                &fetched,
                &fetched_url_set,
                &host_counts,
                remaining_budget,
                MAX_PER_HOST,
            );
            if !hop_targets.is_empty() {
                let mut hop_set = JoinSet::new();
                let base_order = total_urls;
                let hop_count = hop_targets.len();
                for (idx, target) in hop_targets.into_iter().enumerate() {
                    if let Err(reason) = filters.check_site(&target.url) {
                        failures.push(skipped(&target.url, "filtered_site", reason));
                        continue;
                    }
                    fetched_url_set.insert(canonicalize_url(&target.url));
                    let hop_host = host_of_url(&target.url);
                    let hop_timeout = leg_budgeter.budget_for_leg(
                        &hop_host,
                        hop_count,
                        fetch_stage_started.elapsed(),
                    );
                    *host_counts.entry(hop_host).or_insert(0) += 1;
                    total_urls += 1;
                    let backend = Arc::clone(&backend);
                    let sem = Arc::clone(&sem);
                    let query = Arc::clone(&query);
                    let warc = warc.clone();
                    let filters = Arc::clone(&filters);
                    let plugins = fetch_plugins.clone();
                    hop_set.spawn(async move {
                        let _permit = sem
                            .acquire()
                            .await
                            .map_err(|_| skipped(&target.url, "cancelled", "fetch queue closed"))?;
                        let (digest, mut doc, signal, _, timings) = match tokio::time::timeout(
                            hop_timeout,
                            fetch_one_timed(
                                &backend,
                                target.url.clone(),
                                tier,
                                hop_timeout,
                                &query,
                                warc.as_deref(),
                                &filters,
                                plugins,
                            ),
                        )
                        .await
                        {
                            Ok(res) => res?,
                            Err(_) => {
                                return Err(skipped(
                                    &target.url,
                                    "timeout",
                                    format!(
                                        "primary-hop leg budget exceeded ({}ms)",
                                        hop_timeout.as_millis()
                                    ),
                                ));
                            }
                        };
                        doc.apply_cited_by(target.cited_by);
                        Ok::<_, Skipped>(Fetched {
                            order: base_order + idx,
                            lang: None,
                            digest,
                            doc,
                            signal,
                            primary_links: Vec::new(),
                            timings,
                        })
                    });
                }
                while let Some(res) = hop_set.join_next().await {
                    match res {
                        Ok(Ok(item)) => {
                            primary_hops_followed += 1;
                            leg_budgeter.record_completion(
                                &host_of_url(&item.doc.source_url),
                                item.timings.fetch_ms,
                                false,
                            );
                            let cap: usize = item.doc.blocks.iter().map(|b| b.text.len() + 1).sum();
                            let mut body = String::with_capacity(cap);
                            for b in &item.doc.blocks {
                                if !body.is_empty() {
                                    body.push('\n');
                                }
                                body.push_str(&b.text);
                            }
                            let _ = adaptive_stopper.observe_document(&body);
                            fetched.push(item);
                        }
                        Ok(Err(skip)) => {
                            leg_budgeter.record_completion(
                                &host_of_url(&skip.url),
                                0,
                                skip.kind == "timeout",
                            );
                            failures.push(skip);
                        }
                        Err(e) => failures.push(skipped("", "task_failed", e.to_string())),
                    }
                }
            }

            // Backfill unused reserve slots with remaining search hits when fewer
            // 1-hop primary candidates were available than reserved, unless
            // adaptive stopping already detected evidence saturation.
            let leftover = args.max_urls.saturating_sub(total_urls);
            if leftover > 0 && !reserve_search_urls.is_empty() && !adaptive_stopper.should_stop() {
                let mut backfill_set = JoinSet::new();
                let base_order = total_urls;
                let mut queued = 0usize;
                for (url, lang) in reserve_search_urls {
                    if queued >= leftover {
                        break;
                    }
                    let canon = canonicalize_url(&url);
                    if !fetched_url_set.insert(canon) {
                        continue;
                    }
                    let host = host_of_url(&url);
                    let backfill_timeout = leg_budgeter.budget_for_leg(
                        &host,
                        leftover,
                        fetch_stage_started.elapsed(),
                    );
                    let count = host_counts.entry(host).or_insert(0);
                    if *count >= MAX_PER_HOST {
                        continue;
                    }
                    *count += 1;
                    let order = base_order + queued;
                    queued += 1;
                    total_urls += 1;
                    let backend = Arc::clone(&backend);
                    let sem = Arc::clone(&sem);
                    let query = Arc::clone(&query);
                    let warc = warc.clone();
                    let filters = Arc::clone(&filters);
                    let plugins = fetch_plugins.clone();
                    backfill_set.spawn(async move {
                        let _permit = sem
                            .acquire()
                            .await
                            .map_err(|_| skipped(&url, "cancelled", "fetch queue closed"))?;
                        let (digest, doc, signal, primary_links, timings) =
                            match tokio::time::timeout(
                                backfill_timeout,
                                fetch_one_timed(
                                    &backend,
                                    url.clone(),
                                    tier,
                                    backfill_timeout,
                                    &query,
                                    warc.as_deref(),
                                    &filters,
                                    plugins,
                                ),
                            )
                            .await
                            {
                                Ok(res) => res?,
                                Err(_) => {
                                    return Err(skipped(
                                        &url,
                                        "timeout",
                                        format!(
                                            "backfill leg budget exceeded ({}ms)",
                                            backfill_timeout.as_millis()
                                        ),
                                    ));
                                }
                            };
                        Ok::<_, Skipped>(Fetched {
                            order,
                            lang,
                            digest,
                            doc,
                            signal,
                            primary_links,
                            timings,
                        })
                    });
                }
                while let Some(res) = backfill_set.join_next().await {
                    match res {
                        Ok(Ok(item)) => fetched.push(item),
                        Ok(Err(skip)) => failures.push(skip),
                        Err(e) => failures.push(skipped("", "task_failed", e.to_string())),
                    }
                }
            }
        }

        if let Some(lane) = lane {
            lane.shutdown().await;
        }
        let fetch_stage_wall_ms = fetch_stage_started.elapsed().as_millis() as u64;
        let fetch_sum_ms: u64 = fetched.iter().map(|f| f.timings.fetch_ms).sum();
        let extract_sum_ms: u64 = fetched.iter().map(|f| f.timings.extract_ms).sum();
        if fetch_sum_ms + extract_sum_ms == 0 {
            stages_ms.fetch_ms = fetch_stage_wall_ms;
            stages_ms.extract_ms = 0;
        } else if extract_sum_ms <= fetch_stage_wall_ms {
            stages_ms.extract_ms = extract_sum_ms;
            stages_ms.fetch_ms = fetch_stage_wall_ms.saturating_sub(extract_sum_ms);
        } else {
            let denom = (fetch_sum_ms + extract_sum_ms) as f64;
            let est_extract = ((fetch_stage_wall_ms as f64) * (extract_sum_ms as f64) / denom)
                .round() as u64;
            stages_ms.extract_ms = est_extract.min(fetch_stage_wall_ms);
            stages_ms.fetch_ms = fetch_stage_wall_ms.saturating_sub(stages_ms.extract_ms);
        }
        if args.follow_primary {
            fetched.sort_by_key(|f| {
                (
                    f.signal.tier.priority_rank(),
                    f.doc.cited_by.is_none(),
                    f.order,
                )
            });
        } else {
            fetched.sort_by_key(|f| f.order);
        }

        // Every skipped URL is reported (stderr, one JSON object per line) so
        // a short answer is never mistaken for a complete one.
        for skip in &failures {
            eprintln!(
                "{}",
                json!({
                    "schema_version": 1,
                    "event": "research_skipped",
                    "url": skip.url,
                    "error_kind": skip.kind,
                    "message": skip.message,
                })
            );
        }

        let mut remaining_by_lang: HashMap<String, usize> = HashMap::new();
        if filters.is_multilang() {
            for item in &fetched {
                if let Some(lang) = &item.lang {
                    *remaining_by_lang.entry(lang.clone()).or_insert(0) += 1;
                }
            }
        }

        let mut seen_digests = HashSet::with_capacity(fetched.len());
        let mut seen_text_fingerprints = HashSet::with_capacity(fetched.len());
        let mut seen_body_tokens: Vec<Vec<u64>> = Vec::with_capacity(fetched.len());
        let mut conflict_sources: Vec<(String, Option<String>, String)> =
            Vec::with_capacity(fetched.len());
        let mut emitted = 0usize;
        let mut total_emitted_chars = 0usize;
        let mut stdout = std::io::stdout().lock();
        use std::io::Write as _;
        for item in fetched {
            let lang_count_before = item
                .lang
                .as_ref()
                .and_then(|l| remaining_by_lang.get(l).copied())
                .unwrap_or(1);
            let distinct_langs_remaining = remaining_by_lang.values().filter(|&&c| c > 0).count();
            if let Some(lang) = &item.lang {
                if let Some(c) = remaining_by_lang.get_mut(lang) {
                    *c = c.saturating_sub(1);
                }
            }
            if !seen_digests.insert(item.digest) {
                continue;
            }
            let fp_cap: usize = item.doc.blocks.iter().map(|b| b.text.len() + 1).sum();
            let mut text_fingerprint = String::with_capacity(fp_cap);
            for b in &item.doc.blocks {
                let t = b.text.trim();
                if !t.is_empty() {
                    if !text_fingerprint.is_empty() {
                        text_fingerprint.push('\n');
                    }
                    text_fingerprint.push_str(t);
                }
            }
            if !text_fingerprint.is_empty() && !seen_text_fingerprints.insert(text_fingerprint.clone()) {
                continue;
            }
            // Suppress near-duplicate mirror/syndicated bodies whose normalized token
            // overlap with an already-emitted higher-ranked document is >= 0.85.
            if !text_fingerprint.is_empty() {
                let body_tokens = text_token_hashes(&text_fingerprint, 256);
                if body_tokens.len() >= 24
                    && seen_body_tokens
                        .iter()
                        .any(|prev| token_hash_jaccard(prev, &body_tokens) >= 0.85)
                {
                    continue;
                }
                if body_tokens.len() >= 24 {
                    seen_body_tokens.push(body_tokens);
                }
            }
            match args.format {
                ResearchFormat::Jsonl => {
                    let mut payload = item.doc.to_jsonl()?;
                    if let Some(lang) = item.lang.as_deref() {
                        payload = crate::research_filters::annotate_jsonl_lang(&payload, lang)?;
                    }
                    emitted += 1;
                    if !text_fingerprint.is_empty() {
                        conflict_sources.push((
                            item.doc.source_url.clone(),
                            item.doc.title.clone(),
                            text_fingerprint,
                        ));
                    }
                    if let Err(err) = write!(stdout, "{payload}") {
                        if err.kind() == std::io::ErrorKind::BrokenPipe {
                            break;
                        }
                        return Err(format!("writing stdout: {err}"));
                    }
                }
                ResearchFormat::Md => {
                    let Some(per_source_cap) = crate::research_filters::balanced_per_source_cap(
                        args.max_chars_per_url,
                        args.max_chars,
                        total_emitted_chars,
                        lang_count_before,
                        distinct_langs_remaining,
                    ) else {
                        break;
                    };
                    let mut rendered = item.doc.to_compact_markdown_capped(per_source_cap);
                    super::citations::ensure_markdown_references(&mut rendered, &item.doc);
                    if let Some(lang) = item.lang.as_deref() {
                        rendered = crate::research_filters::annotate_markdown_lang(&rendered, lang);
                    }
                    emitted += 1;
                    total_emitted_chars += rendered.chars().count();
                    if !text_fingerprint.is_empty() {
                        conflict_sources.push((
                            item.doc.source_url.clone(),
                            item.doc.title.clone(),
                            text_fingerprint,
                        ));
                    }
                    if let Err(err) = writeln!(stdout, "{rendered}") {
                        if err.kind() == std::io::ErrorKind::BrokenPipe {
                            break;
                        }
                        return Err(format!("writing stdout: {err}"));
                    }
                }
            }
        }
        let conflict_inputs: Vec<ConflictSourceInput<'_>> = conflict_sources
            .iter()
            .map(|(url, title, text)| ConflictSourceInput {
                url: url.as_str(),
                title: title.as_deref(),
                text: text.as_str(),
            })
            .collect();
        let detected_conflicts =
            detect_numeric_conflicts(&conflict_inputs, &ConflictDetectorConfig::default());
        if args.format == ResearchFormat::Md && emitted > 0 {
            if let Some(conflict_md) = format_conflicts_markdown(&detected_conflicts) {
                let within_cap = args
                    .max_chars
                    .map(|cap| total_emitted_chars + 160 < cap)
                    .unwrap_or(true);
                if within_cap {
                    let _ = write!(stdout, "\n{conflict_md}");
                    total_emitted_chars += conflict_md.chars().count();
                }
            }
        }
        if args.format == ResearchFormat::Md && emitted > 0 && !search_hits.is_empty() {
            let mut extra_seen = HashSet::new();
            let extra_hits: Vec<&SearchHit> = search_hits
                .iter()
                .filter(|h| {
                    let canon = canonicalize_url(&h.url);
                    !fetched_url_set.contains(&canon)
                        && filters.check_site(&h.url).is_ok()
                        && extra_seen.insert(canon)
                })
                .take(5)
                .collect();
            if !extra_hits.is_empty() {
                let within_cap = args
                    .max_chars
                    .map(|cap| total_emitted_chars + 120 < cap)
                    .unwrap_or(true);
                if within_cap {
                    let _ = writeln!(stdout, "## More search hits (not fetched)");
                    for hit in extra_hits {
                        let title = hit.title.trim();
                        let label = if title.is_empty() {
                            hit.url.as_str()
                        } else {
                            title
                        };
                        if writeln!(stdout, "- [{label}]({})", hit.url).is_err() {
                            break;
                        }
                    }
                }
            }
        }
        stages_ms.total_ms = total_started.elapsed().as_millis() as u64;
        let mut summary = build_research_summary(
            &search_meta,
            total_urls,
            emitted,
            failures.len(),
            primary_hops_followed,
            &stages_ms,
        );
        summary["adaptive_stopping"] = json!({
            "docs_observed": adaptive_stopper.docs_observed(),
            "coverage": (adaptive_stopper.coverage() * 1000.0).round() / 1000.0,
            "saturation": (adaptive_stopper.saturation() * 1000.0).round() / 1000.0,
            "stopped_early": adaptive_stopper.should_stop(),
            "gap_items": adaptive_stopper.gap_items(),
        });
        if !detected_conflicts.is_empty() {
            summary["conflicts_count"] = json!(detected_conflicts.len());
            if args.format == ResearchFormat::Jsonl {
                summary["conflicts"] = conflicts_to_json(&detected_conflicts);
            }
        }
        if args.expand {
            summary["expanded_queries"] = json!(expanded_queries
                .iter()
                .map(crate::research::query_expand::ExpandedQuery::to_json)
                .collect::<Vec<_>>());
            if let Some(counts) = expanded_angle_counts {
                summary["expanded_angle_hits"] = counts;
            }
        }
        eprintln!("{summary}");
        if failures.iter().any(|f| f.kind == "warc_write_failed") {
            return Err("the WARC archive is incomplete; see the research_skipped lines".into());
        }
        if emitted == 0 {
            let message = format!(
                "no page yielded citable text ({} skipped; see the research_skipped lines)",
                failures.len()
            );
            if !failures.is_empty()
                && failures.iter().all(|f| {
                    matches!(
                        f.kind.as_str(),
                        "blocked" | "blocked_by_policy" | "source_refused"
                    )
                })
            {
                return Err(json!({
                    "schema_version": 1,
                    "error": {
                        "kind": "blocked_by_policy",
                        "message": message,
                        "hint": "Every search result URL was blocked by network policy (RUSTSCRAPLING_PUBLIC_ONLY or destination guard)",
                    }
                })
                .to_string());
            }
            if !failures.is_empty()
                && failures
                    .iter()
                    .all(|f| matches!(f.kind.as_str(), "login_wall" | "login_required"))
            {
                return Err(json!({
                    "schema_version": 1,
                    "error": {
                        "kind": "login_wall",
                        "message": message,
                        "hint": "Every search result was truncated by a login wall; authenticate with `rustscrapling auth add <domain>` or broaden the search query",
                    }
                })
                .to_string());
            }
            return Err(message);
        }
        Ok(())
    })
}
