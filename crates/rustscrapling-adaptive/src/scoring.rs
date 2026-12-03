//! Similarity scoring and the adaptive searches: `relocate` and
//! `find_similar`, faithful ports of Scrapling's `parser.py` logic.
//!
//! The scorer computes exactly the quantities of
//! `Selector.__calculate_similarity_score`, but reads them from the Dom
//! through borrowed views instead of materializing an ElementDict per
//! candidate (the dict form is only needed for storage). Every ratio and
//! rounding step is unchanged, so scores are bit-identical.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use rayon::prelude::*;
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_select::text_search::clean_spaces;

use crate::dict::{py_strip, ElementDict, SibTag};
use crate::seqmatch::{py_round2, seq_ratio, str_ratio};

type AttrView<'a> = smallvec::SmallVec<[(&'a str, &'a str); 8]>;
type StrSliceVec<'a> = smallvec::SmallVec<[&'a str; 8]>;
type ParentStats = (f64, f64, Option<f64>, u32);
type UniformParentSummary = (usize, usize);

/// A sibling tag as a borrowed view: scoring compares thousands of
/// these, so they must not carry allocation or refcount costs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, std::hash::Hash)]
enum SibRef<'a> {
    Tag(&'a str),
    Other,
}

/// Precomputed borrowed views of the fixed `original: ElementDict` reused
/// across every candidate in a `relocate` sweep.
struct OriginalCtx<'a> {
    tag: &'a str,
    text: Option<&'a str>,
    attr_keys: StrSliceVec<'a>,
    attr_values: StrSliceVec<'a>,
    special_attrs: smallvec::SmallVec<[(&'static str, &'a str); 4]>,
    path: smallvec::SmallVec<[&'a str; 12]>,
    parent_name: Option<&'a str>,
    parent_attr_keys: StrSliceVec<'a>,
    parent_attr_values: StrSliceVec<'a>,
    parent_text: Option<&'a str>,
    siblings: Option<Vec<SibRef<'a>>>,
    uniform_sibling_tag: Option<SibRef<'a>>,
}

/// Thread-local memoization for the repeated sub-computations in a `relocate`
/// sweep. Each rayon worker owns its own `ThreadCaches` (zero lock contention).
/// Every cached value is a pure function of its key and the fixed original dict,
/// and components are added in the exact original order so scores stay
/// bit-identical to the uncached computation.
#[derive(Default)]
struct ThreadCaches<'a> {
    /// Parent stage components by candidate-parent node:
    /// (tag ratio, attributes dict diff, parent text ratio, checks).
    parents: HashMap<Option<NodeId>, ParentStats>,
    /// Per-parent `(total_elem_and_comment_children, matching_uniform_tag_children)`
    /// turning uniform sibling ratio checks from O(M^2) into O(M).
    uniform_parents: HashMap<NodeId, UniformParentSummary>,
    /// Siblings ratio by the candidate's sibling list.
    siblings: HashMap<Vec<SibRef<'a>>, f64>,
    /// Path similarity ratio keyed by candidate root-to-element tag path.
    path_ratios: HashMap<smallvec::SmallVec<[&'a str; 12]>, f64>,
    /// Attribute key sequence ratio keyed by candidate cleaned attribute names.
    attr_key_ratios: HashMap<StrSliceVec<'a>, f64>,
    /// Bounded cache of repeated `str_ratio` pairs (e.g., repeated class/text values)
    /// so identical short attribute/text comparisons are computed once per worker.
    str_ratios: HashMap<(&'a str, &'a str), f64>,
    scratch: Vec<SibRef<'a>>,
    path_scratch: smallvec::SmallVec<[&'a str; 12]>,
}

fn sib_refs(siblings: &[SibTag]) -> Vec<SibRef<'_>> {
    siblings
        .iter()
        .map(|s| match s {
            SibTag::Tag(t) => SibRef::Tag(t),
            SibTag::Other => SibRef::Other,
        })
        .collect()
}

fn view_lookup<'a>(attrs: &AttrView<'a>, key: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// The candidate's cleaned attributes as borrowed views: values
/// stripped, empty values dropped, document order (the same cleaning
/// `_StorageTools.__clean_attributes` applies in element_to_dict).
fn cleaned_attr_view<'a>(dom: &'a Dom, id: NodeId) -> AttrView<'a> {
    dom.node(id)
        .attrs
        .iter()
        .filter_map(|(k, v)| {
            let stripped = py_strip(v);
            if stripped.is_empty() {
                None
            } else {
                Some((k.as_ref(), stripped))
            }
        })
        .collect()
}

fn raw_attr_view<'a>(dom: &'a Dom, id: NodeId) -> AttrView<'a> {
    dom.node(id)
        .attrs
        .iter()
        .map(|(k, v)| (k.as_ref(), v.as_str()))
        .collect()
}

/// element_to_dict's text field as a borrowed slice: the element's own
/// text stripped, or "" when there is none.
fn text_view(dom: &Dom, id: NodeId) -> &str {
    match dom.text(id) {
        Some(t) if !t.is_empty() => py_strip(t),
        _ => "",
    }
}

fn element_parent(dom: &Dom, id: NodeId) -> Option<NodeId> {
    dom.parent(id)
        .filter(|&p| dom.node(p).kind == NodeKind::Element)
}

/// Port of `Selector.__calculate_similarity_score`. Returns the score
/// rounded to 2 decimals with Python's rounding, exactly like the
/// original.
pub fn calculate_similarity_score(dom: &Dom, original: &ElementDict, candidate: NodeId) -> f64 {
    let ctx = OriginalCtx::new(original);
    let mut caches = ThreadCaches::default();
    score_inner(dom, &ctx, candidate, &mut caches, false)
}

fn uniform_tag<'a>(siblings: Option<&[SibRef<'a>]>) -> Option<SibRef<'a>> {
    let siblings = siblings?;
    let first = *siblings.first()?;
    siblings.iter().all(|s| *s == first).then_some(first)
}

/// A common adaptive case is a long list of identical sibling tags. When
/// the original list is uniform, a candidate with no matching sibling tags
/// has ratio 0, while an equally long, uniform list has ratio 1. Both are
/// exact SequenceMatcher results and need no temporary sibling allocation.
///
/// Using a per-parent summary `(total_children, matching_children)` makes this
/// O(1) amortized per candidate instead of O(M) per sibling.
fn uniform_sibling_ratio(
    dom: &Dom,
    candidate: NodeId,
    original_len: usize,
    original_tag: SibRef<'_>,
    uniform_parents: &mut HashMap<NodeId, UniformParentSummary>,
    use_cache: bool,
) -> Option<f64> {
    let Some(parent) = element_parent(dom, candidate) else {
        return Some(0.0);
    };
    let (total, matching) = if use_cache {
        *uniform_parents
            .entry(parent)
            .or_insert_with(|| summarize_uniform_parent(dom, parent, original_tag))
    } else {
        summarize_uniform_parent(dom, parent, original_tag)
    };
    let cand_node = dom.node(candidate);
    let self_is_sibling_kind = matches!(cand_node.kind, NodeKind::Element | NodeKind::Comment);
    let self_matches = match cand_node.kind {
        NodeKind::Element => SibRef::Tag(cand_node.tag.as_ref()) == original_tag,
        NodeKind::Comment => SibRef::Other == original_tag,
        _ => false,
    };
    let sibling_count = total - usize::from(self_is_sibling_kind);
    let matching_siblings = matching - usize::from(self_matches);
    if matching_siblings == 0 {
        Some(0.0)
    } else if matching_siblings == sibling_count && sibling_count == original_len {
        Some(1.0)
    } else {
        None
    }
}

fn score_inner<'a>(
    dom: &'a Dom,
    ctx: &OriginalCtx<'a>,
    candidate: NodeId,
    caches: &mut ThreadCaches<'a>,
    use_cache: bool,
) -> f64 {
    let node = dom.node(candidate);
    let mut score: f64 = 0.0;
    let mut checks: u32 = 0;

    score += if ctx.tag == node.tag { 1.0 } else { 0.0 };
    checks += 1;

    if let Some(text) = ctx.text {
        score += cached_str_ratio(
            text,
            text_view(dom, candidate),
            &mut caches.str_ratios,
            use_cache,
        );
        checks += 1;
    }

    let candidate_attrs = cleaned_attr_view(dom, candidate);
    score += dict_diff_precomputed(
        &ctx.attr_keys,
        &ctx.attr_values,
        &candidate_attrs,
        use_cache.then_some(&mut caches.attr_key_ratios),
    );
    checks += 1;

    for &(attrib, value) in &ctx.special_attrs {
        let cand_val = view_lookup(&candidate_attrs, attrib).unwrap_or("");
        score += cached_str_ratio(value, cand_val, &mut caches.str_ratios, use_cache);
        checks += 1;
    }

    // Candidate path as borrowed tag views, root first.
    caches.path_scratch.clear();
    caches.path_scratch.push(node.tag.as_ref());
    let mut cur = element_parent(dom, candidate);
    while let Some(p) = cur {
        caches.path_scratch.push(dom.node(p).tag.as_ref());
        cur = element_parent(dom, p);
    }
    caches.path_scratch.reverse();
    let path_ratio = if use_cache {
        if let Some(&r) = caches.path_ratios.get(&caches.path_scratch) {
            r
        } else {
            let r = seq_ratio(&ctx.path, &caches.path_scratch);
            if caches.path_ratios.len() < 1024 {
                caches.path_ratios.insert(caches.path_scratch.clone(), r);
            }
            r
        }
    } else {
        seq_ratio(&ctx.path, &caches.path_scratch)
    };
    score += path_ratio;
    checks += 1;

    if let Some(parent_name) = ctx.parent_name {
        let parent = element_parent(dom, candidate);
        let (tag_ratio, parent_diff, parent_text_ratio, parent_checks) = if use_cache {
            *caches
                .parents
                .entry(parent)
                .or_insert_with(|| compute_parent_stats(dom, ctx, parent_name, parent))
        } else {
            compute_parent_stats(dom, ctx, parent_name, parent)
        };
        // Added in the original order (tag, attributes, text).
        if parent_checks > 0 {
            score += tag_ratio;
            score += parent_diff;
            if let Some(r) = parent_text_ratio {
                score += r;
            }
            checks += parent_checks;
        }
    }

    if let Some(siblings) = ctx.siblings.as_deref() {
        if !siblings.is_empty() {
            let ratio = match ctx.uniform_sibling_tag.and_then(|tag| {
                uniform_sibling_ratio(
                    dom,
                    candidate,
                    siblings.len(),
                    tag,
                    &mut caches.uniform_parents,
                    use_cache,
                )
            }) {
                Some(ratio) => ratio,
                None => {
                    candidate_siblings_into(dom, candidate, &mut caches.scratch);
                    if siblings == caches.scratch.as_slice() {
                        1.0
                    } else if use_cache {
                        if let Some(&r) = caches.siblings.get(caches.scratch.as_slice()) {
                            r
                        } else {
                            let r = seq_ratio(siblings, &caches.scratch);
                            if caches.scratch.len() <= 64 {
                                caches.siblings.insert(caches.scratch.clone(), r);
                            }
                            r
                        }
                    } else {
                        seq_ratio(siblings, &caches.scratch)
                    }
                }
            };
            score += ratio;
            checks += 1;
        }
    }

    py_round2((score / checks as f64) * 100.0)
}

/// The candidate's sibling tags (elements and comments), excluding the
/// candidate itself - the `siblings` field of element_to_dict, built
/// only when the score needs it, into a caller-owned scratch buffer.
fn candidate_siblings_into<'a>(dom: &'a Dom, id: NodeId, out: &mut Vec<SibRef<'a>>) {
    out.clear();
    let Some(parent) = element_parent(dom, id) else {
        return;
    };
    out.extend(
        dom.children(parent)
            .iter()
            .copied()
            .filter(|&c| c != id)
            .filter_map(|c| match dom.node(c).kind {
                NodeKind::Element => Some(SibRef::Tag(dom.node(c).tag.as_ref())),
                NodeKind::Comment => Some(SibRef::Other),
                _ => None,
            }),
    );
}

/// Every element below `scope` in document order (the scope element itself is
/// not a candidate, matching XPath `.//*`).
fn relocation_candidates(dom: &Dom, scope: NodeId) -> Vec<NodeId> {
    fn collect(dom: &Dom, id: NodeId, out: &mut Vec<NodeId>) {
        for &child in dom.children(id) {
            let node = dom.node(child);
            if node.is_element() {
                out.push(child);
                collect(dom, child, out);
            } else if node.kind == NodeKind::Document {
                collect(dom, child, out);
            }
        }
    }
    let mut candidates = Vec::with_capacity(dom.nodes.len() / 2);
    collect(dom, scope, &mut candidates);
    candidates
}

/// Scores of `candidates`, computed in parallel with per-worker caches.
fn relocation_scores<'a>(dom: &'a Dom, ctx: &OriginalCtx<'a>, candidates: &[NodeId]) -> Vec<f64> {
    candidates
        .par_iter()
        .map_init(ThreadCaches::default, |caches, &c| {
            score_inner(dom, ctx, c, caches, true)
        })
        .collect()
}

/// Port of `Selector.relocate`: score every element below `scope`
/// in parallel, and return the elements tied at the highest score when
/// that score reaches `percentage`.
pub fn relocate(dom: &Dom, scope: NodeId, original: &ElementDict, percentage: i64) -> Vec<NodeId> {
    let candidates = relocation_candidates(dom, scope);
    if candidates.is_empty() {
        return Vec::new();
    }
    let ctx = OriginalCtx::new(original);
    let scores = relocation_scores(dom, &ctx, &candidates);
    let highest = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if highest >= percentage as f64 {
        candidates
            .into_iter()
            .zip(scores)
            .filter(|(_, s)| *s == highest)
            .map(|(c, _)| c)
            .collect()
    } else {
        Vec::new()
    }
}

fn truthy(t: &Option<String>) -> Option<&str> {
    t.as_deref().filter(|s| !s.is_empty())
}

/// Borrowed attributes of `id` excluding any names in `ignore`, preserving
/// document order so `are_alike` compares pairs in the exact same sequence as
/// upstream `Selector.__are_alike`.
fn get_attributes<'a>(dom: &'a Dom, id: NodeId, ignore: &[&str]) -> AttrView<'a> {
    dom.node(id)
        .attrs
        .iter()
        .filter(|(k, _)| !ignore.contains(&k.as_ref()))
        .map(|(k, v)| (k.as_ref(), v.as_str()))
        .collect()
}

/// Port of `Selector.__are_alike`.
/// Reuses exact SequenceMatcher ratios for repeated attribute value pairs
/// across sibling candidates without changing rounding or check counts.
fn are_alike<'a>(
    dom: &'a Dom,
    original_attributes: &AttrView<'a>,
    original_text: Option<&str>,
    candidate: NodeId,
    ignore_attributes: &[&str],
    similarity_threshold: f64,
    ratios: &mut HashMap<(&'a str, &'a str), f64>,
) -> bool {
    let candidate_attributes = get_attributes(dom, candidate, ignore_attributes);
    let mut score: f64 = 0.0;
    let mut checks: usize = 0;

    if !original_attributes.is_empty() {
        for &(k, v) in original_attributes {
            let candidate_value = candidate_attributes
                .iter()
                .find(|(ck, _)| *ck == k)
                .map(|(_, cv)| *cv)
                .unwrap_or("");
            score += *ratios
                .entry((v, candidate_value))
                .or_insert_with(|| str_ratio(v, candidate_value));
        }
        checks += original_attributes.len().max(candidate_attributes.len());
    } else if candidate_attributes.is_empty() {
        score += 1.0;
        checks += 1;
    }

    if let Some(orig_text) = original_text {
        let candidate_text = clean_spaces(dom.text(candidate).unwrap_or(""));
        score += str_ratio(orig_text, &candidate_text);
        checks += 1;
    }

    if checks > 0 {
        py_round2(score / checks as f64) >= similarity_threshold
    } else {
        false
    }
}

/// Port of `Selector.find_similar`.
pub fn find_similar(
    dom: &Dom,
    node: NodeId,
    similarity_threshold: f64,
    ignore_attributes: &[&str],
    match_text: bool,
) -> Vec<NodeId> {
    let mut depth = 0usize;
    let mut cur = element_parent(dom, node);
    while let Some(p) = cur {
        depth += 1;
        cur = element_parent(dom, p);
    }
    let target_attrs = get_attributes(dom, node, ignore_attributes);
    let original_text = match_text.then(|| clean_spaces(dom.text(node).unwrap_or("")));

    // Scrapling builds the XPath `//grandparent/parent/tag
    // [count(ancestor::*) = depth]` and evaluates it from the document
    // root. Walking down to `depth` prunes all deeper subtrees and avoids
    // allocating a full descendants Vec.
    let target_tag = dom.node(node).tag.as_ref();
    let parent_tag = element_parent(dom, node).map(|p| dom.node(p).tag.as_ref());
    let grandparent_tag = element_parent(dom, node)
        .and_then(|p| element_parent(dom, p))
        .map(|gp| dom.node(gp).tag.as_ref());

    let Some(root) = dom.document_element() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut ratios = HashMap::new();

    #[expect(clippy::too_many_arguments)]
    fn walk_depth<'a>(
        dom: &'a Dom,
        cur: NodeId,
        cur_depth: usize,
        target_depth: usize,
        parent_tag_cur: Option<&'a str>,
        grandparent_tag_cur: Option<&'a str>,
        node: NodeId,
        target_tag: &str,
        parent_tag: Option<&str>,
        grandparent_tag: Option<&str>,
        target_attrs: &AttrView<'a>,
        original_text: Option<&str>,
        ignore_attributes: &[&str],
        similarity_threshold: f64,
        ratios: &mut HashMap<(&'a str, &'a str), f64>,
        out: &mut Vec<NodeId>,
    ) {
        let cur_node = dom.node(cur);
        if cur_depth == target_depth {
            if cur != node
                && cur_node.tag == target_tag
                && parent_tag_cur == parent_tag
                && grandparent_tag_cur == grandparent_tag
                && are_alike(
                    dom,
                    target_attrs,
                    original_text,
                    cur,
                    ignore_attributes,
                    similarity_threshold,
                    ratios,
                )
            {
                out.push(cur);
            }
            return;
        }
        let next_parent = Some(cur_node.tag.as_ref());
        for &child in &cur_node.children {
            if dom.node(child).is_element() {
                walk_depth(
                    dom,
                    child,
                    cur_depth + 1,
                    target_depth,
                    next_parent,
                    parent_tag_cur,
                    node,
                    target_tag,
                    parent_tag,
                    grandparent_tag,
                    target_attrs,
                    original_text,
                    ignore_attributes,
                    similarity_threshold,
                    ratios,
                    out,
                );
            }
        }
    }

    walk_depth(
        dom,
        root,
        0,
        depth,
        None,
        None,
        node,
        target_tag,
        parent_tag,
        grandparent_tag,
        &target_attrs,
        original_text.as_deref(),
        ignore_attributes,
        similarity_threshold,
        &mut ratios,
        &mut out,
    );
    out
}

impl<'a> OriginalCtx<'a> {
    fn new(original: &'a ElementDict) -> Self {
        let attr_keys: StrSliceVec<'a> = original
            .attributes
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        let attr_values: StrSliceVec<'a> = original
            .attributes
            .iter()
            .map(|(_, v)| v.as_str())
            .collect();
        let mut special_attrs = smallvec::SmallVec::new();
        for attrib in ["class", "id", "href", "src"] {
            if let Some((_, v)) = original.attributes.iter().find(|(k, _)| k == attrib) {
                if !v.is_empty() {
                    special_attrs.push((attrib, v.as_str()));
                }
            }
        }
        let path: smallvec::SmallVec<[&'a str; 12]> =
            original.path.iter().map(|s| s.as_str()).collect();
        let parent_attr_keys: StrSliceVec<'a> = original
            .parent_attribs
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        let parent_attr_values: StrSliceVec<'a> = original
            .parent_attribs
            .iter()
            .map(|(_, v)| v.as_str())
            .collect();
        let siblings: Option<Vec<SibRef<'a>>> = original.siblings.as_ref().map(|s| sib_refs(s));
        let uniform_sibling_tag = uniform_tag(siblings.as_deref());
        Self {
            tag: original.tag.as_str(),
            text: truthy(&original.text),
            attr_keys,
            attr_values,
            special_attrs,
            path,
            parent_name: truthy(&original.parent_name),
            parent_attr_keys,
            parent_attr_values,
            parent_text: truthy(&original.parent_text),
            siblings,
            uniform_sibling_tag,
        }
    }
}

fn summarize_uniform_parent(
    dom: &Dom,
    parent: NodeId,
    original_tag: SibRef<'_>,
) -> UniformParentSummary {
    let mut total = 0usize;
    let mut matching = 0usize;
    for &child in dom.children(parent) {
        let node = dom.node(child);
        let tag = match node.kind {
            NodeKind::Element => SibRef::Tag(node.tag.as_ref()),
            NodeKind::Comment => SibRef::Other,
            _ => continue,
        };
        total += 1;
        if tag == original_tag {
            matching += 1;
        }
    }
    (total, matching)
}

#[inline]
fn cached_str_ratio<'a>(
    a: &'a str,
    b: &'a str,
    cache: &mut HashMap<(&'a str, &'a str), f64>,
    use_cache: bool,
) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if use_cache && b.len() <= 128 {
        if let Some(&r) = cache.get(&(a, b)) {
            return r;
        }
        let r = str_ratio(a, b);
        if cache.len() < 4096 {
            cache.insert((a, b), r);
        }
        r
    } else {
        str_ratio(a, b)
    }
}

fn dict_diff_precomputed<'a>(
    keys1: &[&str],
    values1: &[&str],
    dict2: &AttrView<'a>,
    key_cache: Option<&mut HashMap<StrSliceVec<'a>, f64>>,
) -> f64 {
    let keys2: StrSliceVec<'a> = dict2.iter().map(|(k, _)| *k).collect();
    let values2: StrSliceVec<'a> = dict2.iter().map(|(_, v)| *v).collect();
    let key_ratio = if keys1 == keys2.as_slice() {
        1.0
    } else if let Some(cache) = key_cache {
        if let Some(&r) = cache.get(&keys2) {
            r
        } else {
            let r = seq_ratio(keys1, &keys2);
            if cache.len() < 1024 {
                cache.insert(keys2, r);
            }
            r
        }
    } else {
        seq_ratio(keys1, &keys2)
    };
    key_ratio * 0.5 + seq_ratio(values1, &values2) * 0.5
}

fn compute_parent_stats(
    dom: &Dom,
    ctx: &OriginalCtx<'_>,
    parent_name: &str,
    parent: Option<NodeId>,
) -> ParentStats {
    match parent {
        Some(parent) => {
            let tag_ratio = str_ratio(parent_name, &dom.node(parent).tag);
            let candidate_parent_attrs = raw_attr_view(dom, parent);
            let parent_diff = dict_diff_precomputed(
                &ctx.parent_attr_keys,
                &ctx.parent_attr_values,
                &candidate_parent_attrs,
                None,
            );
            let mut checks = 2u32;
            let parent_text_ratio = ctx.parent_text.map(|pt| {
                checks += 1;
                str_ratio(pt, text_view(dom, parent))
            });
            (tag_ratio, parent_diff, parent_text_ratio, checks)
        }
        None => (0.0, 0.0, None, 0),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ScoreBreakdown {
    pub tag_match: f64,
    pub text_similarity: Option<f64>,
    pub attr_similarity: f64,
    pub special_attr_similarity: Option<f64>,
    pub path_similarity: f64,
    pub parent_tag_similarity: Option<f64>,
    pub parent_attr_similarity: Option<f64>,
    pub parent_text_similarity: Option<f64>,
    pub siblings_similarity: Option<f64>,
    pub total_checks: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RelocateCandidate {
    pub node_id: NodeId,
    pub tag: String,
    pub element_path: String,
    pub raw_score: f64,
    pub confidence: f64,
    pub breakdown: ScoreBreakdown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RelocateDecision {
    Adopted,
    Abstained,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RelocateReport {
    pub decision: RelocateDecision,
    pub threshold_percentage: i64,
    pub min_confidence: f64,
    pub selected: Vec<RelocateCandidate>,
    pub top_k: Vec<RelocateCandidate>,
    pub abstain_reason: Option<String>,
}

fn score_breakdown<'a>(
    dom: &'a Dom,
    ctx: &OriginalCtx<'a>,
    candidate: NodeId,
    caches: &mut ThreadCaches<'a>,
) -> (f64, ScoreBreakdown) {
    let node = dom.node(candidate);
    let mut score: f64 = 0.0;
    let mut checks: u32 = 0;

    let tag_match = if ctx.tag == node.tag { 1.0 } else { 0.0 };
    score += tag_match;
    checks += 1;

    let text_similarity = ctx.text.map(|text| {
        let r = str_ratio(text, text_view(dom, candidate));
        score += r;
        checks += 1;
        py_round2(r * 100.0) / 100.0
    });

    let candidate_attrs = cleaned_attr_view(dom, candidate);
    let attr_raw = dict_diff_precomputed(&ctx.attr_keys, &ctx.attr_values, &candidate_attrs, None);
    score += attr_raw;
    checks += 1;
    let attr_similarity = py_round2(attr_raw * 100.0) / 100.0;

    let special_attr_similarity = if ctx.special_attrs.is_empty() {
        None
    } else {
        let mut sum = 0.0;
        for &(attrib, value) in &ctx.special_attrs {
            let cand_val = view_lookup(&candidate_attrs, attrib).unwrap_or("");
            let r = str_ratio(value, cand_val);
            score += r;
            sum += r;
            checks += 1;
        }
        Some(py_round2((sum / ctx.special_attrs.len() as f64) * 100.0) / 100.0)
    };

    caches.path_scratch.clear();
    caches.path_scratch.push(node.tag.as_ref());
    let mut cur = element_parent(dom, candidate);
    while let Some(p) = cur {
        caches.path_scratch.push(dom.node(p).tag.as_ref());
        cur = element_parent(dom, p);
    }
    caches.path_scratch.reverse();
    let path_raw = seq_ratio(&ctx.path, &caches.path_scratch);
    score += path_raw;
    checks += 1;
    let path_similarity = py_round2(path_raw * 100.0) / 100.0;

    let mut parent_tag_similarity = None;
    let mut parent_attr_similarity = None;
    let mut parent_text_similarity = None;
    if let Some(parent_name) = ctx.parent_name {
        let parent = element_parent(dom, candidate);
        let (tag_ratio, parent_diff, parent_text_ratio, parent_checks) =
            compute_parent_stats(dom, ctx, parent_name, parent);
        if parent_checks > 0 {
            score += tag_ratio;
            score += parent_diff;
            if let Some(r) = parent_text_ratio {
                score += r;
            }
            checks += parent_checks;
            parent_tag_similarity = Some(py_round2(tag_ratio * 100.0) / 100.0);
            parent_attr_similarity = Some(py_round2(parent_diff * 100.0) / 100.0);
            parent_text_similarity = parent_text_ratio.map(|r| py_round2(r * 100.0) / 100.0);
        }
    }

    let mut siblings_similarity = None;
    if let Some(siblings) = ctx.siblings.as_deref() {
        if !siblings.is_empty() {
            candidate_siblings_into(dom, candidate, &mut caches.scratch);
            let ratio = if siblings == caches.scratch.as_slice() {
                1.0
            } else {
                seq_ratio(siblings, &caches.scratch)
            };
            score += ratio;
            checks += 1;
            siblings_similarity = Some(py_round2(ratio * 100.0) / 100.0);
        }
    }

    let raw_score = py_round2((score / checks as f64) * 100.0);
    (
        raw_score,
        ScoreBreakdown {
            tag_match,
            text_similarity,
            attr_similarity,
            special_attr_similarity,
            path_similarity,
            parent_tag_similarity,
            parent_attr_similarity,
            parent_text_similarity,
            siblings_similarity,
            total_checks: checks,
        },
    )
}

/// Calibrate raw percentage score into `[0.0, 1.0]` probability-like confidence
/// accounting for margin over the runner-up candidate and tag-match stability.
#[inline]
fn calibrate_confidence(
    raw_score: f64,
    second_distinct_score: Option<f64>,
    breakdown: &ScoreBreakdown,
) -> f64 {
    let base = (raw_score / 100.0).clamp(0.0, 1.0);
    let margin_factor = match second_distinct_score {
        Some(second) if raw_score < 85.0 => {
            let margin = ((raw_score - second).max(0.0) / 8.0).min(1.0);
            0.80 + 0.20 * margin
        }
        _ => 1.0,
    };
    // Penalize tag mismatches when text similarity is also weak (common false-positive mode).
    let anchor_factor =
        if breakdown.tag_match < 0.5 && breakdown.text_similarity.unwrap_or(0.0) < 0.65 {
            0.75
        } else {
            1.0
        };
    let calibrated = (base * margin_factor * anchor_factor).clamp(0.0, 1.0);
    (calibrated * 10_000.0).round() / 10_000.0
}

/// Calibrated relocation returning top-k candidates, per-feature score breakdowns,
/// and explicit abstention when candidates fall below `percentage` or `min_confidence`.
pub fn relocate_with_report(
    dom: &Dom,
    scope: NodeId,
    original: &ElementDict,
    percentage: i64,
    top_k: usize,
    min_confidence: f64,
) -> RelocateReport {
    let candidates = relocation_candidates(dom, scope);
    if candidates.is_empty() {
        return RelocateReport {
            decision: RelocateDecision::Abstained,
            threshold_percentage: percentage,
            min_confidence,
            selected: Vec::new(),
            top_k: Vec::new(),
            abstain_reason: Some("no candidate elements under scope".to_string()),
        };
    }

    let ctx = OriginalCtx::new(original);
    let scores = relocation_scores(dom, &ctx, &candidates);

    let mut ranked: Vec<(NodeId, f64)> = candidates.into_iter().zip(scores).collect();
    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });

    let highest = ranked[0].1;
    let second_distinct = ranked.iter().map(|(_, s)| *s).find(|&s| s < highest);
    let mut caches = ThreadCaches::default();
    let mut describe = |node_id: NodeId| {
        let (raw_score, breakdown) = score_breakdown(dom, &ctx, node_id, &mut caches);
        let confidence = calibrate_confidence(raw_score, second_distinct, &breakdown);
        RelocateCandidate {
            node_id,
            tag: dom.node(node_id).tag.to_string(),
            element_path: dom.element_path(node_id),
            raw_score,
            confidence,
            breakdown,
        }
    };
    let k = top_k.max(1).min(ranked.len());
    let top_candidates: Vec<RelocateCandidate> = ranked
        .iter()
        .take(k)
        .map(|&(node_id, _)| describe(node_id))
        .collect();
    // `relocate` returns every element tied at the top score, however many;
    // the report must adopt the same set even when it exceeds `top_k`.
    let tied: Vec<NodeId> = ranked
        .iter()
        .take_while(|(_, score)| *score == highest)
        .map(|&(node_id, _)| node_id)
        .collect();

    let best_conf = top_candidates.first().map(|c| c.confidence).unwrap_or(0.0);
    if highest < percentage as f64 {
        RelocateReport {
            decision: RelocateDecision::Abstained,
            threshold_percentage: percentage,
            min_confidence,
            selected: Vec::new(),
            top_k: top_candidates,
            abstain_reason: Some(format!(
                "best score {highest:.2} is below threshold {percentage}"
            )),
        }
    } else if best_conf < min_confidence {
        RelocateReport {
            decision: RelocateDecision::Abstained,
            threshold_percentage: percentage,
            min_confidence,
            selected: Vec::new(),
            top_k: top_candidates,
            abstain_reason: Some(format!(
                "calibrated confidence {best_conf:.4} is below min_confidence {min_confidence:.4}"
            )),
        }
    } else {
        let selected: Vec<RelocateCandidate> = tied
            .into_iter()
            .map(|node_id| {
                top_candidates
                    .iter()
                    .find(|c| c.node_id == node_id)
                    .cloned()
                    .unwrap_or_else(|| describe(node_id))
            })
            .collect();
        RelocateReport {
            decision: RelocateDecision::Adopted,
            threshold_percentage: percentage,
            min_confidence,
            selected,
            top_k: top_candidates,
            abstain_reason: None,
        }
    }
}

#[cfg(test)]
mod confidence_tests {
    use super::*;
    use crate::audit::{append_audit_log, read_audit_log, RelocateAuditEntry};
    use crate::dict::element_to_dict;
    use rustscrapling_dom::html5_backend::{parse_html, Html5Options};

    #[test]
    fn relocate_with_report_adopts_and_abstains_with_audit_log() {
        let before = parse_html(
            "<html><body><div id='shop'><span class='price' data-sku='A1'>¥24,800</span></div></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let orig_node = before
            .descendants_or_self(before.root)
            .into_iter()
            .find(|&n| before.node(n).tag == "span")
            .unwrap();
        let dict = element_to_dict(&before, orig_node);

        let after_ok = parse_html(
            "<html><body><section id='shop'><span class='sale-price' data-sku='A1'>¥24,800</span><p>Other</p></section></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let root_ok = after_ok.document_element().unwrap();
        let rep_ok = relocate_with_report(&after_ok, root_ok, &dict, 40, 3, 0.5);
        assert_eq!(rep_ok.decision, RelocateDecision::Adopted);
        assert_eq!(rep_ok.selected.len(), 1);
        assert_eq!(rep_ok.selected[0].tag, "span");
        assert!(rep_ok.selected[0].confidence >= 0.5);

        let after_missing = parse_html(
            "<html><body><main><footer>Copyright 2026</footer></main></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let root_miss = after_missing.document_element().unwrap();
        let rep_miss = relocate_with_report(&after_missing, root_miss, &dict, 60, 3, 0.6);
        assert_eq!(rep_miss.decision, RelocateDecision::Abstained);
        assert!(rep_miss.selected.is_empty());
        assert!(rep_miss.abstain_reason.is_some());

        let tmp = std::env::temp_dir().join("rustscrapling_neon_audit_test.jsonl");
        let _ = std::fs::remove_file(&tmp);
        let entry = RelocateAuditEntry {
            timestamp_unix_ms: RelocateAuditEntry::now_unix_ms(),
            target_id: "price_a1".into(),
            url: Some("https://shop.example.jp".into()),
            decision: rep_miss.decision,
            threshold_percentage: rep_miss.threshold_percentage,
            min_confidence: rep_miss.min_confidence,
            abstain_reason: rep_miss.abstain_reason.clone(),
            selected_paths: vec![],
            top_k: rep_miss.top_k.clone(),
        };
        append_audit_log(&tmp, &entry).unwrap();
        let read_back = read_audit_log(&tmp).unwrap();
        assert_eq!(read_back.len(), 1);
        assert_eq!(read_back[0].decision, RelocateDecision::Abstained);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn the_report_adopts_every_tie_that_relocate_returns() {
        let items: String = (0..12).map(|_| "<li class='item'>Same</li>").collect();
        let before = parse_html(
            &format!("<html><body><ul>{items}</ul></body></html>"),
            &Html5Options::default(),
        )
        .unwrap();
        let first_li = before
            .descendants_or_self(before.root)
            .into_iter()
            .find(|&n| before.node(n).tag == "li")
            .unwrap();
        let dict = element_to_dict(&before, first_li);
        let root = before.document_element().unwrap();

        let expected = relocate(&before, root, &dict, 0);
        assert_eq!(expected.len(), 12);
        let report = relocate_with_report(&before, root, &dict, 0, 5, 0.0);
        assert_eq!(report.decision, RelocateDecision::Adopted);
        assert_eq!(report.top_k.len(), 5);
        let adopted: Vec<NodeId> = report.selected.iter().map(|c| c.node_id).collect();
        assert_eq!(adopted, expected);
    }

    #[test]
    fn breakdown_scores_equal_the_cached_relocate_scores() {
        let before = parse_html(
            "<html><body><div id='shop'><span class='price' data-sku='A1'>¥24,800</span></div></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let orig = before
            .descendants_or_self(before.root)
            .into_iter()
            .find(|&n| before.node(n).tag == "span")
            .unwrap();
        let dict = element_to_dict(&before, orig);
        let after = parse_html(
            "<html><body><section id='shop'><ul><li class='p'>1</li><li class='price'>¥24,800</li>\
             <!-- c --><li>x</li></ul><span class='sale-price' data-sku='A1'>¥24,800</span></section></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let root = after.document_element().unwrap();
        let ctx = OriginalCtx::new(&dict);
        let candidates = relocation_candidates(&after, root);
        let cached = relocation_scores(&after, &ctx, &candidates);
        let mut caches = ThreadCaches::default();
        for (&node, &score) in candidates.iter().zip(&cached) {
            let (raw, _) = score_breakdown(&after, &ctx, node, &mut caches);
            assert_eq!(raw, score, "node {node}");
        }
    }
}
