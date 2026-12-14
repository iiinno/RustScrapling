//! Unit tests and 500-document micro-benchmarks for `rscr mission`.

use std::fs;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::diff::{compute_diff, parse_timestamp_ms, resolve_since_ms};
use super::graph::{
    compute_saturation, compute_simhash, extract_signals, hamming_distance, score_primary_source,
    SimHashIndex,
};
use super::store::{
    init_mission_files, load_state, save_state, validate_slug, DedupKind, MissionState, NodeKind,
};
use super::{
    add_node_to_state, ingest_into_state, render_map_md, run, IngestInput, MissionAction,
    MissionArgs,
};

fn scratch_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "rustscrapling-mission-{label}-{}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn slug_validation_accepts_clean_and_rejects_bad() {
    assert_eq!(validate_slug("kv-cache_2026").unwrap(), "kv-cache_2026");
    assert!(validate_slug("").is_err());
    assert!(validate_slug("../escape").is_err());
    assert!(validate_slug("has space").is_err());
    assert!(validate_slug(&"a".repeat(81)).is_err());
}

#[test]
fn simhash_detects_near_duplicates_and_distinguishes_unrelated_text() {
    let base = "Retrieval augmented generation with dense passage retrieval and hybrid BM25 \
                ranking improves factual grounding across long-horizon multi-hop evidence graphs \
                when primary sources are preserved verbatim with cryptographic provenance hashes \
                and citation leads are followed systematically until coverage saturation.";
    let slight_edit = "Retrieval augmented generation with dense passage retrieval and hybrid BM25 \
                       ranking improves factual grounding across long-horizon multi-hop evidence graphs \
                       when primary sources are preserved verbatim with cryptographic provenance hashes \
                       and citation leads are followed carefully until coverage saturation.";
    let unrelated =
        "Quantum chromodynamics lattice simulations at finite baryon chemical potential \
                     employ staggered fermions and hybrid Monte Carlo trajectories on GPU clusters \
                     to probe the chiral phase transition temperature in thermal equilibrium.";

    let h_base = compute_simhash(base);
    let h_edit = compute_simhash(slight_edit);
    let h_other = compute_simhash(unrelated);

    let dist_near = hamming_distance(h_base, h_edit);
    let dist_far = hamming_distance(h_base, h_other);
    assert!(
        dist_near <= 3,
        "expected near-duplicate hamming <= 3, got {dist_near}"
    );
    assert!(
        dist_far > 10,
        "expected unrelated text hamming > 10, got {dist_far}"
    );

    let mut idx = SimHashIndex::default();
    idx.insert("s1".to_string(), h_base);
    let found = idx.find_nearest(h_edit, 3);
    assert_eq!(found, Some(("s1".to_string(), dist_near)));
    assert_eq!(idx.find_nearest(h_other, 3), None);
}

#[test]
fn extract_signals_finds_doi_arxiv_rfc_urls_people_and_venues() {
    let content = "\
# Evidence Graph Architecture
Authors: Alice Tan, Bob Sato
Venue: NeurIPS 2025

We build on prior work (DOI: 10.1145/3589334.3645512) and arXiv:2401.12345v2,
as well as HTTP semantics defined in RFC 9110 and the reference implementation at
https://github.com/iiinno/RustScrapling.
";
    let signals = extract_signals(
        "https://arxiv.org/abs/2501.00001",
        "Evidence Graph Architecture",
        content,
    );
    let urls: Vec<&str> = signals.leads.iter().map(|l| l.url.as_str()).collect();
    assert!(urls.contains(&"https://doi.org/10.1145/3589334.3645512"));
    assert!(urls.contains(&"https://arxiv.org/abs/2401.12345v2"));
    assert!(urls.contains(&"https://www.rfc-editor.org/rfc/rfc9110"));
    assert!(urls.contains(&"https://github.com/iiinno/RustScrapling"));
    assert!(signals.people.iter().any(|p| p == "Alice Tan"));
    assert!(signals.people.iter().any(|p| p == "Bob Sato"));
    assert!(signals.venues.iter().any(|v| v == "NeurIPS 2025"));
}

#[test]
fn primary_source_scoring_ranks_academic_above_aggregator() {
    let academic_body = "# Paper Title\nAbstract: We measure throughput in Table 1.\n\
                         Methodology: benchmarked with DOI: 10.1000/xyz123.\nReferences: ...\n"
        .repeat(25);
    let (acad_score, _) = score_primary_source(
        "https://arxiv.org/abs/2502.09999",
        "Throughput Benchmark Paper",
        &academic_body,
    );
    let (agg_score, _) = score_primary_source(
        "https://news.ycombinator.com/item?id=12345",
        "Top 10 Summary of Throughput Benchmarks",
        "Short aggregator blurb.",
    );
    assert!(
        acad_score >= 0.85,
        "expected academic primary_score >= 0.85, got {acad_score}"
    );
    assert!(
        agg_score < 0.40,
        "expected aggregator primary_score < 0.40, got {agg_score}"
    );
}

#[test]
fn full_mission_lifecycle_init_nodes_ingest_saturation_and_diff() {
    let root = scratch_dir("lifecycle");
    let slug = "flash-attention-v3";

    // 1. Init via CLI runner
    run(MissionArgs {
        action: MissionAction::Init {
            slug: slug.to_string(),
            question: "How does FP8 block quantization affect FlashAttention-3 accuracy?"
                .to_string(),
            dir: Some(root.clone()),
        },
    })
    .expect("init succeeds");

    let mission_dir = root.join(slug);
    assert!(mission_dir.join("mission.json").exists());
    assert!(mission_dir.join("sources").is_dir());
    assert!(mission_dir.join("queries.jsonl").exists());
    assert!(mission_dir.join("fetch-log.jsonl").exists());
    assert!(mission_dir.join("map.md").exists());

    // 2. Add grove-insight hypothesis-splitting nodes (all 5 kinds)
    for (q, kind, parent) in [
        (
            "Direct kernel specification & benchmarks",
            NodeKind::Direct,
            None,
        ),
        (
            "Adjacent Hopper TMA warp specialization",
            NodeKind::Adjacent,
            Some("n1"),
        ),
        (
            "Remote numerical stability in scientific PDEs",
            NodeKind::Remote,
            None,
        ),
        (
            "Falsify: cases where FP8 degrades perplexity",
            NodeKind::Falsify,
            Some("n1"),
        ),
        (
            "Framework: error bound model for block scaling",
            NodeKind::Framework,
            None,
        ),
    ] {
        run(MissionArgs {
            action: MissionAction::NodeAdd {
                slug: slug.to_string(),
                question: q.to_string(),
                kind,
                why: Some("hypothesis split".to_string()),
                where_to_look: Some("arxiv, github".to_string()),
                entry: Some("arxiv.org".to_string()),
                terms: Some("fp8, flashattention, tma".to_string()),
                expect: Some("quantitative error table".to_string()),
                parent: parent.map(str::to_string),
                dir: Some(root.clone()),
            },
        })
        .expect("node-add succeeds");
    }

    let state_after_nodes = load_state(&mission_dir).expect("load state");
    assert_eq!(state_after_nodes.nodes.len(), 5);
    assert_eq!(state_after_nodes.nodes[1].parent_id.as_deref(), Some("n1"));

    // 3. Ingest verbatim primary sources via file and inline content
    let doc1_path = root.join("doc1.md");
    let doc1_verbatim = "# FlashAttention-3 Technical Report\nAuthors: Jay Shah, Tri Dao\n\
        Venue: NeurIPS 2024\n\nAbstract: Asynchronous warp-specialized kernel with FP8 block \
        quantization and incoherent processing. Methodology and Table 1 show 2.6x lower RMSE \
        than naive FP8. References: arXiv:2307.08691 and DOI: 10.48550/arXiv.2407.08608.\n"
        .repeat(6);
    fs::write(&doc1_path, &doc1_verbatim).expect("write doc1");

    run(MissionArgs {
        action: MissionAction::Ingest {
            slug: slug.to_string(),
            url: "https://arxiv.org/abs/2407.08608".to_string(),
            title: Some("FlashAttention-3 Report".to_string()),
            content_file: Some(doc1_path.clone()),
            content: None,
            node: Some("n1".to_string()),
            via: Some("seed-search".to_string()),
            status: 200,
            resolved_url: None,
            dir: Some(root.clone()),
        },
    })
    .expect("ingest doc1");

    // Ingest exact duplicate -> flagged as ExactDuplicate, verbatim file preserved
    run(MissionArgs {
        action: MissionAction::Ingest {
            slug: slug.to_string(),
            url: "https://mirror.example.org/fa3-copy".to_string(),
            title: Some("FA3 Mirror".to_string()),
            content_file: Some(doc1_path),
            content: None,
            node: Some("n1".to_string()),
            via: Some("mirror".to_string()),
            status: 200,
            resolved_url: None,
            dir: Some(root.clone()),
        },
    })
    .expect("ingest exact dup");

    let state = load_state(&mission_dir).expect("load state");
    assert_eq!(state.sources.len(), 2);
    assert_eq!(state.sources[0].dedup_kind, DedupKind::Unique);
    assert_eq!(state.sources[1].dedup_kind, DedupKind::ExactDuplicate);
    assert_eq!(state.sources[1].duplicate_of.as_deref(), Some("s1"));

    // Verify verbatim storage (byte-for-byte identical, never summarized)
    let stored_verbatim =
        fs::read_to_string(mission_dir.join(&state.sources[0].content_rel_path)).expect("read");
    assert_eq!(stored_verbatim, doc1_verbatim);

    // Verify map.md includes question, nodes, sources, and unvisited leads
    let map_md = fs::read_to_string(mission_dir.join("map.md")).expect("read map.md");
    assert!(map_md.contains("FlashAttention-3"));
    assert!(map_md.contains("https://arxiv.org/abs/2307.08691"));
    assert!(map_md.contains("falsify"));

    // Verify status & diff commands run cleanly in both JSON and Markdown modes
    run(MissionArgs {
        action: MissionAction::Status {
            slug: slug.to_string(),
            json: true,
            dir: Some(root.clone()),
        },
    })
    .expect("status json");
    run(MissionArgs {
        action: MissionAction::Diff {
            slug: slug.to_string(),
            since: Some("0".to_string()),
            json: true,
            dir: Some(root.clone()),
        },
    })
    .expect("diff json");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn saturation_transitions_from_continue_to_saturated() {
    let root = scratch_dir("saturation");
    let mission_dir = root.join("sat-test");
    let mut state = MissionState::new(
        "sat-test".to_string(),
        "Does WAL mode improve SQLite concurrent read latency?".to_string(),
        1_700_000_000_000,
    );
    init_mission_files(&mission_dir, &state).expect("init");

    add_node_to_state(
        &mut state,
        "Official WAL specification and reader concurrency",
        NodeKind::Direct,
        None,
        None,
        None,
        None,
        None,
        None,
        1_700_000_001_000,
    )
    .unwrap();
    add_node_to_state(
        &mut state,
        "Falsify: checkpoint starvation workloads",
        NodeKind::Falsify,
        None,
        None,
        None,
        None,
        None,
        None,
        1_700_000_002_000,
    )
    .unwrap();

    // Initially uncovered -> continue
    let initial = compute_saturation(&state);
    assert_eq!(initial.stop_recommendation, "continue");
    assert_eq!(initial.uncovered_nodes, 2);

    // Ingest 4 distinct primary sources across 4 independent domains covering both nodes.
    let mut idx = SimHashIndex::default();
    let docs = [
        (
            "https://sqlite.org/wal.html",
            "n1",
            "# Write-Ahead Logging Specification\nMethodology and benchmark of WAL concurrent readers and writers in SQLite. ".repeat(30),
        ),
        (
            "https://arxiv.org/abs/2402.11111",
            "n1",
            "# Embedded Database Concurrency Study\nAbstract: Table 1 evaluates WAL throughput across 64 cores. References: none. ".repeat(30),
        ),
        (
            "https://github.com/sqlite/sqlite/blob/master/src/wal.c",
            "n2",
            "# SQLite WAL Checkpoint Implementation\nSpecification of passive, full, restart, and truncate checkpoint starvation modes. ".repeat(30),
        ),
        (
            "https://dl.acm.org/doi/10.1145/3000001.3000002",
            "n2",
            "# Checkpoint Starvation Under Long Read Transactions\nDOI: 10.1145/3000001.3000002\nMethodology: Table 1 tail latency benchmarks. ".repeat(30),
        ),
    ];

    for (i, (url, node, body)) in docs.iter().enumerate() {
        let rec = ingest_into_state(
            &mut state,
            &mission_dir,
            &idx,
            IngestInput {
                url,
                resolved_url: None,
                title: None,
                content: body,
                node_id: Some(node),
                via: Some("citation"),
                status: 200,
                now_ms: 1_700_000_010_000 + (i as u64) * 1000,
            },
        )
        .unwrap();
        idx.insert(rec.id, rec.simhash);
    }

    let final_sat = compute_saturation(&state);
    assert_eq!(final_sat.uncovered_nodes, 0);
    assert_eq!(final_sat.saturated_nodes, 2);
    assert_eq!(final_sat.unique_domains, 4);
    assert_eq!(final_sat.stop_recommendation, "saturated");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn diff_detects_new_sources_hash_changes_and_new_leads() {
    let root = scratch_dir("diff");
    let mission_dir = root.join("diff-test");
    let t0 = 1_700_000_000_000u64;
    let t1 = 1_700_000_010_000u64;
    let t2 = 1_700_000_020_000u64;

    let mut state = MissionState::new(
        "diff-test".to_string(),
        "Track spec revisions".to_string(),
        t0,
    );
    init_mission_files(&mission_dir, &state).expect("init");
    let mut idx = SimHashIndex::default();

    let r1 = ingest_into_state(
        &mut state,
        &mission_dir,
        &idx,
        IngestInput {
            url: "https://spec.example.edu/v1",
            resolved_url: None,
            title: Some("Spec v1"),
            content: "Original specification text referencing arXiv:2301.00001 and RFC 9110.",
            node_id: None,
            via: Some("direct"),
            status: 200,
            now_ms: t0 + 1000,
        },
    )
    .unwrap();
    idx.insert(r1.id, r1.simhash);

    // At t2: re-ingest same URL with updated content (hash change!) + brand-new source with new lead.
    let r2 = ingest_into_state(
        &mut state,
        &mission_dir,
        &idx,
        IngestInput {
            url: "https://spec.example.edu/v1",
            resolved_url: None,
            title: Some("Spec v1 (revised)"),
            content: "Revised specification text with completely new security section referencing DOI: 10.1000/new2026.",
            node_id: None,
            via: Some("refresh"),
            status: 200,
            now_ms: t2,
        },
    )
    .unwrap();
    idx.insert(r2.id, r2.simhash);

    ingest_into_state(
        &mut state,
        &mission_dir,
        &idx,
        IngestInput {
            url: "https://arxiv.org/abs/2601.55555",
            resolved_url: None,
            title: Some("New Paper"),
            content: "Brand new primary paper citing https://github.com/example/kernel-bench.",
            node_id: None,
            via: Some("citation"),
            status: 200,
            now_ms: t2 + 1000,
        },
    )
    .unwrap();

    let diff = compute_diff(&state, t1);
    assert_eq!(diff.new_sources.len(), 1);
    assert_eq!(diff.new_sources[0].url, "https://arxiv.org/abs/2601.55555");
    assert_eq!(diff.changed_sources.len(), 1);
    assert_eq!(diff.changed_sources[0].url, "https://spec.example.edu/v1");
    assert_ne!(
        diff.changed_sources[0].old_sha256,
        diff.changed_sources[0].new_sha256
    );
    assert!(diff
        .new_leads
        .iter()
        .any(|l| l.url == "https://doi.org/10.1000/new2026"));
    assert!(diff
        .new_leads
        .iter()
        .any(|l| l.url == "https://github.com/example/kernel-bench"));

    // Verify timestamp parsing & snapshot resolution
    assert_eq!(parse_timestamp_ms("2026-01-01"), Some(1_767_225_600_000));
    assert_eq!(
        parse_timestamp_ms("2026-01-01T00:00:10Z"),
        Some(1_767_225_610_000)
    );
    assert_eq!(parse_timestamp_ms("1700000010"), Some(1_700_000_010_000));
    let resolved = resolve_since_ms(Some("1700000010000"), &[], &state).unwrap();
    assert_eq!(resolved, 1_700_000_010_000);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bench_mission_500_docs_pipeline() {
    let root = scratch_dir("bench500");
    let mission_dir = root.join("bench-500");
    let t0 = 1_700_000_000_000u64;
    let mut state = MissionState::new(
        "bench-500".to_string(),
        "Large-scale 500-document evidence graph benchmark".to_string(),
        t0,
    );
    init_mission_files(&mission_dir, &state).expect("init");

    for i in 0..5 {
        let kind = match i {
            0 => NodeKind::Direct,
            1 => NodeKind::Adjacent,
            2 => NodeKind::Remote,
            3 => NodeKind::Falsify,
            _ => NodeKind::Framework,
        };
        add_node_to_state(
            &mut state,
            &format!("Hypothesis branch {i}"),
            kind,
            None,
            None,
            None,
            Some("benchmark, graph, simhash".to_string()),
            None,
            None,
            t0 + i as u64,
        )
        .unwrap();
    }

    let domains = [
        "arxiv.org",
        "dl.acm.org",
        "github.com",
        "rfc-editor.org",
        "nist.gov",
        "mit.edu",
        "nature.com",
        "ieee.org",
    ];

    let mut idx = SimHashIndex::default();
    let t_ingest = Instant::now();
    for i in 0..500usize {
        let dom = domains[i % domains.len()];
        let node_id = format!("n{}", (i % 5) + 1);
        let url = format!("https://{dom}/paper/{i}");
        // Every 25th doc is an exact duplicate of doc 0; every 10th (non-25th) is a near-dup of i-1.
        let body = if i > 0 && i % 25 == 0 {
            make_bench_doc(0)
        } else if i > 1 && i % 10 == 0 {
            format!("{} Minor appendix note.", make_bench_doc(i - 1))
        } else {
            make_bench_doc(i)
        };
        let rec = ingest_into_state(
            &mut state,
            &mission_dir,
            &idx,
            IngestInput {
                url: &url,
                resolved_url: None,
                title: Some(&format!("Primary Document #{i}")),
                content: &body,
                node_id: Some(&node_id),
                via: Some("bench"),
                status: 200,
                now_ms: t0 + 1000 + (i as u64) * 100,
            },
        )
        .unwrap();
        if rec.dedup_kind != DedupKind::ExactDuplicate {
            idx.insert(rec.id, rec.simhash);
        }
    }
    let ingest_ms = t_ingest.elapsed().as_secs_f64() * 1000.0;

    let t_save = Instant::now();
    save_state(&mission_dir, &state).expect("save 500-doc state");
    let save_ms = t_save.elapsed().as_secs_f64() * 1000.0;

    let t_sat = Instant::now();
    let sat = compute_saturation(&state);
    let sat_ms = t_sat.elapsed().as_secs_f64() * 1000.0;

    let t_map = Instant::now();
    let map_md = render_map_md(&state);
    let map_ms = t_map.elapsed().as_secs_f64() * 1000.0;

    let t_diff = Instant::now();
    let diff = compute_diff(&state, t0 + 1000 + 250 * 100);
    let diff_ms = t_diff.elapsed().as_secs_f64() * 1000.0;

    eprintln!(
        "[MISSION_BENCH_500] ingest_500_docs={ingest_ms:.2}ms save_json={save_ms:.2}ms \
         saturation_graph={sat_ms:.2}ms render_map_md={map_ms:.2}ms diff_250={diff_ms:.2}ms \
         total_sources={} unique={} exact_dup={} near_dup={} leads={} map_bytes={}",
        sat.total_sources,
        sat.unique_sources,
        sat.exact_duplicates,
        sat.near_duplicates,
        sat.total_leads,
        map_md.len(),
    );

    assert_eq!(sat.total_sources, 500);
    assert!(sat.exact_duplicates >= 19);
    assert!(sat.near_duplicates >= 20);
    assert!(sat.total_leads >= 50);
    assert_eq!(diff.new_sources.len(), 250);
    assert!(map_md.contains("# Research Mission Map: bench-500"));

    let _ = fs::remove_dir_all(&root);
}

fn make_bench_doc(i: usize) -> String {
    let cite_a = 2401 + (i % 12);
    let cite_b = 10000 + (i % 40);
    let rfc = 9100 + (i % 20);
    format!(
        "# Study {i}: High-Throughput Evidence Graph Indexing Variant {i}\n\
         Authors: Researcher {i}A, Collaborator {i}B\n\
         Venue: SystemsConf {}\n\n\
         Abstract: We evaluate partition-tolerant storage engine variant {i} using \
         deterministic content addressing, 64-bit locality-sensitive hashing, and \
         incremental saturation tracking across {i} independent shards. \
         Methodology: Table 1 compares throughput at concurrency factor {} with \
         primary provenance checks against DOI: 10.1145/3600000.{cite_b}, \
         arXiv:{cite_a}.{cite_b}, RFC {rfc}, and https://example.org/spec/{}.\n",
        2020 + (i % 7),
        (i % 64) + 1,
        i % 35
    )
}
