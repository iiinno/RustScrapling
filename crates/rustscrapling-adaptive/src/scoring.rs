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
use std::hash::{BuildHasherDefault, Hasher};

use rayon::prelude::*;
use rustscrapling_dom::{Dom, NodeId, NodeKind};
use rustscrapling_select::text_search::clean_spaces;

/// Fast non-cryptographic hasher (FxHash) for internal per-sweep memoization
/// tables where keys are short DOM tag/attribute slices and `NodeId`s.
#[derive(Default)]
struct FxHasher {
    hash: u64,
}

impl FxHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    fn add_to_hash(&mut self, i: u64) {
        self.hash = (self.hash.rotate_left(5) ^ i).wrapping_mul(Self::K);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let v = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
            self.add_to_hash(v);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let v = u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as u64;
            self.add_to_hash(v);
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            let v = u16::from_ne_bytes(bytes[..2].try_into().unwrap()) as u64;
            self.add_to_hash(v);
            bytes = &bytes[2..];
        }
        if let Some(&b) = bytes.first() {
            self.add_to_hash(b as u64);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add_to_hash(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add_to_hash(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

use crate::dict::{py_strip, ElementDict, SibTag};
use crate::seqmatch::{
    py_round2, real_quick_ratio_len, seq_ratio, seq_ratio_with_scratch, str_ratio,
    str_ratio_with_scratch, SeqMatchScratch,
};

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
    has_siblings: bool,
    uniform_sibling_tag: Option<SibRef<'a>>,
    base_checks: u32,
    parent_checks_when_present: u32,
}

/// Thread-local memoization and reusable scratch buffers for a `relocate`
/// sweep. Each rayon worker owns its own `ThreadCaches` (zero lock contention).
/// Every cached value is a pure function of its key and the fixed original dict,
/// and components are added in the exact original order so scores stay
/// bit-identical to the uncached computation.
#[derive(Default)]
struct ThreadCaches<'a> {
    /// Parent stage components by candidate-parent node:
    /// (tag ratio, attributes dict diff, parent text ratio, checks).
    parents: FxHashMap<Option<NodeId>, ParentStats>,
    /// Per-parent `(total_elem_and_comment_children, matching_uniform_tag_children)`
    /// turning uniform sibling ratio checks from O(M^2) into O(M).
    uniform_parents: FxHashMap<NodeId, UniformParentSummary>,
    /// Siblings ratio by the candidate's sibling list.
    siblings: FxHashMap<Vec<SibRef<'a>>, f64>,
    /// Path similarity ratio keyed by candidate root-to-element tag path.
    path_ratios: FxHashMap<smallvec::SmallVec<[&'a str; 12]>, f64>,
    /// Attribute key sequence ratio keyed by candidate cleaned attribute names.
    attr_key_ratios: FxHashMap<StrSliceVec<'a>, f64>,
    /// Bounded cache of repeated `str_ratio` pairs (e.g., repeated class/text values)
    /// so identical short attribute/text comparisons are computed once per worker.
    str_ratios: FxHashMap<(&'a str, &'a str), f64>,
    scratch: Vec<SibRef<'a>>,
    path_scratch: smallvec::SmallVec<[&'a str; 12]>,
    attr_keys_scratch: StrSliceVec<'a>,
    attr_vals_scratch: StrSliceVec<'a>,
    parent_attr_keys_scratch: StrSliceVec<'a>,
    parent_attr_vals_scratch: StrSliceVec<'a>,
    seq: SeqMatchScratch,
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
    uniform_parents: &mut FxHashMap<NodeId, UniformParentSummary>,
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

/// Look up a cleaned attribute value directly on the DOM node without
/// materializing a temporary `AttrView` (returns `""` if missing or blank).
#[inline]
fn cleaned_attr_lookup<'a>(dom: &'a Dom, id: NodeId, key: &str) -> &'a str {
    for (k, v) in &dom.node(id).attrs {
        if k.as_ref() == key {
            let stripped = py_strip(v);
            if !stripped.is_empty() {
                return stripped;
            }
        }
    }
    ""
}

/// Populate `keys_out` and `vals_out` with the candidate's cleaned attributes
/// in a single pass, reusing caller-owned scratch buffers.
#[inline]
fn cleaned_attrs_into<'a>(
    dom: &'a Dom,
    id: NodeId,
    keys_out: &mut StrSliceVec<'a>,
    vals_out: &mut StrSliceVec<'a>,
) {
    keys_out.clear();
    vals_out.clear();
    for (k, v) in &dom.node(id).attrs {
        let stripped = py_strip(v);
        if !stripped.is_empty() {
            keys_out.push(k.as_ref());
            vals_out.push(stripped);
        }
    }
}

#[inline]
fn raw_attrs_into<'a>(
    dom: &'a Dom,
    id: NodeId,
    keys_out: &mut StrSliceVec<'a>,
    vals_out: &mut StrSliceVec<'a>,
) {
    keys_out.clear();
    vals_out.clear();
    for (k, v) in &dom.node(id).attrs {
        keys_out.push(k.as_ref());
        vals_out.push(v.as_str());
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
            &mut caches.seq,
            use_cache,
        );
        checks += 1;
    }

    cleaned_attrs_into(
        dom,
        candidate,
        &mut caches.attr_keys_scratch,
        &mut caches.attr_vals_scratch,
    );
    score += dict_diff_slices(
        &ctx.attr_keys,
        &ctx.attr_values,
        &caches.attr_keys_scratch,
        &caches.attr_vals_scratch,
        use_cache.then_some(&mut caches.attr_key_ratios),
        &mut caches.seq,
    );
    checks += 1;

    for &(attrib, value) in &ctx.special_attrs {
        let cand_val = caches
            .attr_keys_scratch
            .iter()
            .position(|&k| k == attrib)
            .map(|idx| caches.attr_vals_scratch[idx])
            .unwrap_or("");
        score += cached_str_ratio(
            value,
            cand_val,
            &mut caches.str_ratios,
            &mut caches.seq,
            use_cache,
        );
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
    let path_ratio = if ctx.path.as_slice() == caches.path_scratch.as_slice() {
        1.0
    } else if use_cache {
        if let Some(&r) = caches.path_ratios.get(&caches.path_scratch) {
            r
        } else {
            let r = seq_ratio_with_scratch(&ctx.path, &caches.path_scratch, &mut caches.seq);
            if caches.path_ratios.len() < 1024 {
                caches.path_ratios.insert(caches.path_scratch.clone(), r);
            }
            r
        }
    } else {
        seq_ratio_with_scratch(&ctx.path, &caches.path_scratch, &mut caches.seq)
    };
    score += path_ratio;
    checks += 1;

    if let Some(parent_name) = ctx.parent_name {
        let parent = element_parent(dom, candidate);
        let (tag_ratio, parent_diff, parent_text_ratio, parent_checks) = if use_cache {
            if let Some(&stats) = caches.parents.get(&parent) {
                stats
            } else {
                let stats = compute_parent_stats(dom, ctx, parent_name, parent, caches);
                caches.parents.insert(parent, stats);
                stats
            }
        } else {
            compute_parent_stats(dom, ctx, parent_name, parent, caches)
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
                            let r =
                                seq_ratio_with_scratch(siblings, &caches.scratch, &mut caches.seq);
                            if caches.scratch.len() <= 64 {
                                caches.siblings.insert(caches.scratch.clone(), r);
                            }
                            r
                        }
                    } else {
                        seq_ratio_with_scratch(siblings, &caches.scratch, &mut caches.seq)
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

/// Exact branch-and-bound scoring for `relocate` during a pre-order DFS.
/// Evaluates cheap / cached checks first to prune candidates that cannot
/// possibly reach `best_score`, and whenever a candidate survives, sums all
/// components in the exact original order so the rounded score is bit-identical
/// to `score_inner`.
#[allow(clippy::too_many_arguments)]
fn score_candidate_bounded<'a>(
    dom: &'a Dom,
    ctx: &OriginalCtx<'a>,
    candidate: NodeId,
    parent: Option<NodeId>,
    path: &[&'a str],
    lazy_parent_stats: &mut Option<ParentStats>,
    lazy_uniform_summary: &mut Option<UniformParentSummary>,
    last_child_path_ratio: &mut Option<(&'a str, f64)>,
    total_checks: u32,
    max_allowed_loss: f64,
    caches: &mut ThreadCaches<'a>,
) -> Option<f64> {
    let node = dom.node(candidate);
    let mut loss = 0.0f64;

    // 1. Tag match (O(1)).
    let tag_match = if ctx.tag == node.tag { 1.0 } else { 0.0 };
    loss += 1.0 - tag_match;
    if loss > max_allowed_loss {
        return None;
    }

    // 2. Path similarity (incremental DFS stack — no ancestor walk or reverse).
    let path_ratio = if let Some((cached_tag, cached_ratio)) = *last_child_path_ratio {
        if cached_tag == node.tag.as_ref() {
            cached_ratio
        } else {
            let r = if ctx.path.as_slice() == path {
                1.0
            } else if let Some(&r) = caches.path_ratios.get(path) {
                r
            } else {
                let r = seq_ratio_with_scratch(&ctx.path, path, &mut caches.seq);
                if caches.path_ratios.len() < 1024 {
                    caches.path_ratios.insert(path.iter().copied().collect(), r);
                }
                r
            };
            *last_child_path_ratio = Some((node.tag.as_ref(), r));
            r
        }
    } else {
        let r = if ctx.path.as_slice() == path {
            1.0
        } else if let Some(&r) = caches.path_ratios.get(path) {
            r
        } else {
            let r = seq_ratio_with_scratch(&ctx.path, path, &mut caches.seq);
            if caches.path_ratios.len() < 1024 {
                caches.path_ratios.insert(path.iter().copied().collect(), r);
            }
            r
        };
        *last_child_path_ratio = Some((node.tag.as_ref(), r));
        r
    };
    loss += 1.0 - path_ratio;
    if loss > max_allowed_loss {
        return None;
    }

    // 3. Special attributes (class, id, href, src) — directly from node.attrs,
    //    cached in `str_ratios`.
    let mut special_ratios = smallvec::SmallVec::<[f64; 4]>::new();
    for &(attrib, value) in &ctx.special_attrs {
        let cand_val = cleaned_attr_lookup(dom, candidate, attrib);
        let r = if value == cand_val {
            1.0
        } else if value.is_empty() || cand_val.is_empty() {
            0.0
        } else if value.is_ascii()
            && cand_val.is_ascii()
            && loss + (1.0 - real_quick_ratio_len(value.len(), cand_val.len())) > max_allowed_loss
        {
            return None;
        } else {
            cached_str_ratio(
                value,
                cand_val,
                &mut caches.str_ratios,
                &mut caches.seq,
                true,
            )
        };
        loss += 1.0 - r;
        if loss > max_allowed_loss {
            return None;
        }
        special_ratios.push(r);
    }

    // 4. Parent stats — lazily computed at most once per parent node in DFS.
    let (parent_tag_ratio, parent_diff, parent_text_ratio, parent_checks) =
        if let Some(parent_name) = ctx.parent_name {
            if parent.is_some() {
                let stats = match *lazy_parent_stats {
                    Some(s) => s,
                    None => {
                        let s = compute_parent_stats(dom, ctx, parent_name, parent, caches);
                        *lazy_parent_stats = Some(s);
                        s
                    }
                };
                loss += (1.0 - stats.0) + (1.0 - stats.1);
                if let Some(r) = stats.2 {
                    loss += 1.0 - r;
                }
                if loss > max_allowed_loss {
                    return None;
                }
                stats
            } else {
                (0.0, 0.0, None, 0)
            }
        } else {
            (0.0, 0.0, None, 0)
        };

    // 5. Uniform sibling fast-path (O(1) per child, lazy per-parent summary).
    let mut sib_ratio: Option<f64> = None;
    if let (Some(siblings), Some(orig_tag)) = (ctx.siblings.as_deref(), ctx.uniform_sibling_tag) {
        if !siblings.is_empty() {
            let ratio_opt = match parent {
                None => Some(0.0),
                Some(p) => {
                    let (total, matching) = match *lazy_uniform_summary {
                        Some(s) => s,
                        None => {
                            let s = summarize_uniform_parent(dom, p, orig_tag);
                            *lazy_uniform_summary = Some(s);
                            s
                        }
                    };
                    let self_is_sibling_kind =
                        matches!(node.kind, NodeKind::Element | NodeKind::Comment);
                    let self_matches = match node.kind {
                        NodeKind::Element => SibRef::Tag(node.tag.as_ref()) == orig_tag,
                        NodeKind::Comment => SibRef::Other == orig_tag,
                        _ => false,
                    };
                    let sibling_count = total - usize::from(self_is_sibling_kind);
                    let matching_siblings = matching - usize::from(self_matches);
                    if matching_siblings == 0 {
                        Some(0.0)
                    } else if matching_siblings == sibling_count && sibling_count == siblings.len()
                    {
                        Some(1.0)
                    } else {
                        None
                    }
                }
            };
            if let Some(r) = ratio_opt {
                loss += 1.0 - r;
                if loss > max_allowed_loss {
                    return None;
                }
                sib_ratio = Some(r);
            }
        }
    }

    // 6. Attributes dict diff (key ratio first, with early prune before values).
    cleaned_attrs_into(
        dom,
        candidate,
        &mut caches.attr_keys_scratch,
        &mut caches.attr_vals_scratch,
    );
    let key_ratio = if ctx.attr_keys.as_slice() == caches.attr_keys_scratch.as_slice() {
        1.0
    } else if let Some(&r) = caches.attr_key_ratios.get(&caches.attr_keys_scratch) {
        r
    } else {
        let r = seq_ratio_with_scratch(&ctx.attr_keys, &caches.attr_keys_scratch, &mut caches.seq);
        if caches.attr_key_ratios.len() < 1024 {
            caches
                .attr_key_ratios
                .insert(caches.attr_keys_scratch.clone(), r);
        }
        r
    };
    let key_loss = 0.5 * (1.0 - key_ratio);
    if loss + key_loss > max_allowed_loss {
        return None;
    }
    let val_rqr = real_quick_ratio_len(ctx.attr_values.len(), caches.attr_vals_scratch.len());
    if loss + key_loss + 0.5 * (1.0 - val_rqr) > max_allowed_loss {
        return None;
    }
    let val_ratio =
        seq_ratio_with_scratch(&ctx.attr_values, &caches.attr_vals_scratch, &mut caches.seq);
    let attr_diff = key_ratio * 0.5 + val_ratio * 0.5;
    loss += 1.0 - attr_diff;
    if loss > max_allowed_loss {
        return None;
    }

    // 7. Element text similarity (with ASCII length-bound pruning).
    let text_ratio = if let Some(text) = ctx.text {
        let cand_text = text_view(dom, candidate);
        let r = if text == cand_text {
            1.0
        } else if text.is_empty() || cand_text.is_empty() {
            0.0
        } else if text.is_ascii()
            && cand_text.is_ascii()
            && loss + (1.0 - real_quick_ratio_len(text.len(), cand_text.len())) > max_allowed_loss
        {
            return None;
        } else {
            cached_str_ratio(
                text,
                cand_text,
                &mut caches.str_ratios,
                &mut caches.seq,
                true,
            )
        };
        loss += 1.0 - r;
        if loss > max_allowed_loss {
            return None;
        }
        Some(r)
    } else {
        None
    };

    // 8. Non-uniform siblings (deferred to last, with length-bound pruning).
    if ctx.has_siblings && sib_ratio.is_none() {
        let siblings = ctx.siblings.as_deref().unwrap();
        candidate_siblings_into(dom, candidate, &mut caches.scratch);
        let r = if siblings == caches.scratch.as_slice() {
            1.0
        } else {
            let rqr = real_quick_ratio_len(siblings.len(), caches.scratch.len());
            if loss + (1.0 - rqr) > max_allowed_loss {
                return None;
            }
            if let Some(&cached_r) = caches.siblings.get(caches.scratch.as_slice()) {
                cached_r
            } else {
                let r = seq_ratio_with_scratch(siblings, &caches.scratch, &mut caches.seq);
                if caches.scratch.len() <= 64 {
                    caches.siblings.insert(caches.scratch.clone(), r);
                }
                r
            }
        };
        loss += 1.0 - r;
        if loss > max_allowed_loss {
            return None;
        }
        sib_ratio = Some(r);
    }

    // Reconstruct `score` in the exact original addition order so floating-point
    // rounding is bit-identical to `score_inner`.
    let mut score = tag_match;
    if let Some(r) = text_ratio {
        score += r;
    }
    score += attr_diff;
    for &r in &special_ratios {
        score += r;
    }
    score += path_ratio;
    if parent_checks > 0 {
        score += parent_tag_ratio;
        score += parent_diff;
        if let Some(r) = parent_text_ratio {
            score += r;
        }
    }
    if let Some(r) = sib_ratio {
        score += r;
    }

    Some(py_round2((score / total_checks as f64) * 100.0))
}

/// Port of `Selector.relocate`: score every element below `scope` using
/// pre-order DFS with exact branch-and-bound pruning, and return all elements
/// tied at the highest score when that score reaches `percentage`.
pub fn relocate(dom: &Dom, scope: NodeId, original: &ElementDict, percentage: i64) -> Vec<NodeId> {
    if percentage > 100 {
        return Vec::new();
    }
    let ctx = OriginalCtx::new(original);
    let mut caches = ThreadCaches::default();

    // Initialize incremental root-to-scope tag path.
    let mut path_stack: smallvec::SmallVec<[&str; 12]> = smallvec::SmallVec::new();
    let scope_is_elem = dom.node(scope).kind == NodeKind::Element;
    if scope_is_elem {
        path_stack.push(dom.node(scope).tag.as_ref());
    }
    let mut cur = element_parent(dom, scope);
    while let Some(p) = cur {
        path_stack.push(dom.node(p).tag.as_ref());
        cur = element_parent(dom, p);
    }
    path_stack.reverse();

    let mut best_score: f64 = if percentage > 0 {
        percentage as f64
    } else {
        0.0
    };
    let mut best_nodes: Vec<NodeId> = Vec::new();

    #[allow(clippy::too_many_arguments)]
    fn dfs<'a>(
        dom: &'a Dom,
        ctx: &OriginalCtx<'a>,
        container: NodeId,
        parent_for_children: Option<NodeId>,
        path_stack: &mut smallvec::SmallVec<[&'a str; 12]>,
        best_score: &mut f64,
        best_nodes: &mut Vec<NodeId>,
        caches: &mut ThreadCaches<'a>,
    ) {
        let mut lazy_parent_stats: Option<ParentStats> = None;
        let mut lazy_uniform_summary: Option<UniformParentSummary> = None;
        let mut last_child_path_ratio: Option<(&'a str, f64)> = None;
        let total_checks = ctx.base_checks
            + if parent_for_children.is_some() {
                ctx.parent_checks_when_present
            } else {
                0
            };
        let mut cached_best = *best_score;
        let mut max_allowed_loss = if cached_best > 0.0 {
            (total_checks as f64) * (1.0 - (cached_best - 0.005) / 100.0) + 1e-9
        } else {
            f64::INFINITY
        };

        for &child in dom.children(container) {
            let child_node = dom.node(child);
            if child_node.is_element() {
                if *best_score != cached_best {
                    cached_best = *best_score;
                    max_allowed_loss = if cached_best > 0.0 {
                        (total_checks as f64) * (1.0 - (cached_best - 0.005) / 100.0) + 1e-9
                    } else {
                        f64::INFINITY
                    };
                }
                path_stack.push(child_node.tag.as_ref());
                // Fast tag-mismatch prune before calling score_candidate_bounded.
                if ctx.tag == child_node.tag || 1.0 <= max_allowed_loss {
                    if let Some(score) = score_candidate_bounded(
                        dom,
                        ctx,
                        child,
                        parent_for_children,
                        path_stack.as_slice(),
                        &mut lazy_parent_stats,
                        &mut lazy_uniform_summary,
                        &mut last_child_path_ratio,
                        total_checks,
                        max_allowed_loss,
                        caches,
                    ) {
                        if score > *best_score {
                            *best_score = score;
                            best_nodes.clear();
                            best_nodes.push(child);
                        } else if score == *best_score {
                            best_nodes.push(child);
                        }
                    }
                }
                if !child_node.children.is_empty() {
                    dfs(
                        dom,
                        ctx,
                        child,
                        Some(child),
                        path_stack,
                        best_score,
                        best_nodes,
                        caches,
                    );
                }
                path_stack.pop();
            } else if child_node.kind == NodeKind::Document {
                let mut empty_path = smallvec::SmallVec::new();
                dfs(
                    dom,
                    ctx,
                    child,
                    None,
                    &mut empty_path,
                    best_score,
                    best_nodes,
                    caches,
                );
            }
        }
    }

    dfs(
        dom,
        &ctx,
        scope,
        scope_is_elem.then_some(scope),
        &mut path_stack,
        &mut best_score,
        &mut best_nodes,
        &mut caches,
    );
    best_nodes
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
/// Reuses exact SequenceMatcher ratios and scratch buffers, and applies exact
/// early-accept / early-reject bounds without changing rounding or check counts.
#[allow(clippy::too_many_arguments)]
fn are_alike<'a>(
    dom: &'a Dom,
    original_attributes: &AttrView<'a>,
    original_text: Option<&str>,
    candidate: NodeId,
    ignore_attributes: &[&str],
    similarity_threshold: f64,
    ratios: &mut FxHashMap<(&'a str, &'a str), f64>,
    seq: &mut SeqMatchScratch,
) -> bool {
    let cand_raw_attrs = &dom.node(candidate).attrs;
    let cand_attr_count = if ignore_attributes.is_empty() {
        cand_raw_attrs.len()
    } else {
        cand_raw_attrs
            .iter()
            .filter(|(k, _)| !ignore_attributes.contains(&k.as_ref()))
            .count()
    };

    let attr_checks = if !original_attributes.is_empty() {
        original_attributes.len().max(cand_attr_count)
    } else if cand_attr_count == 0 {
        1
    } else {
        0
    };
    let text_checks = usize::from(original_text.is_some());
    let total_checks = attr_checks + text_checks;
    if total_checks == 0 {
        return false;
    }
    let total_checks_f = total_checks as f64;

    let mut score: f64 = 0.0;
    if !original_attributes.is_empty() {
        let n_orig = original_attributes.len();
        for (idx, &(k, v)) in original_attributes.iter().enumerate() {
            let candidate_value = cand_raw_attrs
                .iter()
                .find(|(ck, _)| ck.as_ref() == k)
                .map(|(_, cv)| cv.as_str())
                .unwrap_or("");
            let r = if v == candidate_value {
                1.0
            } else if v.is_empty() || candidate_value.is_empty() {
                0.0
            } else if let Some(&cached) = ratios.get(&(v, candidate_value)) {
                cached
            } else {
                let r = str_ratio_with_scratch(v, candidate_value, seq);
                if ratios.len() < 4096 {
                    ratios.insert((v, candidate_value), r);
                }
                r
            };
            score += r;

            let remaining = (n_orig - 1 - idx) + text_checks;
            if remaining > 0 {
                // Early accept: future ratios are >= 0.0.
                if py_round2(score / total_checks_f) >= similarity_threshold {
                    return true;
                }
                // Early reject: future ratios are <= 1.0.
                if py_round2((score + remaining as f64 + 1e-12) / total_checks_f)
                    < similarity_threshold
                {
                    return false;
                }
            }
        }
    } else if cand_attr_count == 0 {
        score += 1.0;
        if text_checks > 0 && py_round2(score / total_checks_f) >= similarity_threshold {
            return true;
        }
    }

    if let Some(orig_text) = original_text {
        let candidate_text = clean_spaces(dom.text(candidate).unwrap_or(""));
        score += str_ratio_with_scratch(orig_text, &candidate_text, seq);
    }

    py_round2(score / total_checks_f) >= similarity_threshold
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
    // root. Walking down to `depth` prunes all deeper subtrees and also
    // prunes subtrees whose grandparent or parent tag cannot match.
    let target_tag = dom.node(node).tag.as_ref();
    let parent_tag = element_parent(dom, node).map(|p| dom.node(p).tag.as_ref());
    let grandparent_tag = element_parent(dom, node)
        .and_then(|p| element_parent(dom, p))
        .map(|gp| dom.node(gp).tag.as_ref());

    let Some(root) = dom.document_element() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut ratios = FxHashMap::default();
    let mut seq = SeqMatchScratch::default();

    #[expect(clippy::too_many_arguments)]
    fn walk_depth<'a>(
        dom: &'a Dom,
        cur: NodeId,
        cur_depth: usize,
        target_depth: usize,
        node: NodeId,
        target_tag: &str,
        parent_tag: Option<&str>,
        grandparent_tag: Option<&str>,
        target_attrs: &AttrView<'a>,
        original_text: Option<&str>,
        ignore_attributes: &[&str],
        similarity_threshold: f64,
        ratios: &mut FxHashMap<(&'a str, &'a str), f64>,
        seq: &mut SeqMatchScratch,
        out: &mut Vec<NodeId>,
    ) {
        let cur_node = dom.node(cur);
        if cur_depth == target_depth {
            if cur != node
                && cur_node.tag == target_tag
                && are_alike(
                    dom,
                    target_attrs,
                    original_text,
                    cur,
                    ignore_attributes,
                    similarity_threshold,
                    ratios,
                    seq,
                )
            {
                out.push(cur);
            }
            return;
        }
        // Early ancestor tag pruning: grandparent is at `target_depth - 2`,
        // parent is at `target_depth - 1`.
        if target_depth >= 2 && cur_depth == target_depth - 2 {
            if let Some(gp) = grandparent_tag {
                if cur_node.tag != gp {
                    return;
                }
            }
        } else if target_depth >= 1 && cur_depth == target_depth - 1 {
            if let Some(p) = parent_tag {
                if cur_node.tag != p {
                    return;
                }
            }
        }
        for &child in &cur_node.children {
            if dom.node(child).is_element() {
                walk_depth(
                    dom,
                    child,
                    cur_depth + 1,
                    target_depth,
                    node,
                    target_tag,
                    parent_tag,
                    grandparent_tag,
                    target_attrs,
                    original_text,
                    ignore_attributes,
                    similarity_threshold,
                    ratios,
                    seq,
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
        node,
        target_tag,
        parent_tag,
        grandparent_tag,
        &target_attrs,
        original_text.as_deref(),
        ignore_attributes,
        similarity_threshold,
        &mut ratios,
        &mut seq,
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
        let has_siblings = siblings.as_deref().is_some_and(|s| !s.is_empty());
        let uniform_sibling_tag = uniform_tag(siblings.as_deref());
        let text = truthy(&original.text);
        let parent_name = truthy(&original.parent_name);
        let parent_text = truthy(&original.parent_text);
        let base_checks = 1
            + u32::from(text.is_some())
            + 1
            + special_attrs.len() as u32
            + 1
            + u32::from(has_siblings);
        let parent_checks_when_present = if parent_name.is_some() {
            2 + u32::from(parent_text.is_some())
        } else {
            0
        };
        Self {
            tag: original.tag.as_str(),
            text,
            attr_keys,
            attr_values,
            special_attrs,
            path,
            parent_name,
            parent_attr_keys,
            parent_attr_values,
            parent_text,
            siblings,
            has_siblings,
            uniform_sibling_tag,
            base_checks,
            parent_checks_when_present,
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
    cache: &mut FxHashMap<(&'a str, &'a str), f64>,
    seq: &mut SeqMatchScratch,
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
        let r = str_ratio_with_scratch(a, b, seq);
        if cache.len() < 4096 {
            cache.insert((a, b), r);
        }
        r
    } else {
        str_ratio_with_scratch(a, b, seq)
    }
}

fn dict_diff_slices<'a>(
    keys1: &[&str],
    values1: &[&str],
    keys2: &[&'a str],
    values2: &[&'a str],
    key_cache: Option<&mut FxHashMap<StrSliceVec<'a>, f64>>,
    seq: &mut SeqMatchScratch,
) -> f64 {
    let key_ratio = if keys1 == keys2 {
        1.0
    } else if let Some(cache) = key_cache {
        if let Some(&r) = cache.get(keys2) {
            r
        } else {
            let r = seq_ratio_with_scratch(keys1, keys2, seq);
            if cache.len() < 1024 {
                cache.insert(keys2.iter().copied().collect(), r);
            }
            r
        }
    } else {
        seq_ratio_with_scratch(keys1, keys2, seq)
    };
    key_ratio * 0.5 + seq_ratio_with_scratch(values1, values2, seq) * 0.5
}

fn compute_parent_stats<'a>(
    dom: &'a Dom,
    ctx: &OriginalCtx<'a>,
    parent_name: &str,
    parent: Option<NodeId>,
    caches: &mut ThreadCaches<'a>,
) -> ParentStats {
    match parent {
        Some(parent) => {
            let tag_ratio =
                str_ratio_with_scratch(parent_name, &dom.node(parent).tag, &mut caches.seq);
            raw_attrs_into(
                dom,
                parent,
                &mut caches.parent_attr_keys_scratch,
                &mut caches.parent_attr_vals_scratch,
            );
            let parent_diff = dict_diff_slices(
                &ctx.parent_attr_keys,
                &ctx.parent_attr_values,
                &caches.parent_attr_keys_scratch,
                &caches.parent_attr_vals_scratch,
                None,
                &mut caches.seq,
            );
            let mut checks = 2u32;
            let parent_text_ratio = ctx.parent_text.map(|pt| {
                checks += 1;
                str_ratio_with_scratch(pt, text_view(dom, parent), &mut caches.seq)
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_shape_similarity: Option<f64>,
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

    cleaned_attrs_into(
        dom,
        candidate,
        &mut caches.attr_keys_scratch,
        &mut caches.attr_vals_scratch,
    );
    let attr_raw = dict_diff_slices(
        &ctx.attr_keys,
        &ctx.attr_values,
        &caches.attr_keys_scratch,
        &caches.attr_vals_scratch,
        None,
        &mut caches.seq,
    );
    score += attr_raw;
    checks += 1;
    let attr_similarity = py_round2(attr_raw * 100.0) / 100.0;

    let special_attr_similarity = if ctx.special_attrs.is_empty() {
        None
    } else {
        let mut sum = 0.0;
        for &(attrib, value) in &ctx.special_attrs {
            let cand_val = caches
                .attr_keys_scratch
                .iter()
                .position(|&k| k == attrib)
                .map(|idx| caches.attr_vals_scratch[idx])
                .unwrap_or("");
            let r = str_ratio_with_scratch(value, cand_val, &mut caches.seq);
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
    let path_raw = seq_ratio_with_scratch(&ctx.path, &caches.path_scratch, &mut caches.seq);
    score += path_raw;
    checks += 1;
    let path_similarity = py_round2(path_raw * 100.0) / 100.0;

    let mut parent_tag_similarity = None;
    let mut parent_attr_similarity = None;
    let mut parent_text_similarity = None;
    if let Some(parent_name) = ctx.parent_name {
        let parent = element_parent(dom, candidate);
        let (tag_ratio, parent_diff, parent_text_ratio, parent_checks) =
            compute_parent_stats(dom, ctx, parent_name, parent, caches);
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
            child_shape_similarity: None,
            total_checks: checks,
        },
    )
}

/// Minimum effective score gap (on the 0..100 scale) required between rank #1
/// and rank #2 when the top match is not an exact 100% match.
const MIN_RELOCATE_MARGIN: f64 = 5.0;

/// Weight of `child_shape_similarity` (0..100) vs upstream `raw_score` when
/// relocating multi-child container elements in `relocate_with_report`.
const CONTAINER_CHILD_SHAPE_WEIGHT: f64 = 0.65;

/// Precomputed child-shape profile of a saved multi-child container element
/// (`original.children.len() >= 2`). Used exclusively by the calibrated
/// decision layer (`relocate_with_report`) so upstream `relocate` parity stays
/// bit-identical.
struct ContainerProfile<'a> {
    children: Vec<&'a str>,
    tag_freqs: HashMap<&'a str, f64>,
    dominant_tag: &'a str,
    dominant_count: usize,
    dominant_ratio: f64,
}

impl<'a> ContainerProfile<'a> {
    fn from_dict(original: &'a ElementDict) -> Option<Self> {
        let children_slice = original.children.as_deref()?;
        if children_slice.len() < 2 {
            return None;
        }
        let children: Vec<&'a str> = children_slice.iter().map(|s| s.as_str()).collect();
        let total = children.len() as f64;
        let mut counts: HashMap<&'a str, usize> = HashMap::new();
        for &tag in &children {
            *counts.entry(tag).or_insert(0) += 1;
        }
        let (&dominant_tag, &dominant_count) = counts
            .iter()
            .max_by(|(t1, c1), (t2, c2)| c1.cmp(c2).then_with(|| t2.cmp(t1)))
            .expect("children len >= 2");
        let tag_freqs = counts
            .into_iter()
            .map(|(t, c)| (t, c as f64 / total))
            .collect();
        Some(Self {
            children,
            tag_freqs,
            dominant_tag,
            dominant_count,
            dominant_ratio: dominant_count as f64 / total,
        })
    }

    fn score_candidate(&self, dom: &Dom, candidate: NodeId) -> f64 {
        let cand_child_ids = dom.element_children(candidate);
        if cand_child_ids.is_empty() {
            return 0.0;
        }
        let cand_tags: Vec<&str> = cand_child_ids
            .iter()
            .map(|&c| dom.node(c).tag.as_ref())
            .collect();
        let cand_len = cand_tags.len();
        let orig_len = self.children.len();

        // 1. Normalized child tag distribution overlap (histogram intersection).
        let mut cand_counts: HashMap<&str, usize> = HashMap::new();
        for &tag in &cand_tags {
            *cand_counts.entry(tag).or_insert(0) += 1;
        }
        let cand_total = cand_len as f64;
        let mut dist_sim = 0.0;
        for (&tag, &orig_p) in &self.tag_freqs {
            if let Some(&c) = cand_counts.get(tag) {
                dist_sim += orig_p.min(c as f64 / cand_total);
            }
        }

        // 2. Child count similarity.
        let count_sim = orig_len.min(cand_len) as f64 / orig_len.max(cand_len) as f64;

        // 3. Repeating child shape similarity (dominant tag, repetition ratio,
        //    internal sub-child homogeneity, and child tag sequence order).
        let seq_sim = seq_ratio(&self.children, &cand_tags);
        let repeat_sim = if self.dominant_count >= 2 && self.dominant_ratio >= 0.5 {
            let (&cand_dom_tag, &cand_dom_count) = cand_counts
                .iter()
                .max_by(|(t1, c1), (t2, c2)| c1.cmp(c2).then_with(|| t2.cmp(t1)))
                .expect("cand_len >= 1");
            let dom_tag_sim = if self.dominant_tag == cand_dom_tag {
                1.0
            } else if tags_compatible(self.dominant_tag, cand_dom_tag) {
                0.5
            } else {
                0.0
            };
            let cand_rep_ratio = cand_dom_count as f64 / cand_total;
            let rep_ratio_sim = 1.0 - (self.dominant_ratio - cand_rep_ratio).abs();

            // Measure internal shape homogeneity across the candidate's
            // repeating children (distinguishes real item lists from layout
            // wrappers that happen to contain several heterogeneous <div>s).
            let cand_homogeneity = if cand_dom_count >= 2 {
                let mut sig_counts: HashMap<smallvec::SmallVec<[&str; 6]>, usize> = HashMap::new();
                for &cid in &cand_child_ids {
                    if dom.node(cid).tag.as_ref() == cand_dom_tag {
                        let sig: smallvec::SmallVec<[&str; 6]> = dom
                            .element_children(cid)
                            .iter()
                            .map(|&gc| dom.node(gc).tag.as_ref())
                            .collect();
                        *sig_counts.entry(sig).or_insert(0) += 1;
                    }
                }
                let max_sig = sig_counts.values().copied().max().unwrap_or(0);
                max_sig as f64 / cand_dom_count as f64
            } else {
                0.0
            };

            dom_tag_sim * (0.50 + 0.30 * rep_ratio_sim + 0.20 * cand_homogeneity) * 0.85
                + 0.15 * seq_sim
        } else {
            seq_sim
        };

        (0.40 * dist_sim + 0.25 * count_sim + 0.35 * repeat_sim).clamp(0.0, 1.0)
    }
}

fn tag_family(tag: &str) -> Option<&'static str> {
    match tag {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => Some("heading"),
        "ul" | "ol" | "menu" => Some("list"),
        "div" | "section" | "article" | "main" | "aside" | "header" | "footer" | "nav" => {
            Some("block_container")
        }
        "span" | "strong" | "em" | "b" | "i" | "small" | "mark" | "label" | "time" => {
            Some("inline_text")
        }
        "p" | "blockquote" | "figcaption" => Some("paragraph"),
        "a" | "button" => Some("interactive"),
        "td" | "th" => Some("table_cell"),
        _ => None,
    }
}

fn tags_compatible(a: &str, b: &str) -> bool {
    a == b || (tag_family(a).is_some() && tag_family(a) == tag_family(b))
}

fn strip_doc_boilerplate<'a>(ancestors: &'a [&'a str]) -> &'a [&'a str] {
    let mut s = ancestors;
    if s.first().copied() == Some("html") {
        s = &s[1..];
    }
    if s.first().copied() == Some("body") {
        s = &s[1..];
    }
    s
}

/// Ancestor tag path similarity excluding universal `html`/`body` wrappers and
/// the element's own tag, so unrelated elements under `<html><body>` do not get
/// an inflated baseline path score.
fn ancestor_path_similarity(dom: &Dom, orig_path: &[&str], candidate: NodeId) -> (f64, bool) {
    let orig_anc_raw = &orig_path[..orig_path.len().saturating_sub(1)];
    let orig_anc = strip_doc_boilerplate(orig_anc_raw);

    let mut cand_anc_rev: smallvec::SmallVec<[&str; 12]> = smallvec::SmallVec::new();
    let mut cur = element_parent(dom, candidate);
    while let Some(p) = cur {
        cand_anc_rev.push(dom.node(p).tag.as_ref());
        cur = element_parent(dom, p);
    }
    cand_anc_rev.reverse();
    let cand_anc = strip_doc_boilerplate(&cand_anc_rev);

    let sim = if orig_anc.is_empty() && cand_anc.is_empty() {
        1.0
    } else if orig_anc.is_empty() || cand_anc.is_empty() {
        0.0
    } else {
        seq_ratio(orig_anc, cand_anc)
    };
    (sim, orig_anc.is_empty())
}

fn has_strong_id_anchor(dom: &Dom, ctx: &OriginalCtx<'_>, candidate: NodeId) -> bool {
    let Some((_, orig_id)) = ctx.special_attrs.iter().find(|(k, _)| *k == "id") else {
        return false;
    };
    let cand_attrs = cleaned_attr_view(dom, candidate);
    let Some(cand_id) = view_lookup(&cand_attrs, "id") else {
        return false;
    };
    str_ratio(orig_id, cand_id) >= 0.85
}

/// Detect when the top candidate diverges sharply from the saved fingerprint in
/// tag compatibility, ancestor path, and child structure, so unrelated elements
/// are rejected even when thresholds are lowered.
fn detect_structural_mismatch(
    dom: &Dom,
    ctx: &OriginalCtx<'_>,
    container: Option<&ContainerProfile<'_>>,
    original_children_len: usize,
    candidate: NodeId,
    breakdown: &ScoreBreakdown,
) -> Option<String> {
    let cand_tag = dom.node(candidate).tag.as_ref();
    let tag_compat = tags_compatible(ctx.tag, cand_tag);
    let (anc_sim, orig_anc_empty) = ancestor_path_similarity(dom, &ctx.path, candidate);
    let cand_children_len = dom.element_children(candidate).len();
    let strong_id = has_strong_id_anchor(dom, ctx, candidate);
    let text_sim = breakdown.text_similarity.unwrap_or(0.0);
    let special_attr_sim = breakdown.special_attr_similarity.unwrap_or(0.0);
    let strong_anchor = strong_id || text_sim >= 0.55 || special_attr_sim >= 0.65;

    if container.is_some() {
        let child_sim = breakdown.child_shape_similarity.unwrap_or(0.0);
        if cand_children_len == 0 && !strong_id {
            return Some(format!(
                "container fingerprint ({original_children_len} children) cannot relocate to leaf <{cand_tag}>"
            ));
        }
        if child_sim < 0.30 && !strong_anchor {
            return Some(format!(
                "container child structure diverged (child_shape_similarity={child_sim:.2})"
            ));
        }
        if child_sim < 0.45 && !tag_compat && anc_sim < 0.40 && !strong_anchor {
            return Some(format!(
                "container tag <{}> vs <{cand_tag}>, ancestor path ({anc_sim:.2}), and child structure ({child_sim:.2}) diverged",
                ctx.tag
            ));
        }
        return None;
    }

    if original_children_len == 0 && cand_children_len >= 2 && !strong_anchor {
        return Some(format!(
            "leaf fingerprint <{}> cannot relocate to multi-child container <{cand_tag}> ({cand_children_len} children)",
            ctx.tag
        ));
    }

    if !tag_compat && !strong_anchor {
        if anc_sim < 0.45 {
            return Some(format!(
                "incompatible tag <{}> vs <{cand_tag}> with diverged ancestor path ({anc_sim:.2})",
                ctx.tag
            ));
        }
        if text_sim < 0.35 && special_attr_sim < 0.40 {
            return Some(format!(
                "incompatible tag <{}> vs <{cand_tag}> without text or attribute anchor",
                ctx.tag
            ));
        }
    }

    if !strong_id
        && ctx.text.is_some()
        && text_sim < 0.25
        && special_attr_sim < 0.35
        && ((anc_sim < 0.35 && breakdown.parent_tag_similarity.unwrap_or(0.0) < 0.5)
            || (orig_anc_empty && text_sim < 0.20))
    {
        return Some(format!(
            "ancestor path ({anc_sim:.2}), text ({text_sim:.2}), and attributes ({special_attr_sim:.2}) all diverged"
        ));
    }

    None
}

/// Calibrate effective percentage score into `[0.0, 1.0]` probability-like
/// confidence accounting for margin over the runner-up candidate and
/// tag-match / child-shape stability.
#[inline]
fn calibrate_confidence(
    effective_score: f64,
    second_score: Option<f64>,
    breakdown: &ScoreBreakdown,
) -> f64 {
    let base = (effective_score / 100.0).clamp(0.0, 1.0);
    let margin_factor = match second_score {
        Some(second) if effective_score < 85.0 => {
            let margin = ((effective_score - second).max(0.0) / 8.0).min(1.0);
            0.80 + 0.20 * margin
        }
        _ => 1.0,
    };
    // Penalize tag mismatches when neither text nor child shape strongly anchors the match.
    let anchor_factor = if breakdown.tag_match < 0.5
        && breakdown.text_similarity.unwrap_or(0.0) < 0.65
        && breakdown.child_shape_similarity.unwrap_or(0.0) < 0.70
    {
        0.75
    } else {
        1.0
    };
    let calibrated = (base * margin_factor * anchor_factor).clamp(0.0, 1.0);
    (calibrated * 10_000.0).round() / 10_000.0
}

/// Calibrated relocation returning top-k candidates, per-feature score breakdowns,
/// and explicit abstention when candidates fail structural compatibility, margin,
/// `percentage`, or `min_confidence` guards.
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
    let raw_scores = relocation_scores(dom, &ctx, &candidates);
    let container_profile = ContainerProfile::from_dict(original);
    let original_children_len = original.children.as_ref().map_or(0, Vec::len);

    // Ranked tuple: (node_id, effective_score, raw_score, child_shape_similarity)
    let mut ranked: Vec<(NodeId, f64, f64, Option<f64>)> =
        if let Some(ref profile) = container_profile {
            candidates
                .par_iter()
                .zip(raw_scores.par_iter())
                .map(|(&node_id, &raw)| {
                    let child_sim = profile.score_candidate(dom, node_id);
                    let eff = py_round2(
                        (1.0 - CONTAINER_CHILD_SHAPE_WEIGHT) * raw
                            + CONTAINER_CHILD_SHAPE_WEIGHT * (child_sim * 100.0),
                    );
                    (
                        node_id,
                        eff,
                        raw,
                        Some(py_round2(child_sim * 100.0) / 100.0),
                    )
                })
                .collect()
        } else {
            candidates
                .into_iter()
                .zip(raw_scores)
                .map(|(node_id, raw)| (node_id, raw, raw, None))
                .collect()
        };

    ranked.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.0.cmp(&b.0))
    });

    let highest = ranked[0].1;
    let second_score = ranked.get(1).map(|r| r.1);
    let second_distinct = ranked.iter().map(|r| r.1).find(|&s| s < highest);
    let competitor_score = if highest >= 99.99 {
        second_distinct
    } else {
        second_score
    };

    let mut caches = ThreadCaches::default();
    let mut describe = |node_id: NodeId, eff: f64, child_sim: Option<f64>| {
        let (raw_score, mut breakdown) = score_breakdown(dom, &ctx, node_id, &mut caches);
        breakdown.child_shape_similarity = child_sim;
        let confidence = calibrate_confidence(eff, competitor_score, &breakdown);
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
        .map(|&(node_id, eff, _, child_sim)| describe(node_id, eff, child_sim))
        .collect();
    // `relocate` returns every element tied at the top score, however many;
    // the report must adopt the same set even when it exceeds `top_k`.
    let tied: Vec<(NodeId, f64, Option<f64>)> = ranked
        .iter()
        .take_while(|r| r.1 == highest)
        .map(|&(node_id, eff, _, child_sim)| (node_id, eff, child_sim))
        .collect();

    let best = &top_candidates[0];
    let best_conf = best.confidence;

    if let Some(mismatch_detail) = detect_structural_mismatch(
        dom,
        &ctx,
        container_profile.as_ref(),
        original_children_len,
        best.node_id,
        &best.breakdown,
    ) {
        RelocateReport {
            decision: RelocateDecision::Abstained,
            threshold_percentage: percentage,
            min_confidence,
            selected: Vec::new(),
            top_k: top_candidates,
            abstain_reason: Some(format!("structural_mismatch: {mismatch_detail}")),
        }
    } else if highest < percentage as f64 {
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
    } else if let Some(comp) = competitor_score.filter(|&c| highest - c < MIN_RELOCATE_MARGIN) {
        let gap = highest - comp;
        RelocateReport {
            decision: RelocateDecision::Abstained,
            threshold_percentage: percentage,
            min_confidence,
            selected: Vec::new(),
            top_k: top_candidates,
            abstain_reason: Some(format!(
                "ambiguous_margin: rank #1 ({highest:.2}) and rank #2 ({comp:.2}) gap {gap:.2} is below minimum {MIN_RELOCATE_MARGIN:.2}"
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
            .map(|(node_id, eff, child_sim)| {
                top_candidates
                    .iter()
                    .find(|c| c.node_id == node_id)
                    .cloned()
                    .unwrap_or_else(|| describe(node_id, eff, child_sim))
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

    #[test]
    fn lowered_threshold_still_abstains_instead_of_picking_unrelated_price_div() {
        // Case 1: saved leaf headline inside <main><article> is removed; only an
        // unrelated price <div> remains. Lowering percentage/min_confidence to 0
        // must still abstain with structural_mismatch.
        let before_leaf = parse_html(
            "<html><body><main><article><h2 class='post-title'>Rust Release Notes</h2></article></main></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let orig_h2 = before_leaf
            .descendants_or_self(before_leaf.root)
            .into_iter()
            .find(|&n| before_leaf.node(n).tag == "h2")
            .unwrap();
        let leaf_dict = element_to_dict(&before_leaf, orig_h2);

        let after_unrelated = parse_html(
            "<html><body><aside><div class='price'>¥3,980</div></aside></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let root_after = after_unrelated.document_element().unwrap();
        let rep_leaf = relocate_with_report(&after_unrelated, root_after, &leaf_dict, 0, 3, 0.0);
        assert_eq!(rep_leaf.decision, RelocateDecision::Abstained);
        assert!(rep_leaf.selected.is_empty());
        assert!(
            rep_leaf
                .abstain_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("structural_mismatch")),
            "expected structural_mismatch, got {:?}",
            rep_leaf.abstain_reason
        );

        // Case 2: saved multi-child container is removed; only an unrelated leaf
        // price <div> remains. Must also abstain with structural_mismatch even at 0%.
        let before_container = parse_html(
            "<html><body><main><div class='article-list'>\
             <article><h3>A1</h3><p>Body 1</p></article>\
             <article><h3>A2</h3><p>Body 2</p></article>\
             <article><h3>A3</h3><p>Body 3</p></article>\
             </div></main></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let orig_container = before_container
            .descendants_or_self(before_container.root)
            .into_iter()
            .find(|&n| {
                before_container.node(n).tag == "div"
                    && before_container
                        .node(n)
                        .attrs
                        .iter()
                        .any(|(k, v)| k.as_ref() == "class" && v == "article-list")
            })
            .unwrap();
        let container_dict = element_to_dict(&before_container, orig_container);

        let rep_container =
            relocate_with_report(&after_unrelated, root_after, &container_dict, 0, 3, 0.0);
        assert_eq!(rep_container.decision, RelocateDecision::Abstained);
        assert!(rep_container.selected.is_empty());
        assert!(
            rep_container
                .abstain_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("structural_mismatch")),
            "expected structural_mismatch, got {:?}",
            rep_container.abstain_reason
        );
    }

    #[test]
    fn article_list_container_relocates_across_class_rename_and_nesting_depth() {
        let before = parse_html(
            "<html><body><main><div class='article-list'>\
             <article><h2>Post 1</h2><p>Summary 1</p></article>\
             <article><h2>Post 2</h2><p>Summary 2</p></article>\
             <article><h2>Post 3</h2><p>Summary 3</p></article>\
             <article><h2>Post 4</h2><p>Summary 4</p></article>\
             </div></main></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let orig_container = before
            .descendants_or_self(before.root)
            .into_iter()
            .find(|&n| {
                before.node(n).tag == "div"
                    && before
                        .node(n)
                        .attrs
                        .iter()
                        .any(|(k, v)| k.as_ref() == "class" && v == "article-list")
            })
            .unwrap();
        let dict = element_to_dict(&before, orig_container);

        // Redesigned page:
        // - Decoy <div> sits at the old nesting depth (<main> > <div>)
        // - Real article list has a renamed class ('feed-v2-cards') and is nested deeper
        //   inside extra wrapper elements, with 5 articles instead of 4.
        let after = parse_html(
            "<html><body><main>\
             <div class='promo-banner'><span>Spring Sale</span></div>\
             <div class='layout-shell'><section class='feed-wrap'>\
             <div class='feed-v2-cards'>\
             <article><h2>Post 1</h2><p>Summary 1</p></article>\
             <article><h2>Post 2</h2><p>Summary 2</p></article>\
             <article><h2>Post 3</h2><p>Summary 3</p></article>\
             <article><h2>Post 4</h2><p>Summary 4</p></article>\
             <article><h2>Post 5</h2><p>Summary 5</p></article>\
             </div>\
             </section></div>\
             </main></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let root_after = after.document_element().unwrap();
        let expected_node = after
            .descendants_or_self(after.root)
            .into_iter()
            .find(|&n| {
                after.node(n).tag == "div"
                    && after
                        .node(n)
                        .attrs
                        .iter()
                        .any(|(k, v)| k.as_ref() == "class" && v == "feed-v2-cards")
            })
            .unwrap();

        let report = relocate_with_report(&after, root_after, &dict, 50, 5, 0.5);
        assert_eq!(
            report.decision,
            RelocateDecision::Adopted,
            "report={report:?}"
        );
        assert_eq!(report.selected.len(), 1);
        assert_eq!(report.selected[0].node_id, expected_node);
        assert!(
            report.selected[0]
                .breakdown
                .child_shape_similarity
                .is_some_and(|s| s >= 0.85),
            "expected high child_shape_similarity, got {:?}",
            report.selected[0].breakdown.child_shape_similarity
        );
    }

    #[test]
    fn close_rank1_rank2_tie_abstains_with_ambiguous_margin() {
        let before = parse_html(
            "<html><body><section id='catalog'><span class='price-tag' data-sku='SKU-100'>¥12,800</span></section></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let orig_span = before
            .descendants_or_self(before.root)
            .into_iter()
            .find(|&n| before.node(n).tag == "span")
            .unwrap();
        let dict = element_to_dict(&before, orig_span);

        // Two competing drifted candidates with nearly identical scores (both
        // structurally valid, differing only by 1 character in class/text).
        let after = parse_html(
            "<html><body><section id='catalog'>\
             <span class='item-cost-a' data-sku='SKU-101'>¥12,900</span>\
             <span class='item-cost-b' data-sku='SKU-102'>¥12,850</span>\
             </section></body></html>",
            &Html5Options::default(),
        )
        .unwrap();
        let root_after = after.document_element().unwrap();
        let report = relocate_with_report(&after, root_after, &dict, 20, 3, 0.2);
        assert_eq!(
            report.decision,
            RelocateDecision::Abstained,
            "expected abstention on close #1/#2 tie, got {report:?}"
        );
        assert!(report.selected.is_empty());
        assert!(
            report
                .abstain_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("ambiguous_margin")),
            "expected ambiguous_margin, got {:?}",
            report.abstain_reason
        );
    }

    #[test]
    fn bounded_relocate_matches_unpruned_scores() {
        let html = "<html><body><main id='app' data-v='1'>\
            <ul class='items'>\
            <!-- comment --><li class='row' data-k='1'><a href='/a'>日本語テキスト 1</a></li>\
            <li class='row' data-k='2'><a href='/b'>日本語テキスト 2</a></li>\
            <li class='row' data-k='2'><a href='/b'>日本語テキスト 2</a></li>\
            <li class='other' data-k='3'><span>Other</span></li>\
            </ul>\
            <section><div id='solo' class='card'>Plain ASCII text</div></section>\
            </main></body></html>";
        let dom = parse_html(html, &Html5Options::default()).unwrap();
        let root = dom.document_element().unwrap();
        let all_nodes = relocation_candidates(&dom, root);

        for &orig_id in &all_nodes {
            let dict = element_to_dict(&dom, orig_id);
            let ctx = OriginalCtx::new(&dict);
            let scores = relocation_scores(&dom, &ctx, &all_nodes);
            let highest = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            for pct in [-10, 0, 50, 80, 99, 100, 101] {
                let expected: Vec<NodeId> = if highest >= pct as f64 {
                    all_nodes
                        .iter()
                        .copied()
                        .zip(scores.iter().copied())
                        .filter(|&(_, s)| s == highest)
                        .map(|(id, _)| id)
                        .collect()
                } else {
                    Vec::new()
                };
                let actual = relocate(&dom, root, &dict, pct);
                assert_eq!(
                    actual, expected,
                    "mismatch for orig_id={orig_id} pct={pct} highest={highest}"
                );
            }
        }
    }
}
