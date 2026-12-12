//! Histogram diff algorithm.
//!
//! This implementation follows the idea behind Git's histogram diff: find a
//! common region anchored on low-frequency elements and recurse around it.
//! Compared to plain Myers this tends to prefer structurally meaningful anchors
//! over very frequent lines.
//!
//! * time: input-dependent (typically close to Hunt/Patience-style behavior);
//!   worst-case falls back to Myers (`O((N+M)D)`)
//! * space: `O(N + M)` plus match-list/index overhead
//!
//! # Heuristics
//!
//! See [`crate::algorithms`] for shared heuristics and the
//! `diff_deadline_raw` API.

use alloc::vec;
use alloc::vec::Vec;
use core::hash::Hash;
use core::ops::{Index, Range};

use crate::algorithms::utils::{common_edge_len, emit_singleton, emit_unmatched, is_empty_range};
use crate::algorithms::{DiffHook, IdentifyDistinct, NoFinishHook, myers, preflight};
use crate::deadline_support::{Instant, deadline_exceeded};
use crate::types::IntKeyMap;

const MAX_CHAIN_LENGTH: usize = 64;

#[derive(Clone, Copy)]
struct DiffOptions {
    run_preflight: bool,
    shared_hash: bool,
    use_raw_myers: bool,
}

const HEURISTIC_OPTIONS: DiffOptions = DiffOptions {
    run_preflight: true,
    shared_hash: false,
    use_raw_myers: false,
};
const RAW_OPTIONS: DiffOptions = DiffOptions {
    run_preflight: false,
    shared_hash: false,
    use_raw_myers: true,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchor {
    old_start: usize,
    new_start: usize,
    len: usize,
}

enum SearchResult {
    Anchor(Anchor),
    None,
    Fallback,
}

const NONE: usize = usize::MAX;

/// A flat diagonal table costs one word per item across both sides. For
/// skewed ranges use a sparse cache limited by the shorter input.
const DENSE_COVERED_MAX_RATIO: usize = 8;

/// Furthest new index (plus one) whose equal run was already extended, per
/// diagonal.
///
/// Diagonals are identified by `(old_idx - old_base) + (new_end - new_idx)`.
/// This is purely an optimization: skipping a candidate never changes the
/// chosen anchor because its run was fully extended when first seen.
enum Covered {
    Dense(Vec<usize>),
    Sparse(IntKeyMap<usize, usize>, usize),
}

/// Flat lookup tables shared by every anchor search of one histogram diff.
///
/// The values handed to the search are dense identifiers produced by
/// [`IdentifyDistinct`], so occurrence lists and diagonal coverage can live
/// in plain vectors instead of hash maps.  Each search indexes its old range
/// into the tables and clears exactly the entries it touched afterwards, so
/// the cost per search stays proportional to the searched range.
///
/// Only the old side is indexed, and old values are numbered first by
/// [`IdentifyDistinct`], so the per-value tables are sized by the number of
/// distinct old values rather than the whole domain.
struct Scratch {
    /// First old index holding each old value in the currently indexed range.
    head: Vec<usize>,
    /// Number of occurrences of each old value in the currently indexed range.
    count: Vec<usize>,
    /// Next old index holding the same value, indexed by `old_idx - old_base`.
    next: Vec<usize>,
    covered: Covered,
    touched_diagonals: Vec<usize>,
    old_base: usize,
    new_end: usize,
}

impl Scratch {
    fn new(old_distinct: usize, old_range: &Range<usize>, new_range: &Range<usize>) -> Self {
        debug_assert!(!old_range.is_empty() && !new_range.is_empty());
        let diagonals = old_range.len() + new_range.len() + 1;
        let dense = diagonals <= DENSE_COVERED_MAX_RATIO * old_range.len().min(new_range.len());
        Scratch::with_covered(old_distinct, old_range, new_range, dense)
    }

    fn with_covered(
        old_distinct: usize,
        old_range: &Range<usize>,
        new_range: &Range<usize>,
        dense: bool,
    ) -> Self {
        let covered = if dense {
            Covered::Dense(vec![0; old_range.len() + new_range.len() + 1])
        } else {
            Covered::Sparse(
                IntKeyMap::default(),
                DENSE_COVERED_MAX_RATIO.saturating_mul(old_range.len().min(new_range.len())),
            )
        };
        Scratch {
            head: vec![NONE; old_distinct],
            count: vec![0; old_distinct],
            next: vec![NONE; old_range.len()],
            covered,
            touched_diagonals: Vec::new(),
            old_base: old_range.start,
            new_end: new_range.end,
        }
    }

    #[inline(always)]
    fn diagonal(&self, old_idx: usize, new_idx: usize) -> usize {
        (old_idx - self.old_base) + (self.new_end - new_idx)
    }

    #[inline(always)]
    fn covered_end(&self, diagonal: usize) -> usize {
        match &self.covered {
            Covered::Dense(table) => table[diagonal],
            Covered::Sparse(map, _) => map.get(&diagonal).copied().unwrap_or(0),
        }
    }

    #[inline(always)]
    fn cover(&mut self, diagonal: usize, new_end: usize) {
        let slot = match &mut self.covered {
            Covered::Dense(table) => &mut table[diagonal],
            Covered::Sparse(map, limit) if map.len() < *limit => map.entry(diagonal).or_insert(0),
            Covered::Sparse(map, _) => {
                if let Some(slot) = map.get_mut(&diagonal) {
                    *slot = (*slot).max(new_end + 1);
                }
                return;
            }
        };
        if *slot == 0 {
            self.touched_diagonals.push(diagonal);
        }
        *slot = (*slot).max(new_end + 1);
    }

    fn clear_covered(&mut self, deadline: Option<Instant>) -> bool {
        for (step, diagonal) in self.touched_diagonals.drain(..).enumerate() {
            if super::utils::check_deadline(deadline, step) {
                return false;
            }
            match &mut self.covered {
                Covered::Dense(table) => table[diagonal] = 0,
                Covered::Sparse(map, _) => {
                    map.remove(&diagonal);
                }
            }
        }
        true
    }
}

/// Histogram diff algorithm.
///
/// Diff `old`, between indices `old_range` and `new` between indices `new_range`.
pub fn diff<Old, New, D>(
    d: &mut D,
    old: &Old,
    old_range: Range<usize>,
    new: &New,
    new_range: Range<usize>,
) -> Result<(), D::Error>
where
    Old: Index<usize> + ?Sized,
    New: Index<usize> + ?Sized,
    D: DiffHook,
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
{
    diff_deadline(d, old, old_range, new, new_range, None)
}

/// Histogram diff algorithm with deadline.
///
/// Diff `old`, between indices `old_range` and `new` between indices `new_range`.
///
/// This diff is done with an optional deadline that defines the maximal
/// execution time permitted before it bails and falls back to Myers.
pub fn diff_deadline<Old, New, D>(
    d: &mut D,
    old: &Old,
    old_range: Range<usize>,
    new: &New,
    new_range: Range<usize>,
    deadline: Option<Instant>,
) -> Result<(), D::Error>
where
    Old: Index<usize> + ?Sized,
    New: Index<usize> + ?Sized,
    D: DiffHook,
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
{
    diff_deadline_impl(
        d,
        old,
        old_range,
        new,
        new_range,
        deadline,
        HEURISTIC_OPTIONS,
    )
}

pub(crate) fn diff_deadline_same<Old, New, D>(
    d: &mut D,
    old: &Old,
    old_range: Range<usize>,
    new: &New,
    new_range: Range<usize>,
    deadline: Option<Instant>,
) -> Result<(), D::Error>
where
    Old: Index<usize> + ?Sized,
    New: Index<usize, Output = Old::Output> + ?Sized,
    D: DiffHook,
    Old::Output: Hash + Eq,
{
    diff_deadline_impl(
        d,
        old,
        old_range,
        new,
        new_range,
        deadline,
        DiffOptions {
            shared_hash: true,
            ..HEURISTIC_OPTIONS
        },
    )
}

/// Raw histogram diff algorithm with deadline and without shared heuristics.
pub fn diff_deadline_raw<Old, New, D>(
    d: &mut D,
    old: &Old,
    old_range: Range<usize>,
    new: &New,
    new_range: Range<usize>,
    deadline: Option<Instant>,
) -> Result<(), D::Error>
where
    Old: Index<usize> + ?Sized,
    New: Index<usize> + ?Sized,
    D: DiffHook,
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
{
    diff_deadline_impl(d, old, old_range, new, new_range, deadline, RAW_OPTIONS)
}

fn diff_deadline_impl<Old, New, D>(
    d: &mut D,
    old: &Old,
    old_range: Range<usize>,
    new: &New,
    new_range: Range<usize>,
    deadline: Option<Instant>,
    options: DiffOptions,
) -> Result<(), D::Error>
where
    Old: Index<usize> + ?Sized,
    New: Index<usize> + ?Sized,
    D: DiffHook,
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
{
    if options.run_preflight
        && options.shared_hash
        && preflight::maybe_emit_replace_fast_path(
            d,
            old,
            old_range.clone(),
            new,
            new_range.clone(),
            deadline,
        )?
    {
        return Ok(());
    }

    // Trim before building the shared integer domain. Identical inputs then
    // need no allocation, and sparse edits only remap their changed middle.
    let prefix = common_edge_len(old, old_range.clone(), new, new_range.clone(), deadline, false);
    let old_after_prefix = old_range.start + prefix..old_range.end;
    let new_after_prefix = new_range.start + prefix..new_range.end;
    let suffix = common_edge_len(old, old_after_prefix.clone(), new, new_after_prefix.clone(), deadline, true);
    let old_middle = old_after_prefix.start..old_after_prefix.end - suffix;
    let new_middle = new_after_prefix.start..new_after_prefix.end - suffix;

    if prefix > 0 {
        d.equal(old_range.start, new_range.start, prefix)?;
    }

    // A one sided middle needs neither the integer domain nor the anchor
    // tables; they would be proportional to the remaining side for nothing.
    if old_middle.is_empty() {
        if !new_middle.is_empty() {
            d.insert(old_middle.start, new_middle.start, new_middle.len())?;
        }
    } else if new_middle.is_empty() {
        d.delete(old_middle.start, old_middle.len(), new_middle.start)?;
    } else if old_middle.len().min(new_middle.len()) == 1 {
        if !emit_singleton(d, old, old_middle.clone(), new, new_middle.clone(), deadline)? {
            d.delete(old_middle.start, old_middle.len(), new_middle.start)?;
            d.insert(old_middle.end, new_middle.start, new_middle.len())?;
        }
    } else {
        // Build a shared integer domain so we can use a compact key type while
        // still supporting differing old/new output types.
        let Some(h) = IdentifyDistinct::<usize>::build(
            old,
            old_middle.clone(),
            new,
            new_middle.clone(),
            true,
            options.shared_hash,
            deadline,
        ) else {
            emit_unmatched(d, old_middle, new_middle)?;
            if suffix > 0 {
                d.equal(old_range.end - suffix, new_range.end - suffix, suffix)?;
            }
            return d.finish();
        };
        let mut no_finish_d = NoFinishHook::new(&mut *d);
        diff_deadline_int(
            &mut no_finish_d,
            h.old_lookup(),
            h.old_range(),
            h.new_lookup(),
            h.new_range(),
            h.old_distinct_count(),
            deadline,
            options.use_raw_myers,
        )?;
    }

    if suffix > 0 {
        d.equal(old_range.end - suffix, new_range.end - suffix, suffix)?;
    }

    d.finish()
}

/// Diffs dense integer identifiers where every old value is below
/// `old_distinct`.
#[allow(clippy::too_many_arguments)]
fn diff_deadline_int<Old, New, D>(
    d: &mut D,
    old: &Old,
    old_range: Range<usize>,
    new: &New,
    new_range: Range<usize>,
    old_distinct: usize,
    deadline: Option<Instant>,
    use_raw_myers: bool,
) -> Result<(), D::Error>
where
    Old: Index<usize, Output = usize> + ?Sized,
    New: Index<usize, Output = usize> + ?Sized,
    D: DiffHook,
{
    let mut scratch = Scratch::new(old_distinct, &old_range, &new_range);
    let mut no_finish_d = NoFinishHook::new(d);
    diff_impl(
        &mut no_finish_d,
        old,
        old_range,
        new,
        new_range,
        deadline,
        use_raw_myers,
        &mut scratch,
    )?;
    no_finish_d.into_inner().finish()
}

/// Pending work for [`diff_impl`].
///
/// Histogram diff splits a range around an anchor and diffs both sides.  With
/// many anchors this nests as deep as the number of anchors (for instance
/// when changes are scattered evenly through the input), so the pending work
/// lives on the heap instead of the call stack.
enum Task {
    /// Diff the given ranges.
    Diff {
        old_range: Range<usize>,
        new_range: Range<usize>,
    },
    /// Emit an equal run that has to follow previously queued work.
    Equal {
        old_index: usize,
        new_index: usize,
        len: usize,
    },
}

#[allow(clippy::too_many_arguments)]
fn diff_impl<Old, New, D>(
    d: &mut D,
    old: &Old,
    old_range: Range<usize>,
    new: &New,
    new_range: Range<usize>,
    deadline: Option<Instant>,
    use_raw_myers: bool,
    scratch: &mut Scratch,
) -> Result<(), D::Error>
where
    Old: Index<usize, Output = usize> + ?Sized,
    New: Index<usize, Output = usize> + ?Sized,
    D: DiffHook,
{
    // Tasks are popped from the end, so work that has to be emitted later is
    // pushed first.
    let mut tasks = vec![Task::Diff {
        old_range,
        new_range,
    }];

    while let Some(task) = tasks.pop() {
        let (mut old_range, mut new_range) = match task {
            Task::Diff {
                old_range,
                new_range,
            } => (old_range, new_range),
            Task::Equal {
                old_index,
                new_index,
                len,
            } => {
                d.equal(old_index, new_index, len)?;
                continue;
            }
        };

        if deadline_exceeded(deadline) {
            emit_unmatched(d, old_range, new_range)?;
            continue;
        }

        let prefix = common_edge_len(old, old_range.clone(), new, new_range.clone(), deadline, false);
        if prefix > 0 {
            d.equal(old_range.start, new_range.start, prefix)?;
            old_range.start += prefix;
            new_range.start += prefix;
        }

        let suffix = common_edge_len(old, old_range.clone(), new, new_range.clone(), deadline, true);
        if suffix > 0 {
            old_range.end -= suffix;
            new_range.end -= suffix;
            tasks.push(Task::Equal {
                old_index: old_range.end,
                new_index: new_range.end,
                len: suffix,
            });
        }

        if is_empty_range(&old_range) {
            if !is_empty_range(&new_range) {
                d.insert(old_range.start, new_range.start, new_range.len())?;
            }
            continue;
        }
        if is_empty_range(&new_range) {
            d.delete(old_range.start, old_range.len(), new_range.start)?;
            continue;
        }

        match find_anchor(
            old,
            old_range.clone(),
            new,
            new_range.clone(),
            deadline,
            scratch,
        ) {
            SearchResult::Anchor(anchor) => {
                let old_after = anchor.old_start + anchor.len;
                let new_after = anchor.new_start + anchor.len;
                tasks.push(Task::Diff {
                    old_range: old_after..old_range.end,
                    new_range: new_after..new_range.end,
                });
                tasks.push(Task::Equal {
                    old_index: anchor.old_start,
                    new_index: anchor.new_start,
                    len: anchor.len,
                });
                tasks.push(Task::Diff {
                    old_range: old_range.start..anchor.old_start,
                    new_range: new_range.start..anchor.new_start,
                });
            }
            SearchResult::None => {
                d.delete(old_range.start, old_range.len(), new_range.start)?;
                d.insert(old_range.end, new_range.start, new_range.len())?;
            }
            SearchResult::Fallback => {
                let mut myers_hook = NoFinishHook::new(&mut *d);
                if use_raw_myers {
                    myers::diff_deadline_raw(
                        &mut myers_hook,
                        old,
                        old_range,
                        new,
                        new_range,
                        deadline,
                    )?;
                } else {
                    myers::diff_deadline_same(
                        &mut myers_hook,
                        old,
                        old_range,
                        new,
                        new_range,
                        deadline,
                    )?;
                }
            }
        }
    }

    Ok(())
}

fn find_anchor<Old, New>(
    old: &Old,
    old_range: Range<usize>,
    new: &New,
    new_range: Range<usize>,
    deadline: Option<Instant>,
    scratch: &mut Scratch,
) -> SearchResult
where
    Old: Index<usize, Output = usize> + ?Sized,
    New: Index<usize, Output = usize> + ?Sized,
{
    if deadline_exceeded(deadline) {
        return SearchResult::Fallback;
    }

    // Index the old range.  Walking backwards keeps every occurrence chain in
    // increasing index order, matching the insertion order of a map based
    // bucket list.
    for (step, old_idx) in old_range.clone().rev().enumerate() {
        if super::utils::check_deadline(deadline, step) {
            return SearchResult::Fallback;
        }
        let value = old[old_idx];
        scratch.next[old_idx - scratch.old_base] = scratch.head[value];
        scratch.head[value] = old_idx;
        scratch.count[value] += 1;
    }

    let result = find_anchor_indexed(old, &old_range, new, &new_range, deadline, scratch);

    for (step, old_idx) in old_range.enumerate() {
        if super::utils::check_deadline(deadline, step) {
            return SearchResult::Fallback;
        }
        let value = old[old_idx];
        scratch.head[value] = NONE;
        scratch.count[value] = 0;
    }
    if !scratch.clear_covered(deadline) {
        return SearchResult::Fallback;
    }
    result
}

fn find_anchor_indexed<Old, New>(
    old: &Old,
    old_range: &Range<usize>,
    new: &New,
    new_range: &Range<usize>,
    deadline: Option<Instant>,
    scratch: &mut Scratch,
) -> SearchResult
where
    Old: Index<usize, Output = usize> + ?Sized,
    New: Index<usize, Output = usize> + ?Sized,
{
    let mut has_common = false;
    let mut best: Option<Anchor> = None;
    let mut best_count = usize::MAX;
    let old_mid = old_range.start + old_range.len() / 2;
    let new_mid = new_range.start + new_range.len() / 2;
    let distance_to_middle = |anchor: Anchor| {
        (anchor.old_start + anchor.len / 2).abs_diff(old_mid)
            .saturating_add((anchor.new_start + anchor.len / 2).abs_diff(new_mid))
    };
    let mut best_distance = usize::MAX;

    for new_idx in new_range.clone() {
        if deadline_exceeded(deadline) {
            return SearchResult::Fallback;
        }

        let value = new[new_idx];
        // Values that only occur in the new range have identifiers beyond
        // the old tables.
        let Some(&first) = scratch.head.get(value) else {
            continue;
        };
        if first == NONE {
            continue;
        }

        has_common = true;

        // Similar to git's safety valve for overly frequent lines.
        let candidates_len = scratch.count[value];
        if candidates_len > MAX_CHAIN_LENGTH {
            continue;
        }

        let mut old_idx = first;
        while old_idx != NONE {
            let candidate_old_idx = old_idx;
            old_idx = scratch.next[candidate_old_idx - scratch.old_base];

            // Extending every matching item across the same equal run makes
            // nearly identical inputs quadratic.  Remember the furthest
            // covered new index on each diagonal so every equal run is
            // extended only once.
            let diagonal = scratch.diagonal(candidate_old_idx, new_idx);
            if scratch.covered_end(diagonal) > new_idx {
                continue;
            }

            let mut old_start = candidate_old_idx;
            let mut new_start = new_idx;
            let mut old_end = candidate_old_idx;
            let mut new_end = new_idx;
            let mut min_count = candidates_len;

            while old_start > old_range.start
                && new_start > new_range.start
                && old[old_start - 1] == new[new_start - 1]
            {
                old_start -= 1;
                new_start -= 1;
                if (new_start & 1023 == 0) && deadline_exceeded(deadline) {
                    return SearchResult::Fallback;
                }
                let cnt = scratch.count[old[old_start]];
                if cnt < min_count {
                    min_count = cnt;
                }
            }

            while old_end + 1 < old_range.end
                && new_end + 1 < new_range.end
                && old[old_end + 1] == new[new_end + 1]
            {
                old_end += 1;
                new_end += 1;
                if (new_end & 1023 == 0) && deadline_exceeded(deadline) {
                    return SearchResult::Fallback;
                }
                let cnt = scratch.count[old[old_end]];
                if cnt < min_count {
                    min_count = cnt;
                }
            }

            if new_end > new_idx {
                scratch.cover(diagonal, new_end);
            }

            let len = old_end - old_start + 1;
            let candidate = Anchor {
                old_start,
                new_start,
                len,
            };

            let is_better = match best {
                None => true,
                Some(current) => {
                    candidate.len > current.len
                        || (candidate.len == current.len
                            && (min_count < best_count
                                || (min_count == best_count
                                    && (distance_to_middle(candidate), candidate.old_start, candidate.new_start)
                                        < (best_distance, current.old_start, current.new_start))))
                }
            };

            if is_better {
                // Equal-quality anchors near the middle leave less of the
                // range to scan repeatedly when edits are evenly spaced.
                best_distance = distance_to_middle(candidate);
                best = Some(candidate);
                best_count = min_count;
            }
        }
    }

    if let Some(anchor) = best {
        return SearchResult::Anchor(anchor);
    }

    if has_common {
        SearchResult::Fallback
    } else {
        SearchResult::None
    }
}
