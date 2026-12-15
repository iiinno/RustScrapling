//! CDP-native element-scoped AXTree snapshot, stable short refs (`e0..eN`),
//! and incremental diff mode for low-token multi-step agent loops.
//!
//! Consumes raw `Accessibility.getFullAXTree` / `Accessibility.getPartialAXTree`
//! JSON payloads directly from Chrome DevTools Protocol without enabling the
//! `Runtime` domain (preserving D-007 stealth parity).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default maximum characters preserved for an accessible name or value before
/// ellipsis truncation.
pub const DEFAULT_MAX_LABEL_CHARS: usize = 160;

/// CDP `Accessibility.AXValue` representation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AxValue {
    #[serde(rename = "type", default)]
    pub value_type: Option<String>,
    #[serde(default)]
    pub value: Option<Value>,
}

impl AxValue {
    /// Extract the value as a compact string when present (supports string,
    /// boolean, and numeric CDP AX values).
    pub fn as_compact_string(&self) -> Option<String> {
        match self.value.as_ref()? {
            Value::String(s) => {
                if s.is_empty() {
                    None
                } else {
                    Some(s.clone())
                }
            }
            Value::Bool(b) => Some(if *b { "true" } else { "false" }.to_owned()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }

    /// Borrow string value directly when it is a JSON string.
    #[inline]
    pub fn as_str(&self) -> Option<&str> {
        self.value.as_ref().and_then(Value::as_str)
    }
}

/// CDP `Accessibility.AXProperty` representation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AxProperty {
    pub name: String,
    #[serde(default)]
    pub value: AxValue,
}

/// CDP `Accessibility.AXNode` representation parsed from
/// `Accessibility.getFullAXTree` or `Accessibility.getPartialAXTree`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RawAxNode {
    #[serde(rename = "nodeId")]
    pub node_id: String,
    #[serde(default)]
    pub ignored: bool,
    #[serde(default)]
    pub role: Option<AxValue>,
    #[serde(default)]
    pub name: Option<AxValue>,
    #[serde(default)]
    pub value: Option<AxValue>,
    #[serde(default)]
    pub description: Option<AxValue>,
    #[serde(default)]
    pub properties: Vec<AxProperty>,
    #[serde(rename = "childIds", default)]
    pub child_ids: Vec<String>,
    #[serde(rename = "parentId", default)]
    pub parent_id: Option<String>,
    #[serde(rename = "backendDOMNodeId", default)]
    pub backend_dom_node_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct CdpAxTreeEnvelope {
    #[serde(default)]
    nodes: Vec<RawAxNode>,
}

/// Parse the `nodes` array from a CDP `Accessibility.getFullAXTree` or
/// `Accessibility.getPartialAXTree` JSON response `Value`.
pub fn parse_cdp_ax_tree(value: &Value) -> Result<Vec<RawAxNode>, serde_json::Error> {
    if value.is_array() {
        serde_json::from_value(value.clone())
    } else {
        let env: CdpAxTreeEnvelope = serde_json::from_value(value.clone())?;
        Ok(env.nodes)
    }
}

/// Parse the `nodes` array from a raw CDP JSON string.
pub fn parse_cdp_ax_tree_str(json: &str) -> Result<Vec<RawAxNode>, serde_json::Error> {
    let trimmed = json.trim_start();
    if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)
    } else {
        let env: CdpAxTreeEnvelope = serde_json::from_str(trimmed)?;
        Ok(env.nodes)
    }
}

/// Options controlling AXTree scoping, pruning, and serialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxSnapshotOptions {
    /// Scope the snapshot to the subtree rooted at the node whose
    /// `backendDOMNodeId` matches this value.
    pub root_backend_node_id: Option<i64>,
    /// Maximum rendered tree depth (`None` = unlimited).
    pub max_depth: Option<usize>,
    /// Skip ignored, generic, and decorative wrapper nodes while hoisting
    /// their meaningful descendants.
    pub prune_decorative: bool,
    /// Keep only interactive controls, landmarks, headings, and named semantic
    /// regions (skipping redundant `StaticText` / layout wrappers).
    pub interactive_landmark_heading_only: bool,
    /// Maximum characters retained for accessible name/value text.
    pub max_label_chars: usize,
}

impl Default for AxSnapshotOptions {
    fn default() -> Self {
        Self {
            root_backend_node_id: None,
            max_depth: None,
            prune_decorative: true,
            interactive_landmark_heading_only: true,
            max_label_chars: DEFAULT_MAX_LABEL_CHARS,
        }
    }
}

/// Bidirectional map between compact short ref IDs (`e0`, `e1`, ...) and CDP
/// `backendDOMNodeId`s. Passing a previous `AxRefMap` into [`build_ax_snapshot`]
/// preserves existing ref IDs for surviving DOM nodes across mutations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxRefMap {
    pub ref_to_backend: BTreeMap<String, i64>,
    pub backend_to_ref: BTreeMap<i64, String>,
    pub next_id: usize,
}

impl AxRefMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up the CDP `backendDOMNodeId` for a short ref like `"e4"`.
    #[inline]
    pub fn get_backend_node_id(&self, ref_id: &str) -> Option<i64> {
        self.ref_to_backend.get(ref_id).copied()
    }

    /// Look up the short ref assigned to a CDP `backendDOMNodeId`.
    #[inline]
    pub fn get_ref(&self, backend_node_id: i64) -> Option<&str> {
        self.backend_to_ref
            .get(&backend_node_id)
            .map(String::as_str)
    }

    /// Return the existing ref for `backend_node_id` or allocate the next
    /// monotonic `eN` ref.
    pub fn assign(&mut self, backend_node_id: i64) -> String {
        if let Some(existing) = self.backend_to_ref.get(&backend_node_id) {
            return existing.clone();
        }
        let id = format!("e{}", self.next_id);
        self.next_id += 1;
        self.backend_to_ref.insert(backend_node_id, id.clone());
        self.ref_to_backend.insert(id.clone(), backend_node_id);
        id
    }

    /// Number of active ref mappings.
    #[inline]
    pub fn len(&self) -> usize {
        self.ref_to_backend.len()
    }

    /// Whether the ref map is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ref_to_backend.is_empty()
    }
}

/// One retained semantic node in a pruned AXTree snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxNodeEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_node_id: Option<i64>,
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub props: BTreeMap<String, String>,
    pub depth: usize,
}

impl AxNodeEntry {
    /// Format this entry as a single compact PinchTab/YAML-like line without
    /// leading indentation (e.g. `button "Submit" [ref=e4]`).
    pub fn format_compact(&self) -> String {
        let mut out = String::with_capacity(self.role.len() + self.name.len() + 24);
        self.write_compact(&mut out);
        out
    }

    fn write_compact(&self, out: &mut String) {
        out.push_str(&self.role);
        if !self.name.is_empty() {
            out.push_str(" \"");
            write_escaped_quoted(out, &self.name);
            out.push('"');
        }
        if let Some(val) = &self.value {
            if !val.is_empty() && val != &self.name {
                out.push_str(" value=\"");
                write_escaped_quoted(out, val);
                out.push('"');
            }
        }
        for (k, v) in &self.props {
            out.push(' ');
            if v == "true" {
                let _ = write!(out, "[{k}]");
            } else {
                let _ = write!(out, "[{k}={v}]");
            }
        }
        if let Some(ref_id) = &self.ref_id {
            let _ = write!(out, " [ref={ref_id}]");
        }
    }

    /// Semantic equality used by incremental diffing (ignores indentation depth).
    #[inline]
    fn semantic_eq(&self, other: &Self) -> bool {
        self.role == other.role
            && self.name == other.name
            && self.value == other.value
            && self.props == other.props
    }
}

/// Pruned, ref-annotated AXTree snapshot with compact indented text output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxSnapshot {
    pub entries: Vec<AxNodeEntry>,
    pub refs: AxRefMap,
    pub text: String,
    pub raw_node_count: usize,
}

/// Kind of change detected in [`diff_ax_snapshots`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxDiffKind {
    Added,
    Removed,
    Changed,
}

/// One delta entry produced by [`diff_ax_snapshots`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxDiffEntry {
    pub kind: AxDiffKind,
    pub ref_id: String,
    pub backend_node_id: i64,
    pub line: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_line: Option<String>,
}

/// Incremental diff between two [`AxSnapshot`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AxSnapshotDiff {
    pub added: Vec<AxDiffEntry>,
    pub removed: Vec<AxDiffEntry>,
    pub changed: Vec<AxDiffEntry>,
    pub text: String,
}

impl AxSnapshotDiff {
    /// True when no ref entries were added, removed, or modified.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// Total number of changed/added/removed ref entries.
    #[inline]
    pub fn total_changes(&self) -> usize {
        self.added.len() + self.removed.len() + self.changed.len()
    }

    /// Compute the byte/character reduction ratio of this diff relative to the
    /// full `next` snapshot text (`0.0..=1.0`, where `0.90` = 90% reduction).
    pub fn token_reduction_ratio(&self, full_next: &AxSnapshot) -> f64 {
        let full_len = full_next.text.len();
        if full_len == 0 {
            return 0.0;
        }
        let diff_len = self.text.len();
        if diff_len >= full_len {
            0.0
        } else {
            1.0 - (diff_len as f64 / full_len as f64)
        }
    }
}

/// Build a pruned, ref-annotated [`AxSnapshot`] from raw CDP `AXNode`s.
///
/// When `prev_refs` is `Some`, every surviving `backendDOMNodeId` keeps its
/// previous `eN` ref ID, and newly appearing nodes receive fresh monotonic IDs
/// starting from `prev_refs.next_id`.
pub fn build_ax_snapshot(
    nodes: &[RawAxNode],
    options: &AxSnapshotOptions,
    prev_refs: Option<&AxRefMap>,
) -> AxSnapshot {
    if nodes.is_empty() {
        return AxSnapshot {
            entries: Vec::new(),
            refs: AxRefMap {
                next_id: prev_refs.map_or(0, |r| r.next_id),
                ..AxRefMap::default()
            },
            text: String::new(),
            raw_node_count: 0,
        };
    }

    let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(nodes.len());
    let mut child_set: HashSet<&str> = HashSet::with_capacity(nodes.len());
    for (idx, node) in nodes.iter().enumerate() {
        by_id.insert(node.node_id.as_str(), idx);
        for cid in &node.child_ids {
            child_set.insert(cid.as_str());
        }
    }

    // Determine traversal roots.
    let roots: Vec<usize> = if let Some(target_backend) = options.root_backend_node_id {
        match nodes
            .iter()
            .position(|n| n.backend_dom_node_id == Some(target_backend))
        {
            Some(idx) => vec![idx],
            None => {
                return AxSnapshot {
                    entries: Vec::new(),
                    refs: AxRefMap {
                        next_id: prev_refs.map_or(0, |r| r.next_id),
                        ..AxRefMap::default()
                    },
                    text: String::new(),
                    raw_node_count: nodes.len(),
                };
            }
        }
    } else {
        let mut found: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| !child_set.contains(n.node_id.as_str()))
            .map(|(idx, _)| idx)
            .collect();
        if found.is_empty() {
            found.push(0);
        }
        found
    };

    let mut refs = AxRefMap {
        next_id: prev_refs.map_or(0, |r| r.next_id),
        ..AxRefMap::default()
    };
    let mut entries = Vec::with_capacity(nodes.len().min(256));
    let mut visited: HashSet<&str> = HashSet::with_capacity(nodes.len());

    let mut ctx = WalkContext {
        nodes,
        by_id: &by_id,
        options,
        prev_refs,
        refs: &mut refs,
        entries: &mut entries,
        visited: &mut visited,
    };

    for root_idx in roots {
        ctx.visit(root_idx, 0);
    }

    let text = serialize_entries(&entries);
    AxSnapshot {
        entries,
        refs,
        text,
        raw_node_count: nodes.len(),
    }
}

struct WalkContext<'a> {
    nodes: &'a [RawAxNode],
    by_id: &'a HashMap<&'a str, usize>,
    options: &'a AxSnapshotOptions,
    prev_refs: Option<&'a AxRefMap>,
    refs: &'a mut AxRefMap,
    entries: &'a mut Vec<AxNodeEntry>,
    visited: &'a mut HashSet<&'a str>,
}

impl<'a> WalkContext<'a> {
    fn visit(&mut self, idx: usize, depth: usize) {
        let node = &self.nodes[idx];
        if !self.visited.insert(node.node_id.as_str()) {
            return;
        }
        if self.options.max_depth.is_some_and(|max_d| depth > max_d) {
            return;
        }

        let role_raw = node
            .role
            .as_ref()
            .and_then(AxValue::as_str)
            .unwrap_or_default();
        let normalized_role = normalize_role(role_raw);
        let name = node
            .name
            .as_ref()
            .and_then(AxValue::as_compact_string)
            .map(|s| normalize_and_truncate(&s, self.options.max_label_chars))
            .unwrap_or_default();
        let value = node
            .value
            .as_ref()
            .and_then(AxValue::as_compact_string)
            .map(|s| normalize_and_truncate(&s, self.options.max_label_chars))
            .filter(|s| !s.is_empty());

        let keep = should_keep_node(
            node.ignored,
            &normalized_role,
            &name,
            value.as_deref(),
            self.options,
        );

        let next_depth = if keep {
            let ref_id = node.backend_dom_node_id.map(|backend_id| {
                if let Some(prev) = self.prev_refs.and_then(|p| p.get_ref(backend_id)) {
                    let owned = prev.to_owned();
                    self.refs.backend_to_ref.insert(backend_id, owned.clone());
                    self.refs.ref_to_backend.insert(owned.clone(), backend_id);
                    owned
                } else {
                    self.refs.assign(backend_id)
                }
            });
            let props = extract_key_properties(&node.properties);
            self.entries.push(AxNodeEntry {
                ref_id,
                backend_node_id: node.backend_dom_node_id,
                role: normalized_role,
                name,
                value,
                props,
                depth,
            });
            depth + 1
        } else {
            depth
        };

        for child_id in &node.child_ids {
            if let Some(&child_idx) = self.by_id.get(child_id.as_str()) {
                self.visit(child_idx, next_depth);
            }
        }
    }
}

/// Compute an incremental diff between two [`AxSnapshot`]s.
///
/// Emits only `Added`, `Removed`, and `Changed` ref entries so multi-step agent
/// loops avoid re-sending unchanged subtrees.
pub fn diff_ax_snapshots(prev: &AxSnapshot, next: &AxSnapshot) -> AxSnapshotDiff {
    let mut prev_by_ref: HashMap<&str, &AxNodeEntry> = HashMap::with_capacity(prev.entries.len());
    for entry in &prev.entries {
        if let Some(ref_id) = entry.ref_id.as_deref() {
            prev_by_ref.insert(ref_id, entry);
        }
    }

    let mut next_refs: HashSet<&str> = HashSet::with_capacity(next.entries.len());
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut removed = Vec::new();

    for entry in &next.entries {
        let Some(ref_id) = entry.ref_id.as_deref() else {
            continue;
        };
        next_refs.insert(ref_id);
        let backend_node_id = entry.backend_node_id.unwrap_or_default();
        match prev_by_ref.get(ref_id) {
            None => {
                added.push(AxDiffEntry {
                    kind: AxDiffKind::Added,
                    ref_id: ref_id.to_owned(),
                    backend_node_id,
                    line: entry.format_compact(),
                    previous_line: None,
                });
            }
            Some(old) => {
                if !old.semantic_eq(entry) {
                    changed.push(AxDiffEntry {
                        kind: AxDiffKind::Changed,
                        ref_id: ref_id.to_owned(),
                        backend_node_id,
                        line: entry.format_compact(),
                        previous_line: Some(old.format_compact()),
                    });
                }
            }
        }
    }

    for entry in &prev.entries {
        let Some(ref_id) = entry.ref_id.as_deref() else {
            continue;
        };
        if !next_refs.contains(ref_id) {
            removed.push(AxDiffEntry {
                kind: AxDiffKind::Removed,
                ref_id: ref_id.to_owned(),
                backend_node_id: entry.backend_node_id.unwrap_or_default(),
                line: entry.format_compact(),
                previous_line: None,
            });
        }
    }

    let text = format_diff_text(&added, &changed, &removed);
    AxSnapshotDiff {
        added,
        removed,
        changed,
        text,
    }
}

fn format_diff_text(
    added: &[AxDiffEntry],
    changed: &[AxDiffEntry],
    removed: &[AxDiffEntry],
) -> String {
    if added.is_empty() && changed.is_empty() && removed.is_empty() {
        return "(no changes)".to_owned();
    }
    let approx = (added.len() + changed.len() + removed.len()) * 48;
    let mut out = String::with_capacity(approx);
    for entry in added {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("+ ");
        out.push_str(&entry.line);
    }
    for entry in changed {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("~ ");
        out.push_str(&entry.line);
    }
    for entry in removed {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("- ");
        out.push_str(&entry.line);
    }
    out
}

fn serialize_entries(entries: &[AxNodeEntry]) -> String {
    let mut out = String::with_capacity(entries.len() * 44);
    for (idx, entry) in entries.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        for _ in 0..entry.depth {
            out.push_str("  ");
        }
        out.push_str("- ");
        entry.write_compact(&mut out);
    }
    out
}

#[inline]
fn normalize_role(role: &str) -> String {
    role.trim().to_ascii_lowercase()
}

fn should_keep_node(
    ignored: bool,
    role: &str,
    name: &str,
    value: Option<&str>,
    options: &AxSnapshotOptions,
) -> bool {
    if ignored || role.is_empty() {
        return false;
    }

    if options.prune_decorative && is_decorative_or_wrapper_role(role) {
        return false;
    }

    if !options.interactive_landmark_heading_only {
        return true;
    }

    if is_interactive_role(role) || is_heading_role(role) {
        return true;
    }

    if is_landmark_role(role) {
        // Keep core landmarks unconditionally, and generic container landmarks
        // (region/article/form) when they carry an accessible name or value.
        return match role {
            "region" | "article" | "group" => !name.is_empty() || value.is_some(),
            _ => true,
        };
    }

    false
}

#[inline]
fn is_decorative_or_wrapper_role(role: &str) -> bool {
    matches!(
        role,
        "none"
            | "presentation"
            | "generic"
            | "rootwebarea"
            | "webarea"
            | "iframe"
            | "iframepresentational"
            | "linebreak"
            | "inlinetextbox"
            | "layouttable"
            | "layouttablerow"
            | "layouttablecell"
            | "genericcontainer"
            | "ignored"
            | "paragraph"
            | "section"
            | "div"
            | "statictext"
    )
}

#[inline]
fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "link"
            | "textbox"
            | "searchbox"
            | "checkbox"
            | "radio"
            | "combobox"
            | "listbox"
            | "option"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "tab"
            | "switch"
            | "slider"
            | "spinbutton"
            | "treeitem"
    )
}

#[inline]
fn is_landmark_role(role: &str) -> bool {
    matches!(
        role,
        "main"
            | "navigation"
            | "banner"
            | "contentinfo"
            | "complementary"
            | "form"
            | "search"
            | "region"
            | "dialog"
            | "alertdialog"
            | "alert"
            | "status"
            | "tabpanel"
            | "article"
    )
}

#[inline]
fn is_heading_role(role: &str) -> bool {
    role == "heading"
}

fn extract_key_properties(properties: &[AxProperty]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for prop in properties {
        let key = prop.name.as_str();
        let Some(val) = prop.value.as_compact_string() else {
            continue;
        };
        match key {
            "level" => {
                out.insert("level".to_owned(), val);
            }
            "checked" | "pressed" => {
                if val == "true" || val == "mixed" {
                    out.insert(key.to_owned(), val);
                }
            }
            "disabled" | "selected" | "required" | "readonly" | "focused" | "invalid" => {
                if val == "true" {
                    out.insert(key.to_owned(), "true".to_owned());
                }
            }
            "expanded" => {
                if val == "true" {
                    out.insert("expanded".to_owned(), "true".to_owned());
                } else if val == "false" {
                    out.insert("expanded".to_owned(), "false".to_owned());
                }
            }
            _ => {}
        }
    }
    out
}

fn normalize_and_truncate(raw: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(raw.len().min(max_chars + 4));
    let mut pending_space = false;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            if count + 1 > max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count + 1 > max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

fn write_escaped_quoted(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' | '\r' | '\t' => out.push(' '),
            c => out.push(c),
        }
    }
}
