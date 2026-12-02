//! Adaptive relocation for RustScrapling: element fingerprints,
//! a bit-exact port of Python's difflib SequenceMatcher, similarity
//! scoring, `relocate` / `relocate_with_report` / `find_similar`,
//! audit logging, and SQLite storage compatible with Scrapling.

pub mod audit;
pub mod dict;
pub mod scoring;
pub mod seqmatch;
pub mod storage;

pub use audit::{append_audit_log, read_audit_log, RelocateAuditEntry};
pub use dict::{element_to_dict, ElementDict, SibTag};
pub use scoring::{
    calculate_similarity_score, find_similar, relocate, relocate_with_report, RelocateCandidate,
    RelocateDecision, RelocateReport, ScoreBreakdown,
};
pub use seqmatch::SequenceMatcher;
pub use storage::{base_url, SqliteStorage};
