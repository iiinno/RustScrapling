//! Binary-bundled research Skills with progressive disclosure and safe local install/diff (#387).
//!
//! All bundled Markdown skills are embedded at compile time via `include_str!` and
//! version-locked to `CARGO_PKG_VERSION`. Users can inspect skills on demand via
//! `rscr skills list` / `rscr skills get [name] [--compact]`, export editable local
//! copies via `rscr skills install` (never silently overwriting local edits), and
//! inspect divergence against the binary-bundled version via `rscr skills diff`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::cli_args::SkillsAction;

pub const DEFAULT_SKILL_NAME: &str = "core";
pub const BUNDLED_VERSION: &str = env!("CARGO_PKG_VERSION");

const CORE_FULL_TEMPLATE: &str = include_str!("../assets/skills/core.md");
const CORE_COMPACT_TEMPLATE: &str = include_str!("../assets/skills/core.compact.md");
const RESEARCH_TEMPLATE: &str = include_str!("../assets/skills/research.md");
const MEMORY_TEMPLATE: &str = include_str!("../assets/skills/memory.md");
const SOURCES_TEMPLATE: &str = include_str!("../assets/skills/sources.md");

#[derive(Debug, Clone, Copy)]
pub struct BundledSkillSpec {
    pub name: &'static str,
    pub summary: &'static str,
    full_template: &'static str,
    compact_template: Option<&'static str>,
}

pub const BUNDLED_SKILLS: &[BundledSkillSpec] = &[
    BundledSkillSpec {
        name: "core",
        summary: "Default entrypoint: route selection, failure classification & recovery, compact flags",
        full_template: CORE_FULL_TEMPLATE,
        compact_template: Some(CORE_COMPACT_TEMPLATE),
    },
    BundledSkillSpec {
        name: "research",
        summary: "Autonomous multi-step research loop, query refinement, stages_ms/doctor --bench, citations",
        full_template: RESEARCH_TEMPLATE,
        compact_template: None,
    },
    BundledSkillSpec {
        name: "memory",
        summary: "Local Research Brain, Semantic Web-Git Ledger accumulation, deduplication & recall",
        full_template: MEMORY_TEMPLATE,
        compact_template: None,
    },
    BundledSkillSpec {
        name: "sources",
        summary: "X/Yahoo Realtime, Reddit, official/media source playbooks & honest failure handling",
        full_template: SOURCES_TEMPLATE,
        compact_template: None,
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillListEntry {
    pub name: &'static str,
    pub summary: &'static str,
    pub bytes: usize,
    pub compact_bytes: Option<usize>,
    pub version: &'static str,
    pub sha256: String,
    pub short_sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallStatus {
    Installed,
    Unchanged,
    SkippedModified,
}

impl InstallStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Unchanged => "unchanged",
            Self::SkippedModified => "skipped_modified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallItemResult {
    pub name: &'static str,
    pub path: PathBuf,
    pub status: InstallStatus,
    pub overwritten: bool,
    pub bytes: usize,
    pub bundled_sha256: String,
    pub local_sha256: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffStatus {
    Missing,
    Identical,
    Modified,
}

impl DiffStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Identical => "identical",
            Self::Modified => "modified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffItemResult {
    pub name: &'static str,
    pub path: PathBuf,
    pub status: DiffStatus,
    pub bundled_sha256: String,
    pub local_sha256: Option<String>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub unified_diff: Option<String>,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn short_hash(hex: &str) -> String {
    hex.chars().take(12).collect()
}

fn render_template(template: &str) -> String {
    let mut rendered = template.replace("{{VERSION}}", BUNDLED_VERSION);
    if !rendered.ends_with('\n') {
        rendered.push('\n');
    }
    rendered
}

fn strip_frontmatter(md: &str) -> &str {
    let Some(rest) = md.strip_prefix("---\n") else {
        return md;
    };
    let Some(end) = rest.find("\n---\n") else {
        return md;
    };
    rest[end + 5..].trim_start_matches('\n')
}

pub fn find_skill(name: &str) -> Result<&'static BundledSkillSpec, String> {
    let needle = name.trim().to_ascii_lowercase();
    BUNDLED_SKILLS
        .iter()
        .find(|s| s.name == needle)
        .ok_or_else(|| {
            let names: Vec<&str> = BUNDLED_SKILLS.iter().map(|s| s.name).collect();
            format!(
                "unknown bundled skill '{}'. Available skills: {}",
                name,
                names.join(", ")
            )
        })
}

fn select_skills(name: Option<&str>) -> Result<Vec<&'static BundledSkillSpec>, String> {
    match name {
        Some(n) => Ok(vec![find_skill(n)?]),
        None => Ok(BUNDLED_SKILLS.iter().collect()),
    }
}

/// Render a bundled skill by name (defaults to `core` when `name` is `None`).
///
/// The returned string ends with a single trailing newline (`\n`) so stdout output
/// and installed `SKILL.md` files match byte-for-byte.
pub fn render_skill(name: Option<&str>, compact: bool) -> Result<String, String> {
    let spec = find_skill(name.unwrap_or(DEFAULT_SKILL_NAME))?;
    if compact {
        if let Some(compact_tpl) = spec.compact_template {
            return Ok(render_template(compact_tpl));
        }
        let full = render_template(spec.full_template);
        return Ok(strip_frontmatter(&full).to_owned());
    }
    Ok(render_template(spec.full_template))
}

/// Return metadata for all bundled skills.
pub fn list_skills() -> Vec<SkillListEntry> {
    BUNDLED_SKILLS
        .iter()
        .map(|spec| {
            let content = render_template(spec.full_template);
            let hash = sha256_hex(content.as_bytes());
            let compact_bytes = spec.compact_template.map(|tpl| render_template(tpl).len());
            SkillListEntry {
                name: spec.name,
                summary: spec.summary,
                bytes: content.len(),
                compact_bytes,
                version: BUNDLED_VERSION,
                short_sha256: short_hash(&hash),
                sha256: hash,
            }
        })
        .collect()
}

/// Total byte size of all raw `include_str!`-embedded skill assets.
pub fn total_embedded_asset_bytes() -> usize {
    BUNDLED_SKILLS
        .iter()
        .map(|s| s.full_template.len() + s.compact_template.map_or(0, str::len))
        .sum()
}

/// Resolve the default local skills directory (`~/.config/rscr/skills` on Unix,
/// overridable via `RUSTSCRAPLING_SKILLS_DIR` or `XDG_CONFIG_HOME`).
pub fn default_skills_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("RUSTSCRAPLING_SKILLS_DIR").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let home = || {
        std::env::var_os("HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .filter(|p| !p.is_empty())
                    .map(|p| PathBuf::from(p).join(".config"))
            })
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| home().map(|h| h.join(".config")))
    };
    base.map(|b| b.join("rscr").join("skills")).ok_or_else(|| {
        "could not determine default skills directory (HOME not set); pass --dir <path>".to_owned()
    })
}

pub fn skill_file_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name).join("SKILL.md")
}

/// Install one or all bundled skills into `dir` as `<dir>/<name>/SKILL.md`.
///
/// Existing files whose contents differ from the bundled version are never
/// overwritten unless `force` is `true`.
pub fn install_skills(
    dir: &Path,
    name: Option<&str>,
    force: bool,
) -> Result<Vec<InstallItemResult>, String> {
    let specs = select_skills(name)?;
    let mut results = Vec::with_capacity(specs.len());

    for spec in specs {
        let bundled = render_template(spec.full_template);
        let bundled_sha256 = sha256_hex(bundled.as_bytes());
        let target = skill_file_path(dir, spec.name);

        if target.exists() {
            let local_bytes = std::fs::read(&target)
                .map_err(|e| format!("reading existing {}: {e}", target.display()))?;
            let local_sha256 = sha256_hex(&local_bytes);
            if local_bytes == bundled.as_bytes() {
                results.push(InstallItemResult {
                    name: spec.name,
                    path: target,
                    status: InstallStatus::Unchanged,
                    overwritten: false,
                    bytes: bundled.len(),
                    bundled_sha256,
                    local_sha256: Some(local_sha256),
                });
                continue;
            }
            if !force {
                results.push(InstallItemResult {
                    name: spec.name,
                    path: target,
                    status: InstallStatus::SkippedModified,
                    overwritten: false,
                    bytes: bundled.len(),
                    bundled_sha256,
                    local_sha256: Some(local_sha256),
                });
                continue;
            }
            std::fs::write(&target, bundled.as_bytes())
                .map_err(|e| format!("overwriting {}: {e}", target.display()))?;
            results.push(InstallItemResult {
                name: spec.name,
                path: target,
                status: InstallStatus::Installed,
                overwritten: true,
                bytes: bundled.len(),
                bundled_sha256,
                local_sha256: Some(local_sha256),
            });
            continue;
        }

        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("creating directory {}: {e}", parent.display()))?;
        }
        std::fs::write(&target, bundled.as_bytes())
            .map_err(|e| format!("writing {}: {e}", target.display()))?;
        results.push(InstallItemResult {
            name: spec.name,
            path: target,
            status: InstallStatus::Installed,
            overwritten: false,
            bytes: bundled.len(),
            bundled_sha256,
            local_sha256: None,
        });
    }

    Ok(results)
}

/// Compare installed local skills under `dir` against the binary-bundled versions.
pub fn diff_skills(dir: &Path, name: Option<&str>) -> Result<Vec<DiffItemResult>, String> {
    let specs = select_skills(name)?;
    let mut results = Vec::with_capacity(specs.len());

    for spec in specs {
        let bundled = render_template(spec.full_template);
        let bundled_sha256 = sha256_hex(bundled.as_bytes());
        let target = skill_file_path(dir, spec.name);

        if !target.exists() {
            results.push(DiffItemResult {
                name: spec.name,
                path: target,
                status: DiffStatus::Missing,
                bundled_sha256,
                local_sha256: None,
                added_lines: 0,
                removed_lines: 0,
                unified_diff: None,
            });
            continue;
        }

        let local = std::fs::read_to_string(&target)
            .map_err(|e| format!("reading {}: {e}", target.display()))?;
        let local_sha256 = sha256_hex(local.as_bytes());

        if local == bundled {
            results.push(DiffItemResult {
                name: spec.name,
                path: target,
                status: DiffStatus::Identical,
                bundled_sha256,
                local_sha256: Some(local_sha256),
                added_lines: 0,
                removed_lines: 0,
                unified_diff: None,
            });
            continue;
        }

        let old_label = format!("bundled/{}/SKILL.md", spec.name);
        let new_label = target.display().to_string();
        let (diff_text, added_lines, removed_lines) =
            build_unified_diff(&old_label, &new_label, &bundled, &local, 3);
        results.push(DiffItemResult {
            name: spec.name,
            path: target,
            status: DiffStatus::Modified,
            bundled_sha256,
            local_sha256: Some(local_sha256),
            added_lines,
            removed_lines,
            unified_diff: Some(diff_text),
        });
    }

    Ok(results)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

fn lcs_diff_ops<'a>(old_lines: &[&'a str], new_lines: &[&'a str]) -> Vec<DiffOp<'a>> {
    let n = old_lines.len();
    let m = new_lines.len();
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old_lines[i] == new_lines[j] {
            ops.push(DiffOp::Equal(old_lines[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(DiffOp::Remove(old_lines[i]));
            i += 1;
        } else {
            ops.push(DiffOp::Add(new_lines[j]));
            j += 1;
        }
    }
    while i < n {
        ops.push(DiffOp::Remove(old_lines[i]));
        i += 1;
    }
    while j < m {
        ops.push(DiffOp::Add(new_lines[j]));
        j += 1;
    }
    ops
}

fn build_unified_diff(
    old_label: &str,
    new_label: &str,
    old_text: &str,
    new_text: &str,
    context: usize,
) -> (String, usize, usize) {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    let ops = lcs_diff_ops(&old_lines, &new_lines);

    let mut added = 0usize;
    let mut removed = 0usize;
    for op in &ops {
        match op {
            DiffOp::Add(_) => added += 1,
            DiffOp::Remove(_) => removed += 1,
            DiffOp::Equal(_) => {}
        }
    }

    let changed_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, DiffOp::Equal(_))).then_some(idx))
        .collect();

    let mut out = String::new();
    let _ = writeln!(&mut out, "--- {old_label}");
    let _ = writeln!(&mut out, "+++ {new_label}");

    if changed_indices.is_empty() {
        // Content differed only by trailing newline or CRLF normalization.
        let _ = writeln!(&mut out, "@@ -0,0 +0,0 @@");
        let _ = writeln!(
            &mut out,
            " (line ending / trailing newline difference only)"
        );
        return (out, added, removed);
    }

    // Group changed op indices into unified hunks with `context` lines around each change.
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for idx in changed_indices {
        let start = idx.saturating_sub(context);
        let end = (idx + context + 1).min(ops.len());
        if let Some(last) = hunks.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        hunks.push((start, end));
    }

    // Precompute 1-based (old_line, new_line) cursor before each op.
    let mut old_pos = Vec::with_capacity(ops.len() + 1);
    let mut new_pos = Vec::with_capacity(ops.len() + 1);
    let (mut oi, mut ni) = (1usize, 1usize);
    for op in &ops {
        old_pos.push(oi);
        new_pos.push(ni);
        match op {
            DiffOp::Equal(_) => {
                oi += 1;
                ni += 1;
            }
            DiffOp::Remove(_) => oi += 1,
            DiffOp::Add(_) => ni += 1,
        }
    }
    old_pos.push(oi);
    new_pos.push(ni);

    for (start, end) in hunks {
        let old_start = old_pos[start];
        let new_start = new_pos[start];
        let old_count = old_pos[end] - old_start;
        let new_count = new_pos[end] - new_start;
        let _ = writeln!(
            &mut out,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for op in &ops[start..end] {
            match op {
                DiffOp::Equal(line) => {
                    let _ = writeln!(&mut out, " {line}");
                }
                DiffOp::Remove(line) => {
                    let _ = writeln!(&mut out, "-{line}");
                }
                DiffOp::Add(line) => {
                    let _ = writeln!(&mut out, "+{line}");
                }
            }
        }
    }

    (out, added, removed)
}

pub(crate) fn run(action: SkillsAction) -> Result<(), String> {
    match action {
        SkillsAction::List { json: as_json } => run_list(as_json),
        SkillsAction::Get { name, compact } => run_get(name.as_deref(), compact),
        SkillsAction::Install {
            dir,
            name,
            force,
            json: as_json,
        } => run_install(dir, name.as_deref(), force, as_json),
        SkillsAction::Diff {
            dir,
            name,
            json: as_json,
        } => run_diff(dir, name.as_deref(), as_json),
    }
}

fn run_list(as_json: bool) -> Result<(), String> {
    let entries = list_skills();
    let total_bytes: usize = entries.iter().map(|e| e.bytes).sum();
    let total_embedded = total_embedded_asset_bytes();

    if as_json {
        let skills_json: Vec<serde_json::Value> = entries
            .iter()
            .map(|e| {
                json!({
                    "name": e.name,
                    "summary": e.summary,
                    "bytes": e.bytes,
                    "compact_bytes": e.compact_bytes,
                    "version": e.version,
                    "sha256": e.sha256,
                    "short_sha256": e.short_sha256,
                })
            })
            .collect();
        let payload = json!({
            "schema_version": 1,
            "version": BUNDLED_VERSION,
            "default_skill": DEFAULT_SKILL_NAME,
            "total_bytes": total_bytes,
            "embedded_asset_bytes": total_embedded,
            "skills": skills_json,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| format!("serializing skills list: {e}"))?
        );
        return Ok(());
    }

    println!(
        "Bundled skills (v{}, {} skills, {} bytes total):",
        BUNDLED_VERSION,
        entries.len(),
        total_bytes
    );
    for e in &entries {
        let compact_note = e
            .compact_bytes
            .map(|b| format!(", compact {b} B"))
            .unwrap_or_default();
        println!(
            "  {:<10} {:>5} B{}  v{}  {}  {}",
            e.name, e.bytes, compact_note, e.version, e.short_sha256, e.summary
        );
    }
    println!(
        "\nInspect: `rscr skills get <name>` | Export: `rscr skills install` | Compare: `rscr skills diff`"
    );
    Ok(())
}

fn run_get(name: Option<&str>, compact: bool) -> Result<(), String> {
    let content = render_skill(name, compact)?;
    print!("{content}");
    Ok(())
}

fn run_install(
    dir: Option<PathBuf>,
    name: Option<&str>,
    force: bool,
    as_json: bool,
) -> Result<(), String> {
    let target_dir = match dir {
        Some(d) => d,
        None => default_skills_dir()?,
    };
    let results = install_skills(&target_dir, name, force)?;

    let installed_count = results
        .iter()
        .filter(|r| r.status == InstallStatus::Installed)
        .count();
    let unchanged_count = results
        .iter()
        .filter(|r| r.status == InstallStatus::Unchanged)
        .count();
    let skipped_count = results
        .iter()
        .filter(|r| r.status == InstallStatus::SkippedModified)
        .count();

    if as_json {
        let items: Vec<serde_json::Value> = results
            .iter()
            .map(|r| {
                json!({
                    "name": r.name,
                    "path": r.path.display().to_string(),
                    "status": r.status.as_str(),
                    "overwritten": r.overwritten,
                    "bytes": r.bytes,
                    "bundled_sha256": r.bundled_sha256,
                    "local_sha256": r.local_sha256,
                })
            })
            .collect();
        let payload = json!({
            "schema_version": 1,
            "version": BUNDLED_VERSION,
            "dir": target_dir.display().to_string(),
            "force": force,
            "summary": {
                "installed": installed_count,
                "unchanged": unchanged_count,
                "skipped_modified": skipped_count,
            },
            "results": items,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| format!("serializing skills install: {e}"))?
        );
        return Ok(());
    }

    println!(
        "Skills install target: {} (v{})",
        target_dir.display(),
        BUNDLED_VERSION
    );
    for r in &results {
        let note = if r.overwritten { " (overwritten)" } else { "" };
        println!(
            "  [{:<16}] {:<10} {}{}",
            r.status.as_str(),
            r.name,
            r.path.display(),
            note
        );
    }
    if skipped_count > 0 {
        println!(
            "\nPreserved {skipped_count} locally modified skill(s). Run `rscr skills diff --dir {}` to inspect or pass `--force` to overwrite.",
            target_dir.display()
        );
    }
    Ok(())
}

fn run_diff(dir: Option<PathBuf>, name: Option<&str>, as_json: bool) -> Result<(), String> {
    let target_dir = match dir {
        Some(d) => d,
        None => default_skills_dir()?,
    };
    let results = diff_skills(&target_dir, name)?;

    let missing_count = results
        .iter()
        .filter(|r| r.status == DiffStatus::Missing)
        .count();
    let identical_count = results
        .iter()
        .filter(|r| r.status == DiffStatus::Identical)
        .count();
    let modified_count = results
        .iter()
        .filter(|r| r.status == DiffStatus::Modified)
        .count();

    if as_json {
        let items: Vec<serde_json::Value> = results
            .iter()
            .map(|r| {
                json!({
                    "name": r.name,
                    "path": r.path.display().to_string(),
                    "status": r.status.as_str(),
                    "bundled_sha256": r.bundled_sha256,
                    "local_sha256": r.local_sha256,
                    "added_lines": r.added_lines,
                    "removed_lines": r.removed_lines,
                    "diff": r.unified_diff,
                })
            })
            .collect();
        let payload = json!({
            "schema_version": 1,
            "version": BUNDLED_VERSION,
            "dir": target_dir.display().to_string(),
            "summary": {
                "missing": missing_count,
                "identical": identical_count,
                "modified": modified_count,
            },
            "results": items,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload)
                .map_err(|e| format!("serializing skills diff: {e}"))?
        );
        return Ok(());
    }

    println!(
        "Skills diff against v{} in {}:",
        BUNDLED_VERSION,
        target_dir.display()
    );
    for r in &results {
        match r.status {
            DiffStatus::Missing => {
                println!("  [missing  ] {:<10} {}", r.name, r.path.display());
            }
            DiffStatus::Identical => {
                println!(
                    "  [identical] {:<10} {} ({})",
                    r.name,
                    r.path.display(),
                    short_hash(&r.bundled_sha256)
                );
            }
            DiffStatus::Modified => {
                println!(
                    "  [modified ] {:<10} {} (+{} -{})",
                    r.name,
                    r.path.display(),
                    r.added_lines,
                    r.removed_lines
                );
                if let Some(ref diff) = r.unified_diff {
                    print!("{diff}");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_skills_dir(label: &str) -> PathBuf {
        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rscr-skills-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp skills dir");
        dir
    }

    #[test]
    fn list_skills_exposes_all_bundled_topics_and_disciplined_size_budget() {
        let entries = list_skills();
        let names: Vec<&str> = entries.iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["core", "research", "memory", "sources"]);

        for entry in &entries {
            assert!(!entry.summary.is_empty());
            assert!(entry.bytes > 0);
            assert_eq!(entry.version, BUNDLED_VERSION);
            assert_eq!(entry.sha256.len(), 64);
            assert_eq!(entry.short_sha256.len(), 12);
            assert!(entry.sha256.starts_with(&entry.short_sha256));
        }

        let total_embedded = total_embedded_asset_bytes();
        assert!(
            total_embedded < 16 * 1024,
            "total embedded skill assets should stay under 16 KB, got {total_embedded} bytes"
        );
    }

    #[test]
    fn get_compact_is_under_1024_bytes_and_preserves_backward_compat() {
        let compact = render_skill(None, true).expect("render default compact");
        let compact_core = render_skill(Some("core"), true).expect("render core compact");
        assert_eq!(compact, compact_core);
        assert!(
            compact.len() < 1024,
            "core compact skill must stay < 1024 bytes, got {} bytes",
            compact.len()
        );
        for required in [
            "rscr",
            BUNDLED_VERSION,
            "--md",
            "--query",
            "-o FILE",
            "--help-json",
        ] {
            assert!(
                compact.contains(required),
                "compact skill missing required token {required}: {compact}"
            );
        }

        let full = render_skill(None, false).expect("render default full");
        assert!(full.contains(BUNDLED_VERSION));
        assert!(compact.len() * 2 < full.len());
    }

    #[test]
    fn get_named_skills_and_unknown_name_error() {
        for topic in ["core", "research", "memory", "sources"] {
            let full = render_skill(Some(topic), false).expect("render topic");
            assert!(full.contains(BUNDLED_VERSION));
            assert!(full.contains(&format!("name: {topic}")));

            let compact = render_skill(Some(topic), true).expect("render compact topic");
            assert!(!compact.is_empty());
            assert!(compact.len() <= full.len());
        }

        let err = render_skill(Some("nonexistent"), false).unwrap_err();
        assert!(err.contains("unknown bundled skill"));
        assert!(err.contains("research"));
    }

    #[test]
    fn install_fresh_idempotent_preserves_modified_and_supports_force() {
        let dir = temp_skills_dir("install");

        // 1. Fresh install writes all 4 skills.
        let fresh = install_skills(&dir, None, false).expect("fresh install");
        assert_eq!(fresh.len(), 4);
        assert!(fresh
            .iter()
            .all(|r| r.status == InstallStatus::Installed && !r.overwritten));
        for r in &fresh {
            assert!(r.path.is_file(), "expected {}", r.path.display());
        }

        // 2. Second install is idempotent (`unchanged`).
        let second = install_skills(&dir, None, false).expect("idempotent install");
        assert!(second
            .iter()
            .all(|r| r.status == InstallStatus::Unchanged && !r.overwritten));

        // 3. User modifies `research/SKILL.md` -> install without `--force` preserves edits.
        let research_path = skill_file_path(&dir, "research");
        let custom_content = "# My custom research notes\nDo not clobber me.\n";
        std::fs::write(&research_path, custom_content).expect("write custom edit");

        let preserved = install_skills(&dir, None, false).expect("install preserving edit");
        let research_res = preserved
            .iter()
            .find(|r| r.name == "research")
            .expect("research result");
        assert_eq!(research_res.status, InstallStatus::SkippedModified);
        assert!(!research_res.overwritten);
        assert_eq!(
            std::fs::read_to_string(&research_path).unwrap(),
            custom_content,
            "modified file must never be overwritten without --force"
        );
        assert!(preserved
            .iter()
            .filter(|r| r.name != "research")
            .all(|r| r.status == InstallStatus::Unchanged));

        // 4. `--force` explicitly overwrites the modified skill (and leaves unchanged ones unchanged).
        let forced = install_skills(&dir, Some("research"), true).expect("force install");
        assert_eq!(forced.len(), 1);
        assert_eq!(forced[0].status, InstallStatus::Installed);
        assert!(forced[0].overwritten);
        assert_eq!(
            std::fs::read_to_string(&research_path).unwrap(),
            render_skill(Some("research"), false).unwrap()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_reports_missing_identical_and_modified_with_unified_hunks() {
        let dir = temp_skills_dir("diff");

        // 1. Empty dir -> all missing.
        let missing = diff_skills(&dir, None).expect("diff missing");
        assert_eq!(missing.len(), 4);
        assert!(missing.iter().all(|r| r.status == DiffStatus::Missing));

        // 2. Install `core` and `memory` -> those two identical, others missing.
        install_skills(&dir, Some("core"), false).expect("install core");
        install_skills(&dir, Some("memory"), false).expect("install memory");
        let mixed = diff_skills(&dir, None).expect("diff mixed");
        assert_eq!(
            mixed.iter().find(|r| r.name == "core").unwrap().status,
            DiffStatus::Identical
        );
        assert_eq!(
            mixed.iter().find(|r| r.name == "memory").unwrap().status,
            DiffStatus::Identical
        );
        assert_eq!(
            mixed.iter().find(|r| r.name == "research").unwrap().status,
            DiffStatus::Missing
        );

        // 3. Edit `memory/SKILL.md` -> reported as modified with accurate unified diff.
        let mem_path = skill_file_path(&dir, "memory");
        let original = std::fs::read_to_string(&mem_path).unwrap();
        let edited = format!("{original}## Local Team Note\nAlways archive to team brain.\n");
        std::fs::write(&mem_path, &edited).unwrap();

        let modified = diff_skills(&dir, Some("memory")).expect("diff modified");
        assert_eq!(modified.len(), 1);
        let item = &modified[0];
        assert_eq!(item.status, DiffStatus::Modified);
        assert_eq!(item.added_lines, 2);
        assert_eq!(item.removed_lines, 0);
        let diff_str = item.unified_diff.as_deref().expect("unified diff");
        assert!(diff_str.contains("--- bundled/memory/SKILL.md"));
        assert!(diff_str.contains("+## Local Team Note"));
        assert!(diff_str.contains("+Always archive to team brain."));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
