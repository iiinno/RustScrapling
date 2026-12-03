//! Persistent domain-level acquisition tier learning (§4.3).
//!
//! Tracks per-domain, per-tier attempt/success/failure counts, EWMA latency,
//! and browser-to-HTTP session handoff outcomes. Persists optionally to SQLite
//! and supports portable domain-only JSON export/import (strictly excluding URLs
//! and page bodies).

use crate::FetchTier;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LearnedExport {
    pub schema_version: u32,
    /// Domain-only tier statistics (never contains URLs, query strings, or page bodies).
    pub domains: BTreeMap<String, BTreeMap<FetchTier, TierStats>>,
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

/// SQLite-backed persistent store for domain tier statistics.
pub struct LearningStore {
    conn: Connection,
}

impl LearningStore {
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("creating learning DB dir: {e}"))?;
            }
        }
        let conn = Connection::open(path)
            .map_err(|e| format!("opening learning DB {}: {e}", path.display()))?;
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
            );",
        )
        .map_err(|e| format!("initializing tier_learning table: {e}"))?;
        Ok(Self { conn })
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
        Ok(LearnedExport {
            schema_version: 1,
            domains,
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
        Ok(count)
    }

    /// Load active `daemon_learning` rows from either this database (if it has
    /// the table) or the configured daemon SQLite sibling (#42).
    pub fn load_daemon_learning(&self) -> BTreeMap<String, DaemonLearnedEntry> {
        let mut entries = read_daemon_learning_from_conn(&self.conn);
        if let Some(daemon_db) = default_daemon_sqlite_path() {
            if daemon_db.is_file() {
                for (host, entry) in load_daemon_learning_from_sqlite(&daemon_db) {
                    entries.entry(host).or_insert(entry);
                }
            }
        }
        entries
    }

    pub fn export_json(&self) -> Result<String, String> {
        let data = self.load_all()?;
        let daemon_learning = self.load_daemon_learning();
        if daemon_learning.is_empty() {
            serde_json::to_string_pretty(&data)
                .map_err(|e| format!("serializing learning export: {e}"))
        } else {
            let merged = serde_json::json!({
                "schema_version": data.schema_version,
                "domains": data.domains,
                "daemon_learning": daemon_learning,
            });
            serde_json::to_string_pretty(&merged)
                .map_err(|e| format!("serializing learning export: {e}"))
        }
    }

    pub fn import_json(&self, raw: &str) -> Result<usize, String> {
        let parsed: LearnedExport =
            serde_json::from_str(raw).map_err(|e| format!("parsing learning export: {e}"))?;
        self.import_all(&parsed)
    }
}

/// One active host record read from the daemon's `daemon_learning` table (#42).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonLearnedEntry {
    pub tier: FetchTier,
    pub expires_unix_ms: u64,
    pub remaining_secs: u64,
}

fn default_daemon_sqlite_path() -> Option<std::path::PathBuf> {
    let state_file = std::env::var_os("RUSTSCRAPLING_DAEMON_STATE_FILE")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            let dir = if cfg!(windows) {
                std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
            } else {
                std::env::var_os("HOME").map(std::path::PathBuf::from)
            }?;
            Some(dir.join("rustscrapling").join("daemon.json"))
        })?;
    let mut name = state_file.file_name()?.to_os_string();
    name.push(".sqlite3");
    Some(state_file.with_file_name(name))
}

fn read_daemon_learning_from_conn(conn: &Connection) -> BTreeMap<String, DaemonLearnedEntry> {
    let mut out = BTreeMap::new();
    let Ok(mut stmt) =
        conn.prepare("SELECT host, tier, expires_ms FROM daemon_learning WHERE expires_ms > ?1")
    else {
        return out;
    };
    let now = now_unix_ms() as i64;
    let Ok(rows) = stmt.query_map(params![now], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    }) else {
        return out;
    };
    for (host, tier_s, expires_ms) in rows.flatten() {
        if let Some(tier) = str_to_tier(&tier_s) {
            if expires_ms > now {
                out.insert(
                    host,
                    DaemonLearnedEntry {
                        tier,
                        expires_unix_ms: expires_ms as u64,
                        remaining_secs: ((expires_ms - now) as u64) / 1000,
                    },
                );
            }
        }
    }
    out
}

/// Read active entries from a daemon SQLite database (`daemon.json.sqlite3`).
pub fn load_daemon_learning_from_sqlite(path: &Path) -> BTreeMap<String, DaemonLearnedEntry> {
    let flags =
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let Ok(conn) = Connection::open_with_flags(path, flags) else {
        return BTreeMap::new();
    };
    read_daemon_learning_from_conn(&conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_learning_store_persists_and_exports_domain_only() {
        let path = std::env::temp_dir().join("rustscrapling_neon_learning_test.db");
        let _ = std::fs::remove_file(&path);
        let store = LearningStore::open(&path).unwrap();
        let mut st = TierStats::default();
        st.record(true, 18, 1_764_720_000_000);
        st.record(true, 22, 1_764_720_001_000);
        st.record_handoff(true, 1_764_720_002_000);
        store.upsert("docs.rs", FetchTier::Http, &st).unwrap();

        let json = store.export_json().unwrap();
        assert!(json.contains("docs.rs"));
        assert!(!json.contains("https://"));

        let path2 = std::env::temp_dir().join("rustscrapling_neon_learning_test2.db");
        let _ = std::fs::remove_file(&path2);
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
    fn export_json_includes_active_daemon_learning_entries() {
        let path = std::env::temp_dir().join(format!(
            "rustscrapling_daemon_learning_stats_{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let store = LearningStore::open(&path).unwrap();
        let future_ms = (now_unix_ms() + 3_600_000) as i64;
        let past_ms = now_unix_ms().saturating_sub(60_000) as i64;
        store
            .conn
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS daemon_learning (
                    host TEXT PRIMARY KEY NOT NULL,
                    tier TEXT NOT NULL,
                    expires_ms INTEGER NOT NULL
                );",
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO daemon_learning(host, tier, expires_ms) VALUES (?1, ?2, ?3)",
                params!["techcrunch.com", "browser", future_ms],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO daemon_learning(host, tier, expires_ms) VALUES (?1, ?2, ?3)",
                params!["expired.example", "browser", past_ms],
            )
            .unwrap();

        let json = store.export_json().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["daemon_learning"]["techcrunch.com"]["tier"],
            "browser"
        );
        assert!(parsed["daemon_learning"].get("expired.example").is_none());

        let _ = std::fs::remove_file(&path);
    }
}
