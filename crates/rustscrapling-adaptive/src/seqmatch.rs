//! A faithful port of Python's `difflib.SequenceMatcher` (ratio path),
//! including the `autojunk` heuristic. Scrapling's adaptive scoring depends
//! on bit-exact ratios, so this mirrors CPython's implementation step by
//! step: chain_b with popular-element removal, find_longest_match with the
//! junk-extension passes, and get_matching_blocks with the adjacency
//! collapse.
//!
//! Performance notes (results are unchanged):
//! - The matcher borrows its sequences (no element clones - b2j keys are references).
//! - `SeqMatchScratch` reuses DP row buffers, touched lists, recursion queues,
//!   and an O(1) ASCII byte index across candidate comparisons without per-call
//!   heap allocations.
//! - Short slices (len 1, len 2x2) and ASCII strings (< 200 bytes) use
//!   dedicated zero-allocation exact paths, with u128 character-set disjointness
//!   checks and direct match-length accumulation (no block sorting needed for
//!   `ratio()`).
//! - `real_quick_ratio` and `quick_ratio` provide exact CPython upper bounds
//!   for branch-and-bound pruning.

use std::collections::HashMap;
use std::hash::Hash;

use smallvec::SmallVec;

type LinearIndex<'a, T> = SmallVec<[(&'a T, SmallVec<[usize; 16]>); 8]>;

/// Reusable scratch buffers for `seq_ratio_with_scratch` and
/// `str_ratio_with_scratch`, eliminating per-comparison heap allocations.
pub struct SeqMatchScratch {
    /// O(1) linked-list head per ASCII byte (0..128) for `b.len() < 200`.
    /// Always kept reset to `u8::MAX` between calls.
    ascii_head: [u8; 128],
    ascii_next: [u8; 200],
    ascii_rows: [[u8; 200]; 2],
    ascii_touched: [[u8; 200]; 2],
    /// Reusable DP rows and touched lists for general sequence comparisons.
    rows: [Vec<usize>; 2],
    touched: [Vec<usize>; 2],
    /// Reusable subproblem stack for `get_matching_blocks` / `ratio`.
    queue: Vec<(usize, usize, usize, usize)>,
    /// Reusable char buffers for long non-ASCII strings.
    chars_a: Vec<char>,
    chars_b: Vec<char>,
}

impl Default for SeqMatchScratch {
    fn default() -> Self {
        Self {
            ascii_head: [u8::MAX; 128],
            ascii_next: [u8::MAX; 200],
            ascii_rows: [[0; 200]; 2],
            ascii_touched: [[0; 200]; 2],
            rows: [Vec::new(), Vec::new()],
            touched: [Vec::new(), Vec::new()],
            queue: Vec::with_capacity(32),
            chars_a: Vec::new(),
            chars_b: Vec::new(),
        }
    }
}

/// Exact CPython `real_quick_ratio` upper bound from sequence lengths alone.
#[inline]
pub fn real_quick_ratio_len(la: usize, lb: usize) -> f64 {
    let total = la + lb;
    if total == 0 {
        1.0
    } else {
        2.0 * la.min(lb) as f64 / total as f64
    }
}

/// Index of b's elements. A linear list for small inputs (the common
/// case in adaptive scoring: attribute values, tag paths), a hash map
/// for large ones. Lookup results are identical either way.
#[expect(
    clippy::large_enum_variant,
    reason = "inline small-input index avoids heap allocation in the hot similarity path"
)]
enum B2J<'a, T> {
    Linear(LinearIndex<'a, T>),
    Hashed(HashMap<&'a T, Vec<usize>>),
}

impl<'a, T: Eq + Hash> B2J<'a, T> {
    #[inline]
    fn get(&self, key: &T) -> Option<&[usize]> {
        match self {
            B2J::Linear(entries) => entries
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.as_slice()),
            B2J::Hashed(map) => map.get(key).map(|v| v.as_slice()),
        }
    }
}

fn build_b2j<T: Eq + Hash>(b: &[T], autojunk: bool) -> B2J<'_, T> {
    let purge_test = if autojunk && b.len() >= 200 {
        Some(b.len() / 100 + 1)
    } else {
        None
    };
    if b.len() <= 256 {
        let mut entries: LinearIndex<'_, T> = SmallVec::new();
        for (i, elt) in b.iter().enumerate() {
            match entries.iter_mut().find(|(k, _)| *k == elt) {
                Some((_, idxs)) => idxs.push(i),
                None => {
                    let mut idxs = SmallVec::new();
                    idxs.push(i);
                    entries.push((elt, idxs));
                }
            }
        }
        if let Some(test) = purge_test {
            entries.retain(|(_, idxs)| idxs.len() <= test);
        }
        return B2J::Linear(entries);
    }
    let mut map: HashMap<&T, Vec<usize>> = HashMap::new();
    for (i, elt) in b.iter().enumerate() {
        map.entry(elt).or_default().push(i);
    }
    if let Some(test) = purge_test {
        map.retain(|_, idxs| idxs.len() <= test);
    }
    if map.len() <= 64 {
        B2J::Linear(
            map.into_iter()
                .map(|(k, v)| (k, SmallVec::from_vec(v)))
                .collect(),
        )
    } else {
        B2J::Hashed(map)
    }
}

pub struct SequenceMatcher<'a, T> {
    a: &'a [T],
    b: &'a [T],
    b2j: B2J<'a, T>,
    matching_blocks: Option<Vec<(usize, usize, usize)>>,
    // Scratch for find_longest_match, allocated once. Two row buffers
    // and two touched lists, ping-ponged by swapping the references
    // (never the buffers themselves: a SmallVec with a 64-element
    // inline store costs hundreds of bytes per value swap).
    scratch_rows: [SmallVec<[usize; 64]>; 2],
    scratch_touched: [SmallVec<[usize; 64]>; 2],
}

impl<'a, T: Eq + Hash> SequenceMatcher<'a, T> {
    pub fn new(a: &'a [T], b: &'a [T]) -> Self {
        Self::with_autojunk(a, b, true)
    }

    pub fn with_autojunk(a: &'a [T], b: &'a [T], autojunk: bool) -> Self {
        let blen = b.len();
        let b2j = build_b2j(b, autojunk);
        SequenceMatcher {
            a,
            b,
            b2j,
            matching_blocks: None,
            scratch_rows: [SmallVec::from_elem(0, blen), SmallVec::from_elem(0, blen)],
            scratch_touched: [SmallVec::new(), SmallVec::new()],
        }
    }

    /// Exact CPython `real_quick_ratio()` upper bound: `>= quick_ratio() >= ratio()`.
    #[inline]
    pub fn real_quick_ratio(&self) -> f64 {
        real_quick_ratio_len(self.a.len(), self.b.len())
    }

    /// Exact CPython `quick_ratio()` upper bound: `>= ratio()`.
    pub fn quick_ratio(&self) -> f64 {
        let total = self.a.len() + self.b.len();
        if total == 0 {
            return 1.0;
        }
        let mut avail: HashMap<&T, usize> = HashMap::with_capacity(self.b.len().min(64));
        for elt in self.b {
            *avail.entry(elt).or_insert(0) += 1;
        }
        let mut matches = 0usize;
        for elt in self.a {
            if let Some(count) = avail.get_mut(elt) {
                if *count > 0 {
                    *count -= 1;
                    matches += 1;
                }
            }
        }
        2.0 * matches as f64 / total as f64
    }

    /// CPython's find_longest_match tests `bjunk` (elements rejected by
    /// the user-supplied isjunk function), NOT the autojunk-popular set:
    /// popular elements are only purged from b2j, and the extension
    /// passes walk across them by equality. Scrapling always passes
    /// isjunk=None, so bjunk is empty here.
    fn isbjunk(&self, _elt: &T) -> bool {
        false
    }

    /// (a_start, b_start, size) of the longest matching block in the given
    /// ranges, exactly like CPython's find_longest_match.
    fn find_longest_match(
        &mut self,
        alo: usize,
        ahi: usize,
        blo: usize,
        bhi: usize,
    ) -> (usize, usize, usize) {
        // CPython starts each call with an empty j2len; the scratch
        // buffers are reused across calls, so reset whatever the
        // previous call left in them (either buffer may hold its final
        // row, depending on the row parity when it returned).
        for idx in 0..2 {
            let touched = std::mem::take(&mut self.scratch_touched[idx]);
            for &j in &touched {
                self.scratch_rows[idx][j] = 0;
            }
        }
        let (mut besta, mut bestb, mut bestsize) = (alo, blo, 0usize);
        // Flat-buffer version of CPython's j2len dicts: cur[j] holds the
        // value for the previous row, entries not touched in that row are
        // zero, maintained via the touched lists. The two buffers are
        // ping-ponged by swapping the local references.
        let (rows_l, rows_r) = self.scratch_rows.split_at_mut(1);
        let (tch_l, tch_r) = self.scratch_touched.split_at_mut(1);
        let (mut cur, mut nxt): (&mut SmallVec<[usize; 64]>, &mut SmallVec<[usize; 64]>) =
            (&mut rows_l[0], &mut rows_r[0]);
        let (mut tcur, mut tnxt): (&mut SmallVec<[usize; 64]>, &mut SmallVec<[usize; 64]>) =
            (&mut tch_l[0], &mut tch_r[0]);
        for i in alo..ahi {
            tnxt.clear();
            if let Some(indices) = self.b2j.get(&self.a[i]) {
                for &j in indices {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let k = if j == 0 { 1 } else { cur[j - 1] + 1 };
                    nxt[j] = k;
                    tnxt.push(j);
                    if k > bestsize {
                        besta = i + 1 - k;
                        bestb = j + 1 - k;
                        bestsize = k;
                    }
                }
            }
            for t in 0..tcur.len() {
                let j = tcur[t];
                cur[j] = 0;
            }
            std::mem::swap(&mut cur, &mut nxt);
            std::mem::swap(&mut tcur, &mut tnxt);
        }
        // Extend the best block by non-junk elements on each end.
        while besta > alo
            && bestb > blo
            && !self.isbjunk(&self.b[bestb - 1])
            && self.a[besta - 1] == self.b[bestb - 1]
        {
            besta -= 1;
            bestb -= 1;
            bestsize += 1;
        }
        while besta + bestsize < ahi
            && bestb + bestsize < bhi
            && !self.isbjunk(&self.b[bestb + bestsize])
            && self.a[besta + bestsize] == self.b[bestb + bestsize]
        {
            bestsize += 1;
        }
        // Junk extension passes (only have an effect when a user isjunk
        // function marks elements; never with isjunk=None).
        while besta > alo
            && bestb > blo
            && self.isbjunk(&self.b[bestb - 1])
            && self.a[besta - 1] == self.b[bestb - 1]
        {
            besta -= 1;
            bestb -= 1;
            bestsize += 1;
        }
        while besta + bestsize < ahi
            && bestb + bestsize < bhi
            && self.isbjunk(&self.b[bestb + bestsize])
            && self.a[besta + bestsize] == self.b[bestb + bestsize]
        {
            bestsize += 1;
        }
        (besta, bestb, bestsize)
    }

    pub fn matching_blocks(&mut self) -> &[(usize, usize, usize)] {
        if self.matching_blocks.is_none() {
            if self.a == self.b {
                // Identical sequences: CPython's algorithm produces one
                // full-length block; take it directly. For empty sequences
                // the block and the sentinel are the same zero-sized block.
                let n = self.a.len();
                self.matching_blocks = Some(if n == 0 {
                    vec![(0, 0, 0)]
                } else {
                    vec![(0, 0, n), (n, n, 0)]
                });
                return self.matching_blocks.as_deref().unwrap();
            }
            let mut blocks = Vec::new();
            let mut queue = vec![(0, self.a.len(), 0, self.b.len())];
            while let Some((alo, ahi, blo, bhi)) = queue.pop() {
                let (x, y, size) = self.find_longest_match(alo, ahi, blo, bhi);
                if size > 0 {
                    blocks.push((x, y, size));
                    if alo < x && blo < y {
                        queue.push((alo, x, blo, y));
                    }
                    if x + size < ahi && y + size < bhi {
                        queue.push((x + size, ahi, y + size, bhi));
                    }
                }
            }
            blocks.sort();
            // Collapse adjacent equal blocks.
            let (mut i1, mut j1, mut k1) = (0usize, 0usize, 0usize);
            let mut non_adjacent = Vec::new();
            for (ai, bj, size) in blocks {
                if i1 + k1 == ai && j1 + k1 == bj {
                    k1 += size;
                } else {
                    if k1 > 0 {
                        non_adjacent.push((i1, j1, k1));
                    }
                    i1 = ai;
                    j1 = bj;
                    k1 = size;
                }
            }
            if k1 > 0 {
                non_adjacent.push((i1, j1, k1));
            }
            non_adjacent.push((self.a.len(), self.b.len(), 0));
            self.matching_blocks = Some(non_adjacent);
        }
        self.matching_blocks.as_deref().unwrap()
    }

    pub fn ratio(&mut self) -> f64 {
        let matches: usize = self.matching_blocks().iter().map(|b| b.2).sum();
        let length = self.a.len() + self.b.len();
        if length == 0 {
            1.0
        } else {
            2.0 * matches as f64 / length as f64
        }
    }
}

/// Core ratio computation reusing `scratch` buffers and accumulating match
/// lengths directly without building or sorting `matching_blocks`.
fn seq_ratio_general<T: Eq + Hash>(a: &[T], b: &[T], scratch: &mut SeqMatchScratch) -> f64 {
    let b2j = build_b2j(b, true);
    let blen = b.len();
    for row in &mut scratch.rows {
        if row.len() < blen {
            row.resize(blen, 0);
        }
    }
    scratch.queue.clear();
    scratch.queue.push((0, a.len(), 0, blen));
    let mut matches = 0usize;

    while let Some((alo, ahi, blo, bhi)) = scratch.queue.pop() {
        let (mut besta, mut bestb, mut bestsize) = (alo, blo, 0usize);
        let (rows_l, rows_r) = scratch.rows.split_at_mut(1);
        let (tch_l, tch_r) = scratch.touched.split_at_mut(1);
        let (mut cur, mut nxt) = (rows_l[0].as_mut_slice(), rows_r[0].as_mut_slice());
        let (mut tcur, mut tnxt) = (&mut tch_l[0], &mut tch_r[0]);
        tcur.clear();
        tnxt.clear();

        for (i, a_elt) in a.iter().enumerate().take(ahi).skip(alo) {
            tnxt.clear();
            if let Some(indices) = b2j.get(a_elt) {
                for &j in indices {
                    if j < blo {
                        continue;
                    }
                    if j >= bhi {
                        break;
                    }
                    let k = if j == 0 { 1 } else { cur[j - 1] + 1 };
                    nxt[j] = k;
                    tnxt.push(j);
                    if k > bestsize {
                        besta = i + 1 - k;
                        bestb = j + 1 - k;
                        bestsize = k;
                    }
                }
            }
            for &j in tcur.iter() {
                cur[j] = 0;
            }
            std::mem::swap(&mut cur, &mut nxt);
            std::mem::swap(&mut tcur, &mut tnxt);
        }
        for &j in tcur.iter() {
            cur[j] = 0;
        }
        tcur.clear();

        while besta > alo && bestb > blo && a[besta - 1] == b[bestb - 1] {
            besta -= 1;
            bestb -= 1;
            bestsize += 1;
        }
        while besta + bestsize < ahi
            && bestb + bestsize < bhi
            && a[besta + bestsize] == b[bestb + bestsize]
        {
            bestsize += 1;
        }

        if bestsize > 0 {
            matches += bestsize;
            if alo < besta && blo < bestb {
                scratch.queue.push((alo, besta, blo, bestb));
            }
            if besta + bestsize < ahi && bestb + bestsize < bhi {
                scratch
                    .queue
                    .push((besta + bestsize, ahi, bestb + bestsize, bhi));
            }
        }
    }

    2.0 * matches as f64 / (a.len() + blen) as f64
}

/// Ratio of two sequences reusing `scratch`, with exact O(1)/zero-alloc
/// fast paths for identical, empty, len-1, and 2x2 sequences.
#[inline]
pub fn seq_ratio_with_scratch<T: Eq + Hash>(
    a: &[T],
    b: &[T],
    scratch: &mut SeqMatchScratch,
) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    // Single-element fast paths (autojunk cannot fire when b.len() < 200).
    if b.len() == 1 {
        return if a.contains(&b[0]) {
            2.0 / (a.len() + 1) as f64
        } else {
            0.0
        };
    }
    if a.len() == 1 && b.len() < 200 {
        return if b.contains(&a[0]) {
            2.0 / (1 + b.len()) as f64
        } else {
            0.0
        };
    }
    // 2x2 fast path (very common for element attribute value lists):
    // Since a != b, matches cannot be 2; it is 1 iff any element overlaps.
    if a.len() == 2 && b.len() == 2 {
        return if a[0] == b[0] || a[0] == b[1] || a[1] == b[0] || a[1] == b[1] {
            0.5
        } else {
            0.0
        };
    }
    seq_ratio_general(a, b, scratch)
}

/// Ratio of two sequences, skipping the matcher construction entirely
/// when they are identical (CPython yields one full-length block there).
pub fn seq_ratio<T: Eq + Hash>(a: &[T], b: &[T]) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if b.len() == 1 {
        return if a.contains(&b[0]) {
            2.0 / (a.len() + 1) as f64
        } else {
            0.0
        };
    }
    if a.len() == 1 && b.len() < 200 {
        return if b.contains(&a[0]) {
            2.0 / (1 + b.len()) as f64
        } else {
            0.0
        };
    }
    if a.len() == 2 && b.len() == 2 {
        return if a[0] == b[0] || a[0] == b[1] || a[1] == b[0] || a[1] == b[1] {
            0.5
        } else {
            0.0
        };
    }
    SequenceMatcher::new(a, b).ratio()
}

/// Zero-allocation O(1)-indexed SequenceMatcher ratio for ASCII byte slices
/// with `b.len() < 200` (autojunk can never trigger below 200 elements).
fn ascii_ratio_with_scratch(a: &[u8], b: &[u8], scratch: &mut SeqMatchScratch) -> f64 {
    debug_assert!(b.len() < 200);
    if b.len() == 1 {
        return if a.contains(&b[0]) {
            2.0 / (a.len() + 1) as f64
        } else {
            0.0
        };
    }
    if a.len() == 1 {
        return if b.contains(&a[0]) {
            2.0 / (1 + b.len()) as f64
        } else {
            0.0
        };
    }

    // Fast u128 character-set disjointness check.
    let mut mask_b = 0u128;
    for &byte in b {
        mask_b |= 1u128 << byte;
    }
    let mut any_common = false;
    for &byte in a {
        if (mask_b & (1u128 << byte)) != 0 {
            any_common = true;
            break;
        }
    }
    if !any_common {
        return 0.0;
    }

    // Populate O(1) linked-list index in reverse so traversal is ascending.
    for j in (0..b.len()).rev() {
        let byte = b[j] as usize;
        scratch.ascii_next[j] = scratch.ascii_head[byte];
        scratch.ascii_head[byte] = j as u8;
    }

    scratch.queue.clear();
    scratch.queue.push((0, a.len(), 0, b.len()));
    let mut matches = 0usize;

    while let Some((alo, ahi, blo, bhi)) = scratch.queue.pop() {
        let (mut besta, mut bestb, mut bestsize) = (alo, blo, 0usize);
        let mut ci = 0usize;
        let mut ntch = [0usize; 2];

        for (i, &byte) in a.iter().enumerate().take(ahi).skip(alo) {
            let ni = 1 - ci;
            ntch[ni] = 0;
            let mut j_u8 = scratch.ascii_head[byte as usize];
            while j_u8 != u8::MAX {
                let j = j_u8 as usize;
                j_u8 = scratch.ascii_next[j];
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = if j == 0 {
                    1u8
                } else {
                    scratch.ascii_rows[ci][j - 1] + 1
                };
                scratch.ascii_rows[ni][j] = k;
                scratch.ascii_touched[ni][ntch[ni]] = j as u8;
                ntch[ni] += 1;
                if (k as usize) > bestsize {
                    besta = i + 1 - k as usize;
                    bestb = j + 1 - k as usize;
                    bestsize = k as usize;
                }
            }
            for &j in scratch.ascii_touched[ci].iter().take(ntch[ci]) {
                scratch.ascii_rows[ci][j as usize] = 0;
            }
            ci = ni;
        }
        for &j in scratch.ascii_touched[ci].iter().take(ntch[ci]) {
            scratch.ascii_rows[ci][j as usize] = 0;
        }

        while besta > alo && bestb > blo && a[besta - 1] == b[bestb - 1] {
            besta -= 1;
            bestb -= 1;
            bestsize += 1;
        }
        while besta + bestsize < ahi
            && bestb + bestsize < bhi
            && a[besta + bestsize] == b[bestb + bestsize]
        {
            bestsize += 1;
        }

        if bestsize > 0 {
            matches += bestsize;
            if alo < besta && blo < bestb {
                scratch.queue.push((alo, besta, blo, bestb));
            }
            if besta + bestsize < ahi && bestb + bestsize < bhi {
                scratch
                    .queue
                    .push((besta + bestsize, ahi, bestb + bestsize, bhi));
            }
        }
    }

    // Restore ascii_head invariant (all u8::MAX).
    for &byte in b {
        scratch.ascii_head[byte as usize] = u8::MAX;
    }

    2.0 * matches as f64 / (a.len() + b.len()) as f64
}

/// Zero-allocation SequenceMatcher ratio for short char slices
/// (autojunk can never trigger below 200 elements, and isjunk is always
/// None, so only the non-junk extension passes can fire). Uses compact `u8`
/// buffers and direct match accumulation (no block sorting).
fn tiny_ratio(a: &[char], b: &[char]) -> f64 {
    const MAX: usize = 64;
    debug_assert!(a.len() <= MAX && b.len() <= MAX);
    if a == b {
        return 1.0;
    }
    if b.len() == 1 {
        return if a.contains(&b[0]) {
            2.0 / (a.len() + 1) as f64
        } else {
            0.0
        };
    }
    if a.len() == 1 {
        return if b.contains(&a[0]) {
            2.0 / (1 + b.len()) as f64
        } else {
            0.0
        };
    }
    // b2j: distinct chars of b (first-appearance order) + positions.
    let mut bkeys = ['\0'; MAX];
    let mut bpos = [0u8; MAX];
    let mut bstart = [0u8; MAX + 1];
    let mut nkeys = 0usize;
    {
        let mut counts = [0u8; MAX];
        for &ch in b {
            match (0..nkeys).find(|&i| bkeys[i] == ch) {
                Some(i) => counts[i] += 1,
                None => {
                    bkeys[nkeys] = ch;
                    counts[nkeys] = 1;
                    nkeys += 1;
                }
            }
        }
        let mut off = 0u8;
        for i in 0..nkeys {
            bstart[i] = off;
            off += counts[i];
            counts[i] = 0; // reuse as fill cursor
        }
        bstart[nkeys] = off;
        for (j, &ch) in b.iter().enumerate() {
            let i = (0..nkeys).find(|&i| bkeys[i] == ch).unwrap();
            bpos[(bstart[i] + counts[i]) as usize] = j as u8;
            counts[i] += 1;
        }
    }
    let find_indices = |ch: char| -> &[u8] {
        match (0..nkeys).find(|&i| bkeys[i] == ch) {
            Some(i) => &bpos[bstart[i] as usize..bstart[i + 1] as usize],
            None => &[],
        }
    };

    let mut bufs = [[0u8; MAX]; 2];
    let mut tch = [[0u8; MAX]; 2];
    let mut stack = [(0u8, 0u8, 0u8, 0u8); 2 * MAX + 2];
    let mut nstack = 0usize;
    stack[nstack] = (0, a.len() as u8, 0, b.len() as u8);
    nstack += 1;
    let mut matches = 0usize;

    while nstack > 0 {
        nstack -= 1;
        let (alo_u8, ahi_u8, blo_u8, bhi_u8) = stack[nstack];
        let (alo, ahi, blo, bhi) = (
            alo_u8 as usize,
            ahi_u8 as usize,
            blo_u8 as usize,
            bhi_u8 as usize,
        );
        let (mut besta, mut bestb, mut bestsize) = (alo, blo, 0usize);
        let mut ntch = [0usize; 2];
        let mut ci = 0usize;
        for (i, &ch) in a.iter().enumerate().take(ahi).skip(alo) {
            let ni = 1 - ci;
            ntch[ni] = 0;
            for &j_u8 in find_indices(ch) {
                let j = j_u8 as usize;
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = if j == 0 { 1 } else { bufs[ci][j - 1] + 1 };
                bufs[ni][j] = k;
                tch[ni][ntch[ni]] = j_u8;
                ntch[ni] += 1;
                if (k as usize) > bestsize {
                    besta = i + 1 - k as usize;
                    bestb = j + 1 - k as usize;
                    bestsize = k as usize;
                }
            }
            for &j in tch[ci].iter().take(ntch[ci]) {
                bufs[ci][j as usize] = 0;
            }
            ci = ni;
        }
        for &j in tch[ci].iter().take(ntch[ci]) {
            bufs[ci][j as usize] = 0;
        }
        while besta > alo && bestb > blo && a[besta - 1] == b[bestb - 1] {
            besta -= 1;
            bestb -= 1;
            bestsize += 1;
        }
        while besta + bestsize < ahi
            && bestb + bestsize < bhi
            && a[besta + bestsize] == b[bestb + bestsize]
        {
            bestsize += 1;
        }
        if bestsize > 0 {
            matches += bestsize;
            if alo < besta && blo < bestb {
                stack[nstack] = (alo_u8, besta as u8, blo_u8, bestb as u8);
                nstack += 1;
            }
            if besta + bestsize < ahi && bestb + bestsize < bhi {
                stack[nstack] = (
                    (besta + bestsize) as u8,
                    ahi_u8,
                    (bestb + bestsize) as u8,
                    bhi_u8,
                );
                nstack += 1;
            }
        }
    }

    let length = a.len() + b.len();
    if length == 0 {
        1.0
    } else {
        2.0 * matches as f64 / length as f64
    }
}

/// String similarity ratio reusing `scratch`, with zero-allocation ASCII fast
/// path and reusable char buffers for Unicode strings.
#[inline]
pub fn str_ratio_with_scratch(a: &str, b: &str, scratch: &mut SeqMatchScratch) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a.is_ascii() && b.is_ascii() {
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        if bb.len() < 200 {
            return ascii_ratio_with_scratch(ab, bb, scratch);
        }
        return seq_ratio_general(ab, bb, scratch);
    }
    scratch.chars_a.clear();
    scratch.chars_a.extend(a.chars());
    scratch.chars_b.clear();
    scratch.chars_b.extend(b.chars());
    if scratch.chars_a.len() <= 64 && scratch.chars_b.len() <= 64 {
        return tiny_ratio(&scratch.chars_a, &scratch.chars_b);
    }
    // Take ownership temporarily to avoid double-borrowing `scratch`.
    let av = std::mem::take(&mut scratch.chars_a);
    let bv = std::mem::take(&mut scratch.chars_b);
    let r = seq_ratio_general(&av, &bv, scratch);
    scratch.chars_a = av;
    scratch.chars_b = bv;
    r
}

/// Convenience for string inputs: Python compares sequences of code points,
/// so convert to char vectors first (or bytes directly when both are ASCII).
pub fn str_ratio(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a.is_ascii() && b.is_ascii() {
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        if bb.len() == 1 {
            return if ab.contains(&bb[0]) {
                2.0 / (ab.len() + 1) as f64
            } else {
                0.0
            };
        }
        if ab.len() == 1 && bb.len() < 200 {
            return if bb.contains(&ab[0]) {
                2.0 / (1 + bb.len()) as f64
            } else {
                0.0
            };
        }
        if bb.len() < 200 {
            let mut scratch = SeqMatchScratch::default();
            return ascii_ratio_with_scratch(ab, bb, &mut scratch);
        }
        return SequenceMatcher::new(ab, bb).ratio();
    }
    let (ca, cb) = (a.chars().count(), b.chars().count());
    if ca <= 64 && cb <= 64 {
        let mut abuf = ['\0'; 64];
        let mut bbuf = ['\0'; 64];
        for (i, c) in a.chars().enumerate() {
            abuf[i] = c;
        }
        for (i, c) in b.chars().enumerate() {
            bbuf[i] = c;
        }
        return tiny_ratio(&abuf[..ca], &bbuf[..cb]);
    }
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    let mut matcher = SequenceMatcher::new(&av, &bv);
    matcher.ratio()
}

/// Python's `round(x, 2)`: round-half-even applied to the exact binary
/// value, returned as the nearest double. Implemented with exact integer
/// arithmetic on the f64 mantissa (scores live in [0, 100], ratios in
/// [0, 1], but the implementation is general for |x| < 2^48 or so);
/// the tests assert it agrees with the format-based definition.
pub fn py_round2(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x;
    }
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let bits = x.abs().to_bits();
    if (bits >> 52) & 0x7ff == 0 {
        return 0.0; // subnormal: far below the 0.005 rounding quantum
    }
    // x = mantissa * 2^(exp-52); x*100 = mantissa*25 * 2^(exp-50)
    let exp = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let mantissa = (bits & 0xf_ffff_ffff_ffff) | 0x10_0000_0000_0000; // 53-bit
    let scaled = mantissa as u128 * 25;
    let shift = 50 - exp;
    let rounded: u128 = if shift <= 0 {
        scaled << (-shift)
    } else if shift >= 128 {
        0
    } else {
        let q = scaled >> shift;
        let rem = scaled & ((1u128 << shift) - 1);
        let half = 1u128 << (shift - 1);
        if rem > half || (rem == half && q % 2 == 1) {
            q + 1
        } else {
            q
        }
    };
    let r = (rounded as f64) / 100.0 * sign;
    if r == 0.0 {
        0.0 // normalize -0.0 like Python dict keys treat it
    } else {
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_cases() {
        assert_eq!(str_ratio("", ""), 1.0);
        assert_eq!(str_ratio("abc", "abc"), 1.0);
        assert_eq!(str_ratio("abc", "abd"), 2.0 * 2.0 / 6.0);
        assert_eq!(str_ratio("hello world", "hello"), 2.0 * 5.0 / 16.0);
        // longest-match extension path
        assert_eq!(str_ratio("abcd", "bcde"), 0.75);
    }

    #[test]
    fn seq_ratio_basic() {
        let a = vec!["html".to_string(), "body".to_string(), "div".to_string()];
        let b = vec!["html".to_string(), "body".to_string(), "span".to_string()];
        assert_eq!(SequenceMatcher::new(&a, &b).ratio(), 2.0 * 2.0 / 6.0);
        let mut scratch = SeqMatchScratch::default();
        assert_eq!(
            seq_ratio_with_scratch(&a, &b, &mut scratch),
            2.0 * 2.0 / 6.0
        );
    }

    #[test]
    fn quick_and_real_quick_bounds_hold() {
        let mut state = 0x517CC1B727220A95u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let alphabet = ['a', 'b', 'c', 'd', 'e', ' '];
        for _ in 0..1000 {
            let la = (next() % 40) as usize;
            let lb = (next() % 40) as usize;
            let av: Vec<char> = (0..la)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let bv: Vec<char> = (0..lb)
                .map(|_| alphabet[(next() % alphabet.len() as u64) as usize])
                .collect();
            let mut m = SequenceMatcher::new(&av, &bv);
            let r = m.ratio();
            let qr = m.quick_ratio();
            let rqr = m.real_quick_ratio();
            assert!(r <= qr + 1e-12, "ratio {r} > quick_ratio {qr}");
            assert!(
                qr <= rqr + 1e-12,
                "quick_ratio {qr} > real_quick_ratio {rqr}"
            );
        }
    }

    #[test]
    fn tiny_and_scratch_match_generic() {
        // Deterministic pseudo-random short & medium strings (ASCII and Unicode):
        // str_ratio and str_ratio_with_scratch must agree with the generic matcher.
        let mut state = 0x243F6A8885A308D3u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let unicode_alphabet = ['a', 'b', 'c', ' ', 'あ', '🙂', '\t', 'x'];
        let ascii_alphabet = ['a', 'b', 'c', '0', '1', ' ', '-', '_'];
        let mut scratch = SeqMatchScratch::default();
        for trial in 0..4000 {
            let use_ascii = trial % 2 == 0;
            let max_len = if trial % 10 == 0 { 220 } else { 65 };
            let la = (next() % max_len) as usize;
            let lb = (next() % max_len) as usize;
            let (a, b): (String, String) = if use_ascii {
                (
                    (0..la)
                        .map(|_| ascii_alphabet[(next() % 8) as usize])
                        .collect(),
                    (0..lb)
                        .map(|_| ascii_alphabet[(next() % 8) as usize])
                        .collect(),
                )
            } else {
                (
                    (0..la)
                        .map(|_| unicode_alphabet[(next() % 8) as usize])
                        .collect(),
                    (0..lb)
                        .map(|_| unicode_alphabet[(next() % 8) as usize])
                        .collect(),
                )
            };
            let av: Vec<char> = a.chars().collect();
            let bv: Vec<char> = b.chars().collect();
            let generic = SequenceMatcher::new(&av, &bv).ratio();
            assert_eq!(
                str_ratio(&a, &b),
                generic,
                "str_ratio mismatch for {a:?} vs {b:?}"
            );
            assert_eq!(
                str_ratio_with_scratch(&a, &b, &mut scratch),
                generic,
                "scratch mismatch for {a:?} vs {b:?}"
            );
        }
    }

    #[test]
    fn empty_matching_blocks() {
        assert_eq!(
            SequenceMatcher::<char>::new(&[], &[]).matching_blocks(),
            &[(0, 0, 0)]
        );
    }

    #[test]
    fn round2_half_even() {
        assert_eq!(py_round2(0.125), 0.12);
        assert_eq!(py_round2(0.375), 0.38);
        assert_eq!(py_round2(2.675), 2.67);
        assert_eq!(py_round2(-0.001), 0.0);
        assert_eq!(py_round2(82.6), 82.6);
        assert_eq!(py_round2(79.74), 79.74);
    }

    #[test]
    fn round2_non_finite() {
        assert_eq!(py_round2(f64::INFINITY), f64::INFINITY);
        assert_eq!(py_round2(f64::NEG_INFINITY), f64::NEG_INFINITY);
        assert!(py_round2(f64::NAN).is_nan());
    }

    #[test]
    fn round2_matches_format_definition() {
        let mut state = 0x9E3779B97F4A7C15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20000 {
            // Random doubles across the score/ratio ranges, including
            // values constructed to sit near .xx5 boundaries.
            let v = (next() % 100001) as f64 / 1000.0;
            let w = v + (next() % 3) as f64 * 0.005;
            for x in [v, w, v / 100.0, -v] {
                let via_format: f64 = format!("{x:.2}").parse().unwrap();
                let expect = if via_format == 0.0 { 0.0 } else { via_format };
                assert_eq!(py_round2(x), expect, "round mismatch for {x}");
            }
        }
    }
}
