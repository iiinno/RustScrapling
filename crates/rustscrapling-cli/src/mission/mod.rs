//! Persistent Research Mission & Evidence Graph (`rscr mission`).
//!
//! Combines `imozuru` (verbatim primary-source capture, SHA-256 + 64-bit SimHash
//! dedup, append-only `queries.jsonl` & `fetch-log.jsonl`, auto-generated `map.md`,
//! and evidence-coverage saturation metrics) with `grove-insight` (hypothesis-splitting
//! question tree tracking Direct/Adjacent/Remote/Falsify/Framework branches).

pub mod diff;
pub mod graph;
pub mod store;
#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use rustscrapling_extract::sha256_digest;
use serde_json::json;

use self::diff::{build_snapshot_entry, compute_diff, resolve_since_ms, MissionDiffReport};
use self::graph::{
    compute_saturation, compute_simhash, extract_domain, extract_signals, normalize_lead_url,
    score_primary_source, SaturationReport, SimHashIndex, SIMHASH_NEAR_DUP_THRESHOLD,
};
use self::store::{
    append_fetch_log, append_query_log, append_snapshot_log, format_unix_ms_iso,
    init_mission_files, load_state, now_unix_ms, read_snapshots_log, resolve_mission_dir, round3,
    save_state, validate_slug, write_map_md, write_verbatim_source, CitationEdge, DedupKind,
    MissionState, NodeKind, QuestionNode, SourceRecord,
};

#[derive(Args, Debug, Clone)]
pub struct MissionArgs {
    #[command(subcommand)]
    pub action: MissionAction,
}

#[derive(Subcommand, Debug, Clone)]
pub enum MissionAction {
    /// Initialize a persistent research mission directory, logs, and map.md.
    Init {
        /// Unique mission slug (ASCII letters, digits, '-', '_').
        slug: String,
        /// Primary research question anchoring this mission.
        #[arg(long)]
        question: String,
        /// Optional root directory for missions (defaults to ~/.rustscrapling/missions).
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Add a grove-insight hypothesis-splitting node to the mission question tree.
    NodeAdd {
        /// Mission slug.
        slug: String,
        /// Sub-question or hypothesis branch to investigate.
        #[arg(long)]
        question: String,
        /// Hypothesis branch kind: direct, adjacent, remote, falsify, or framework.
        #[arg(long, value_enum)]
        kind: NodeKind,
        /// Why this branch matters or what assumption it tests.
        #[arg(long)]
        why: Option<String>,
        /// Where primary evidence is likely located (venues, archives, repos).
        #[arg(long = "where")]
        where_to_look: Option<String>,
        /// Concrete entry point or seed query/URL for this branch.
        #[arg(long)]
        entry: Option<String>,
        /// Comma-separated search terms or domain vocabulary.
        #[arg(long)]
        terms: Option<String>,
        /// Expected evidence or falsification criteria.
        #[arg(long)]
        expect: Option<String>,
        /// Optional parent node ID (e.g. n1) for nested hypothesis splitting.
        #[arg(long)]
        parent: Option<String>,
        /// Optional root directory for missions.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Ingest a verbatim primary source with SHA-256 + SimHash dedup and citation graph extraction.
    Ingest {
        /// Mission slug.
        slug: String,
        /// Canonical URL of the source.
        #[arg(long)]
        url: String,
        /// Optional human-readable title (defaults to first heading or URL).
        #[arg(long)]
        title: Option<String>,
        /// Path to verbatim source content file (use '-' to read from stdin).
        #[arg(long)]
        content_file: Option<PathBuf>,
        /// Inline verbatim source content (alternative to --content-file).
        #[arg(long, conflicts_with = "content_file")]
        content: Option<String>,
        /// Optional question-tree node ID (e.g. n1) to attach this evidence to.
        #[arg(long)]
        node: Option<String>,
        /// Provenance note describing how this source was discovered (e.g. citation, search, direct).
        #[arg(long)]
        via: Option<String>,
        /// HTTP status code recorded in fetch-log.jsonl.
        #[arg(long, default_value_t = 200)]
        status: u16,
        /// Final resolved URL after redirects (defaults to --url).
        #[arg(long)]
        resolved_url: Option<String>,
        /// Optional root directory for missions.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Compute imozuru saturation metrics, node coverage, and high-priority unvisited citation leads.
    Status {
        /// Mission slug.
        slug: String,
        /// Emit structured JSON (`schema_version: 1`) instead of Markdown summary.
        #[arg(long)]
        json: bool,
        /// Optional root directory for missions.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Compute what changed across snapshots (new sources, hash changes, newly discovered leads).
    Diff {
        /// Mission slug.
        slug: String,
        /// Cutoff timestamp (YYYY-MM-DD, ISO-8601, Unix sec/ms) or snapshot index.
        #[arg(long)]
        since: Option<String>,
        /// Emit structured JSON (`schema_version: 1`) instead of Markdown summary.
        #[arg(long)]
        json: bool,
        /// Optional root directory for missions.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
}

pub fn run(args: MissionArgs) -> Result<(), String> {
    match args.action {
        MissionAction::Init {
            slug,
            question,
            dir,
        } => cmd_init(&slug, &question, dir.as_deref()),
        MissionAction::NodeAdd {
            slug,
            question,
            kind,
            why,
            where_to_look,
            entry,
            terms,
            expect,
            parent,
            dir,
        } => cmd_node_add(
            &slug,
            &question,
            kind,
            why,
            where_to_look,
            entry,
            terms,
            expect,
            parent,
            dir.as_deref(),
        ),
        MissionAction::Ingest {
            slug,
            url,
            title,
            content_file,
            content,
            node,
            via,
            status,
            resolved_url,
            dir,
        } => cmd_ingest(
            &slug,
            &url,
            title,
            content_file,
            content,
            node,
            via,
            status,
            resolved_url,
            dir.as_deref(),
        ),
        MissionAction::Status { slug, json, dir } => cmd_status(&slug, json, dir.as_deref()),
        MissionAction::Diff {
            slug,
            since,
            json,
            dir,
        } => cmd_diff(&slug, since.as_deref(), json, dir.as_deref()),
    }
}

fn cmd_init(slug: &str, question: &str, dir: Option<&std::path::Path>) -> Result<(), String> {
    let clean_slug = validate_slug(slug)?;
    let trimmed_q = question.trim();
    if trimmed_q.is_empty() {
        return Err("mission --question cannot be empty".to_string());
    }
    let mission_dir = resolve_mission_dir(&clean_slug, dir)?;
    if mission_dir.join("mission.json").exists() {
        return Err(format!(
            "mission '{clean_slug}' already exists at {}",
            mission_dir.display()
        ));
    }

    let now_ms = now_unix_ms();
    let state = MissionState::new(clean_slug.clone(), trimmed_q.to_string(), now_ms);
    init_mission_files(&mission_dir, &state)?;
    let map_md = render_map_md(&state);
    let map_path = write_map_md(&mission_dir, &map_md)?;
    append_snapshot_log(&mission_dir, &build_snapshot_entry(&state, "init", now_ms))?;

    let receipt = json!({
        "schema_version": 1,
        "action": "init",
        "slug": clean_slug,
        "question": trimmed_q,
        "mission_dir": mission_dir.display().to_string(),
        "map_md": map_path.display().to_string(),
        "created_at": format_unix_ms_iso(now_ms),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_node_add(
    slug: &str,
    question: &str,
    kind: NodeKind,
    why: Option<String>,
    where_to_look: Option<String>,
    entry: Option<String>,
    terms: Option<String>,
    expect: Option<String>,
    parent: Option<String>,
    dir: Option<&std::path::Path>,
) -> Result<(), String> {
    let mission_dir = resolve_mission_dir(slug, dir)?;
    let mut state = load_state(&mission_dir)?;
    let now_ms = now_unix_ms();

    let node = add_node_to_state(
        &mut state,
        question,
        kind,
        why,
        where_to_look,
        entry,
        terms,
        expect,
        parent,
        now_ms,
    )?;

    save_state(&mission_dir, &state)?;
    append_query_log(
        &mission_dir,
        now_ms,
        &format!("node_add:{}", node.kind.as_str()),
        &node.question,
        Some(&node.id),
    )?;
    write_map_md(&mission_dir, &render_map_md(&state))?;
    append_snapshot_log(
        &mission_dir,
        &build_snapshot_entry(&state, "node_add", now_ms),
    )?;

    let receipt = json!({
        "schema_version": 1,
        "action": "node_add",
        "slug": state.slug,
        "node": node.to_json(),
        "total_nodes": state.nodes.len(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn add_node_to_state(
    state: &mut MissionState,
    question: &str,
    kind: NodeKind,
    why: Option<String>,
    where_to_look: Option<String>,
    entry: Option<String>,
    terms: Option<String>,
    expect: Option<String>,
    parent: Option<String>,
    now_ms: u64,
) -> Result<QuestionNode, String> {
    let trimmed_q = question.trim();
    if trimmed_q.is_empty() {
        return Err("node --question cannot be empty".to_string());
    }
    if let Some(ref pid) = parent {
        if !state.nodes.iter().any(|n| n.id == *pid) {
            return Err(format!(
                "parent node '{pid}' not found in mission '{}'",
                state.slug
            ));
        }
    }

    let parsed_terms: Vec<String> = terms
        .map(|raw| {
            raw.split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect()
        })
        .unwrap_or_default();
    for t in &parsed_terms {
        state.terms.insert(t.clone());
    }

    let id = format!("n{}", state.next_node_seq);
    state.next_node_seq += 1;
    state.updated_at_ms = now_ms;

    let node = QuestionNode {
        id,
        parent_id: parent,
        question: trimmed_q.to_string(),
        kind,
        why,
        where_to_look,
        entry,
        terms: parsed_terms,
        expect,
        evidence_source_ids: Vec::new(),
        created_at_ms: now_ms,
    };
    state.nodes.push(node.clone());
    Ok(node)
}

#[allow(clippy::too_many_arguments)]
fn cmd_ingest(
    slug: &str,
    url: &str,
    title: Option<String>,
    content_file: Option<PathBuf>,
    content: Option<String>,
    node: Option<String>,
    via: Option<String>,
    status: u16,
    resolved_url: Option<String>,
    dir: Option<&std::path::Path>,
) -> Result<(), String> {
    let mission_dir = resolve_mission_dir(slug, dir)?;
    let mut state = load_state(&mission_dir)?;
    let raw_content = read_ingest_content(content_file, content)?;
    let now_ms = now_unix_ms();

    let simhash_index = SimHashIndex::from_sources(&state.sources);
    let record = ingest_into_state(
        &mut state,
        &mission_dir,
        &simhash_index,
        IngestInput {
            url,
            resolved_url: resolved_url.as_deref(),
            title: title.as_deref(),
            content: &raw_content,
            node_id: node.as_deref(),
            via: via.as_deref(),
            status,
            now_ms,
        },
    )?;

    save_state(&mission_dir, &state)?;
    append_fetch_log(&mission_dir, &record)?;
    write_map_md(&mission_dir, &render_map_md(&state))?;
    append_snapshot_log(
        &mission_dir,
        &build_snapshot_entry(&state, "ingest", now_ms),
    )?;

    let receipt = json!({
        "schema_version": 1,
        "action": "ingest",
        "slug": state.slug,
        "source": record.to_json(),
        "leads_extracted": record.extracted_leads.len(),
        "total_sources": state.sources.len(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&receipt).map_err(|e| e.to_string())?
    );
    Ok(())
}

pub struct IngestInput<'a> {
    pub url: &'a str,
    pub resolved_url: Option<&'a str>,
    pub title: Option<&'a str>,
    pub content: &'a str,
    pub node_id: Option<&'a str>,
    pub via: Option<&'a str>,
    pub status: u16,
    pub now_ms: u64,
}

/// Core ingestion pipeline (also used directly by unit tests and benchmarks).
pub fn ingest_into_state(
    state: &mut MissionState,
    mission_dir: &std::path::Path,
    simhash_index: &SimHashIndex,
    input: IngestInput<'_>,
) -> Result<SourceRecord, String> {
    let url_trimmed = input.url.trim();
    if url_trimmed.is_empty() {
        return Err("ingest --url cannot be empty".to_string());
    }
    if let Some(nid) = input.node_id {
        if !state.nodes.iter().any(|n| n.id == nid) {
            return Err(format!(
                "question-tree node '{nid}' not found in mission '{}'",
                state.slug
            ));
        }
    }

    let resolved = input
        .resolved_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(url_trimmed)
        .to_string();
    let domain = extract_domain(&resolved);
    let title = input
        .title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| infer_title(input.content, url_trimmed));

    let sha256 = sha256_digest(input.content.as_bytes());
    let simhash = compute_simhash(input.content);

    // 1. Exact SHA-256 duplicate check; 2. 64-bit SimHash near-duplicate check.
    let (dedup_kind, duplicate_of, hamming_distance) =
        if let Some(existing) = state.sources.iter().find(|s| s.sha256 == sha256) {
            (
                DedupKind::ExactDuplicate,
                Some(existing.id.clone()),
                Some(0),
            )
        } else if let Some((dup_id, dist)) =
            simhash_index.find_nearest(simhash, SIMHASH_NEAR_DUP_THRESHOLD)
        {
            (DedupKind::NearDuplicate, Some(dup_id), Some(dist))
        } else {
            (DedupKind::Unique, None, None)
        };

    // Always preserve verbatim primary content in `sources/<sha256>.txt`.
    let content_rel_path = write_verbatim_source(mission_dir, &sha256, input.content.as_bytes())?;

    let (primary_score, tier) = score_primary_source(&resolved, &title, input.content);
    let signals = extract_signals(&resolved, &title, input.content);

    let source_id = format!("s{}", state.next_source_seq);
    state.next_source_seq += 1;
    state.updated_at_ms = input.now_ms;

    for t in signals.terms {
        state.terms.insert(t);
    }
    for p in signals.people {
        state.people.insert(p);
    }
    for v in signals.venues {
        state.venues.insert(v);
    }

    let mut extracted_leads = Vec::with_capacity(signals.leads.len());
    for lead in signals.leads {
        let norm = normalize_lead_url(&lead.url);
        if norm.is_empty() {
            continue;
        }
        extracted_leads.push(norm.clone());
        state.edges.push(CitationEdge {
            from_source_id: source_id.clone(),
            target_url: norm,
            kind: lead.kind.to_string(),
            discovered_at_ms: input.now_ms,
        });
    }

    let mut node_ids = Vec::new();
    if let Some(nid) = input.node_id {
        node_ids.push(nid.to_string());
        if let Some(node) = state.nodes.iter_mut().find(|n| n.id == nid) {
            if !node.evidence_source_ids.contains(&source_id) {
                node.evidence_source_ids.push(source_id.clone());
            }
        }
    }

    let record = SourceRecord {
        id: source_id,
        url: url_trimmed.to_string(),
        resolved_url: resolved,
        domain,
        title,
        via: input.via.map(str::to_string),
        status: input.status,
        sha256,
        simhash,
        bytes: input.content.len(),
        content_rel_path,
        primary_score,
        source_tier: tier.as_str().to_string(),
        dedup_kind,
        duplicate_of,
        hamming_distance,
        node_ids,
        extracted_leads,
        ingested_at_ms: input.now_ms,
    };

    state.sources.push(record.clone());
    Ok(record)
}

fn cmd_status(slug: &str, as_json: bool, dir: Option<&std::path::Path>) -> Result<(), String> {
    let mission_dir = resolve_mission_dir(slug, dir)?;
    let state = load_state(&mission_dir)?;
    let report = compute_saturation(&state);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report.to_json()).map_err(|e| e.to_string())?
        );
    } else {
        print!("{}", render_status_md(&report));
    }
    Ok(())
}

fn cmd_diff(
    slug: &str,
    since: Option<&str>,
    as_json: bool,
    dir: Option<&std::path::Path>,
) -> Result<(), String> {
    let mission_dir = resolve_mission_dir(slug, dir)?;
    let state = load_state(&mission_dir)?;
    let snapshots = read_snapshots_log(&mission_dir)?;
    let since_ms = resolve_since_ms(since, &snapshots, &state)?;
    let report = compute_diff(&state, since_ms);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report.to_json()).map_err(|e| e.to_string())?
        );
    } else {
        print!("{}", render_diff_md(&report));
    }
    Ok(())
}

fn read_ingest_content(
    content_file: Option<PathBuf>,
    content: Option<String>,
) -> Result<String, String> {
    if let Some(inline) = content {
        return Ok(inline);
    }
    if let Some(path) = content_file {
        if path.as_os_str() == "-" {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("failed to read verbatim content from stdin: {e}"))?;
            return Ok(buf);
        }
        return fs::read_to_string(&path)
            .map_err(|e| format!("failed to read --content-file {}: {e}", path.display()));
    }
    Err("ingest requires --content-file <path|-> or --content <text>".to_string())
}

fn infer_title(content: &str, fallback_url: &str) -> String {
    for line in content.lines().take(20) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let t = rest.trim();
            if !t.is_empty() {
                return t.chars().take(120).collect();
            }
        }
    }
    fallback_url.to_string()
}

/// Renders `map.md`: question, terms, people, venues, hypothesis-splitting question tree,
/// verbatim primary sources table, and prioritized next citation leads.
pub fn render_map_md(state: &MissionState) -> String {
    let sat = compute_saturation(state);
    let mut out = String::with_capacity(2048);

    let _ = writeln!(out, "# Research Mission Map: {}", state.slug);
    let _ = writeln!(out);
    let _ = writeln!(out, "**Question:** {}", state.question);
    let _ = writeln!(
        out,
        "**Updated:** {} | **Saturation:** {:.1}% ({}) | **Sources:** {} ({} unique, {:.0}% primary)",
        format_unix_ms_iso(state.updated_at_ms),
        sat.saturation_score * 100.0,
        sat.stop_recommendation,
        sat.total_sources,
        sat.unique_sources,
        sat.primary_source_ratio * 100.0,
    );
    let _ = writeln!(out);

    let _ = writeln!(out, "## Key Signals");
    let _ = writeln!(out, "- **Terms:** {}", format_set_preview(&state.terms, 20));
    let _ = writeln!(
        out,
        "- **People:** {}",
        format_set_preview(&state.people, 15)
    );
    let _ = writeln!(
        out,
        "- **Venues:** {}",
        format_set_preview(&state.venues, 15)
    );
    let _ = writeln!(out);

    let _ = writeln!(out, "## Hypothesis-Splitting Question Tree (grove-insight)");
    if state.nodes.is_empty() {
        let _ = writeln!(
            out,
            "_No question-tree nodes added yet. Run `rscr mission node-add`._"
        );
    } else {
        let _ = writeln!(out, "| ID | Kind | Parent | Question | Evidence | Status |");
        let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- |");
        for (node, cov) in state.nodes.iter().zip(sat.nodes.iter()) {
            let parent = node.parent_id.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "| {} | {} | {} | {} | {} ({} primary) | {} |",
                node.id,
                node.kind.as_str(),
                parent,
                escape_md_cell(&node.question),
                cov.attached_sources,
                cov.primary_sources,
                cov.status,
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Verbatim Primary Sources (imozuru)");
    if state.sources.is_empty() {
        let _ = writeln!(out, "_No sources ingested yet. Run `rscr mission ingest`._");
    } else {
        let _ = writeln!(out, "| ID | Tier | Score | Dedup | Title | URL | File |");
        let _ = writeln!(out, "| --- | --- | --- | --- | --- | --- | --- |");
        for s in &state.sources {
            let _ = writeln!(
                out,
                "| {} | {} | {:.2} | {} | {} | {} | `{}` |",
                s.id,
                s.source_tier,
                s.primary_score,
                s.dedup_kind.as_str(),
                escape_md_cell(&s.title),
                s.url,
                s.content_rel_path,
            );
        }
    }
    let _ = writeln!(out);

    let _ = writeln!(out, "## Next Citation Leads (Unvisited High-Priority)");
    if sat.unvisited_high_priority_leads.is_empty() {
        let _ = writeln!(out, "_No unvisited citation leads discovered yet._");
    } else {
        let _ = writeln!(out, "| Priority | Kind | Cited By | Lead URL |");
        let _ = writeln!(out, "| --- | --- | --- | --- |");
        for lead in &sat.unvisited_high_priority_leads {
            let _ = writeln!(
                out,
                "| {:.2} | {} | {} ({}) | {} |",
                lead.priority_score,
                lead.kind,
                lead.cited_by_count,
                lead.cited_by.join(", "),
                lead.url,
            );
        }
    }

    out
}

fn render_status_md(report: &SaturationReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Mission Status: {}", report.slug);
    let _ = writeln!(out, "Question: {}", report.question);
    let _ = writeln!(
        out,
        "Saturation: {:.1}% — Recommendation: {}",
        report.saturation_score * 100.0,
        report.stop_recommendation
    );
    let _ = writeln!(
        out,
        "Sources: {} total ({} unique, {} exact dup, {} near dup) | Primary: {} ({:.1}%) | Domains: {}",
        report.total_sources,
        report.unique_sources,
        report.exact_duplicates,
        report.near_duplicates,
        report.primary_sources,
        report.primary_source_ratio * 100.0,
        report.unique_domains
    );
    let _ = writeln!(
        out,
        "Question Tree: {}/{} covered ({} saturated, {} uncovered)",
        report.covered_nodes, report.total_nodes, report.saturated_nodes, report.uncovered_nodes
    );
    if !report.stop_reasons.is_empty() {
        let _ = writeln!(out, "\nStop Criteria:");
        for r in &report.stop_reasons {
            let _ = writeln!(out, "- {r}");
        }
    }
    if !report.unvisited_high_priority_leads.is_empty() {
        let _ = writeln!(out, "\nTop Unvisited Leads:");
        for l in report.unvisited_high_priority_leads.iter().take(5) {
            let _ = writeln!(
                out,
                "- [{:.2}] ({}, cited by {}) {}",
                l.priority_score, l.kind, l.cited_by_count, l.url
            );
        }
    }
    out
}

fn render_diff_md(report: &MissionDiffReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Mission Diff: {} ({} -> {})",
        report.slug,
        format_unix_ms_iso(report.since_ms),
        format_unix_ms_iso(report.until_ms),
    );
    let _ = writeln!(
        out,
        "Delta: {:+} sources | {:+} covered nodes | {:+.3} primary ratio | {:+.3} saturation",
        report.saturation_delta.sources_delta,
        report.saturation_delta.covered_nodes_delta,
        round3(report.saturation_delta.primary_ratio_delta),
        round3(report.saturation_delta.saturation_score_delta),
    );
    if !report.new_sources.is_empty() {
        let _ = writeln!(out, "\nNew Sources ({}):", report.new_sources.len());
        for s in &report.new_sources {
            let _ = writeln!(out, "- [{}] {} ({})", s.id, s.title, s.url);
        }
    }
    if !report.changed_sources.is_empty() {
        let _ = writeln!(out, "\nChanged Sources ({}):", report.changed_sources.len());
        for c in &report.changed_sources {
            let _ = writeln!(
                out,
                "- {} ({} -> {}, hamming={})",
                c.url,
                &c.old_sha256[..12.min(c.old_sha256.len())],
                &c.new_sha256[..12.min(c.new_sha256.len())],
                c.hamming_distance
            );
        }
    }
    if !report.new_leads.is_empty() {
        let _ = writeln!(
            out,
            "\nNewly Discovered Leads ({}):",
            report.new_leads.len()
        );
        for l in report.new_leads.iter().take(10) {
            let _ = writeln!(out, "- ({}) {}", l.kind, l.url);
        }
    }
    out
}

fn format_set_preview(set: &std::collections::BTreeSet<String>, limit: usize) -> String {
    if set.is_empty() {
        return "_none_".to_string();
    }
    let items: Vec<&str> = set.iter().take(limit).map(String::as_str).collect();
    if set.len() > limit {
        format!("{} (+{} more)", items.join(", "), set.len() - limit)
    } else {
        items.join(", ")
    }
}

fn escape_md_cell(s: &str) -> String {
    s.replace('|', "\\|").replace('\n', " ")
}
