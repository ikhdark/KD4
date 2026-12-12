//! Hunt-style diff algorithm.
//!
//! This implementation follows the classic Hunt family approach by building
//! match lists for the new sequence and then tracking k-candidates with a
//! threshold array and backpointers.
//!
//! In practice this is close to the Hunt–Szymanski variant (descending match
//! list processing).
//!
//! * time: `O((N + R) log L)` where `R` is the number of matching pairs
//! * space: `O(N + M + R)`
//!
//! # Heuristics
//!
//! See [`crate::algorithms`] for shared heuristics and the
//! `diff_deadline_raw` API.

use alloc::vec::Vec;
use core::hash::Hash;
use core::ops::{Index, Range};

use crate::types::{IntKeyMap, int_key_map_with_capacity};

use crate::algorithms::utils::{HashBucket, check_deadline, common_edge_len, emit_singleton, emit_unmatched, is_empty_range};
use crate::algorithms::{DiffHook, IdentifyDistinct, NoFinishHook, myers, preflight};
use crate::deadline_support::{Instant, deadline_exceeded};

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

#[derive(Clone, Copy)]
struct Candidate {
    old_index: usize,
    new_index: usize,
    // `usize::MAX` is the end-of-chain sentinel.  Avoiding `Option<usize>`
    // keeps each candidate to three machine words instead of four.
    prev: usize,
}

/// Hunt-style diff algorithm.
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

/// Hunt-style diff algorithm with deadline.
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

/// Raw Hunt-style diff algorithm with deadline and without shared heuristics.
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

    // A one sided middle needs neither the integer domain nor a match list;
    // both would be proportional to the remaining side for nothing.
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
        // Build a shared integer domain first so we can use a compact key type
        // for match lists while supporting differing old/new output types.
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
/// `old_distinct`; new values at or above it cannot match anything.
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
    if is_empty_range(&old_range) && is_empty_range(&new_range) {
        d.finish()?;
        return Ok(());
    } else if is_empty_range(&new_range) {
        d.delete(old_range.start, old_range.len(), new_range.start)?;
        d.finish()?;
        return Ok(());
    } else if is_empty_range(&old_range) {
        d.insert(old_range.start, new_range.start, new_range.len())?;
        d.finish()?;
        return Ok(());
    }

    let common_prefix_len = common_edge_len(old, old_range.clone(), new, new_range.clone(), deadline, false);
    let common_suffix_len = common_edge_len(
        old,
        old_range.start + common_prefix_len..old_range.end,
        new,
        new_range.start + common_prefix_len..new_range.end,
        deadline,
        true,
    );

    if common_prefix_len == old_range.len() && (old_range.len() == new_range.len()) {
        d.equal(old_range.start, new_range.start, old_range.len())?;
        d.finish()?;
        return Ok(());
    }

    let old_mid_range =
        (old_range.start + common_prefix_len)..(old_range.end.saturating_sub(common_suffix_len));
    let new_mid_range =
        (new_range.start + common_prefix_len)..(new_range.end.saturating_sub(common_suffix_len));

    if common_prefix_len > 0 {
        d.equal(old_range.start, new_range.start, common_prefix_len)?;
    }

    if is_empty_range(&old_mid_range) {
        if !is_empty_range(&new_mid_range) {
            d.insert(
                old_mid_range.start,
                new_mid_range.start,
                new_mid_range.len(),
            )?;
        }
    } else if is_empty_range(&new_mid_range) {
        d.delete(
            old_mid_range.start,
            old_mid_range.len(),
            new_mid_range.start,
        )?;
    } else if let Some(match_list) =
        build_match_list(new, new_mid_range.clone(), old_distinct, deadline)
    {
        if let Some(anchors) = hunt_anchors(
            old,
            old_mid_range.clone(),
            new_mid_range.len(),
            &match_list,
            deadline,
        ) {
            emit_anchored_script(
                d,
                old_mid_range.start,
                old_mid_range.end,
                new_mid_range.start,
                new_mid_range.end,
                &anchors,
                deadline,
            )?;
        } else {
            let mut no_finish_d = NoFinishHook::new(&mut *d);
            if use_raw_myers {
                myers::diff_deadline_raw(
                    &mut no_finish_d,
                    old,
                    old_mid_range,
                    new,
                    new_mid_range,
                    deadline,
                )?;
            } else {
                myers::diff_deadline_same(
                    &mut no_finish_d,
                    old,
                    old_mid_range,
                    new,
                    new_mid_range,
                    deadline,
                )?;
            }
        }
    } else {
        let mut no_finish_d = NoFinishHook::new(&mut *d);
        if use_raw_myers {
            myers::diff_deadline_raw(
                &mut no_finish_d,
                old,
                old_mid_range,
                new,
                new_mid_range,
                deadline,
            )?;
        } else {
            myers::diff_deadline_same(
                &mut no_finish_d,
                old,
                old_mid_range,
                new,
                new_mid_range,
                deadline,
            )?;
        }
    }

    if common_suffix_len > 0 {
        d.equal(
            old_range.end - common_suffix_len,
            new_range.end - common_suffix_len,
            common_suffix_len,
        )?;
    }

    d.finish()
}

fn build_match_list<New>(
    new: &New,
    new_range: Range<usize>,
    old_distinct: usize,
    deadline: Option<Instant>,
) -> Option<IntKeyMap<usize, HashBucket<usize>>>
where
    New: Index<usize, Output = usize> + ?Sized,
{
    // Only values with an old counterpart are inserted, so the map holds at
    // most `old_distinct` keys.
    let mut rv =
        int_key_map_with_capacity::<usize, HashBucket<usize>>(new_range.len().min(old_distinct));
    for new_index in new_range {
        if deadline_exceeded(deadline) {
            return None;
        }
        // Values without an old counterpart can never be looked up.
        if new[new_index] >= old_distinct {
            continue;
        }
        if let Some(positions) = rv.get_mut(&new[new_index]) {
            positions.push(new_index);
        } else {
            rv.insert(new[new_index], HashBucket::new(new_index));
        }
    }
    Some(rv)
}

fn lower_bound(slice: &[usize], value: usize) -> usize {
    let mut lo = 0;
    let mut hi = slice.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if slice[mid] < value {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

fn hunt_anchors<Old>(
    old: &Old,
    old_range: Range<usize>,
    new_len: usize,
    match_list: &IntKeyMap<usize, HashBucket<usize>>,
    deadline: Option<Instant>,
) -> Option<Vec<(usize, usize)>>
where
    Old: Index<usize, Output = usize> + ?Sized,
{
    const MAX_MATCH_PAIRS_PER_INPUT_ITEM: usize = 64;
    const MAX_MATCH_PAIRS: usize = 1_000_000;

    // The budget scales with the total input size (the match list only
    // covers new items that have an old counterpart).
    let max_match_pairs = old_range
        .len()
        .saturating_add(new_len)
        .saturating_mul(MAX_MATCH_PAIRS_PER_INPUT_ITEM)
        .min(MAX_MATCH_PAIRS);
    let mut match_pairs = 0usize;
    for old_index in old_range.clone() {
        if deadline_exceeded(deadline) {
            return None;
        }
        if let Some(new_indexes) = match_list.get(&old[old_index]) {
            match_pairs = match_pairs.saturating_add(new_indexes.len());
            if match_pairs > max_match_pairs {
                // Highly repetitive inputs make R (and the candidate chain)
                // quadratic. Myers handles these cases with bounded linear
                // memory and is usually faster, so use it as a safety valve
                // before allocating a partial candidate chain.
                return None;
            }
        }
    }

    let mut thresh = Vec::new();
    let mut links = Vec::new();
    let mut candidates = Vec::new();
    // Real world inputs consist mostly of long equal runs.  Each match in
    // such a run lands one threshold slot after the previous match, so try
    // that slot before paying for a binary search.
    let mut last_k = usize::MAX;

    for old_index in old_range {
        if deadline_exceeded(deadline) {
            return None;
        }

        if let Some(new_indexes) = match_list.get(&old[old_index]) {
            for (step, &new_index) in new_indexes.iter().rev().enumerate() {
                if check_deadline(deadline, step) {
                    return None;
                }
                let guess = last_k.wrapping_add(1);
                let k = if guess <= thresh.len()
                    && (guess == 0 || thresh[guess - 1] < new_index)
                    && (guess == thresh.len() || new_index <= thresh[guess])
                {
                    guess
                } else {
                    lower_bound(&thresh, new_index)
                };
                last_k = k;

                if k == thresh.len() || new_index < thresh[k] {
                    let prev = if k > 0 { links[k - 1] } else { usize::MAX };
                    let candidate_index = candidates.len();
                    candidates.push(Candidate {
                        old_index,
                        new_index,
                        prev,
                    });

                    if k == thresh.len() {
                        thresh.push(new_index);
                        links.push(candidate_index);
                    } else {
                        thresh[k] = new_index;
                        links[k] = candidate_index;
                    }
                }
            }
        }
    }

    let mut anchors = Vec::with_capacity(links.len());
    let mut ptr = if let Some(ptr) = links.last().copied() {
        ptr
    } else {
        return Some(anchors);
    };

    loop {
        if check_deadline(deadline, anchors.len()) {
            return None;
        }
        let c = candidates[ptr];
        anchors.push((c.old_index, c.new_index));
        if c.prev == usize::MAX {
            break;
        }
        ptr = c.prev;
    }

    anchors.reverse();
    Some(anchors)
}

fn emit_anchored_script<D>(
    d: &mut D,
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_end: usize,
    anchors: &[(usize, usize)],
    deadline: Option<Instant>,
) -> Result<(), D::Error>
where
    D: DiffHook,
{
    let mut old_index = old_start;
    let mut new_index = new_start;
    let mut anchor_ptr = 0;

    while anchor_ptr < anchors.len() && !deadline_exceeded(deadline) {
        let run_old_start = anchors[anchor_ptr].0;
        let run_new_start = anchors[anchor_ptr].1;

        if old_index < run_old_start {
            d.delete(old_index, run_old_start - old_index, new_index)?;
            old_index = run_old_start;
        }

        if new_index < run_new_start {
            d.insert(old_index, new_index, run_new_start - new_index)?;
        }

        let mut run_len = 1;
        anchor_ptr += 1;
        while anchor_ptr < anchors.len()
            && !check_deadline(deadline, run_len)
            && anchors[anchor_ptr].0 == run_old_start + run_len
            && anchors[anchor_ptr].1 == run_new_start + run_len
        {
            run_len += 1;
            anchor_ptr += 1;
        }

        d.equal(run_old_start, run_new_start, run_len)?;
        old_index = run_old_start + run_len;
        new_index = run_new_start + run_len;
    }

    if old_index < old_end {
        d.delete(old_index, old_end - old_index, new_index)?;
        old_index = old_end;
    }

    if new_index < new_end {
        d.insert(old_index, new_index, new_end - new_index)?;
    }

    Ok(())
}
