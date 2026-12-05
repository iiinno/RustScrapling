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
