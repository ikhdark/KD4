//! Patience diff algorithm.
//!
//! * time: `O(N log N + M log M + (N+M)D)`
//! * space: `O(N+M)`
//!
//! Tends to give more human-readable outputs. See [Bram Cohen's blog
//! post](https://bramcohen.livejournal.com/73318.html) describing it.
//!
//! This is based on the patience implementation of [pijul](https://pijul.org/)
//! by Pierre-Étienne Meunier.
//!
//! # Heuristics
//!
//! See [`crate::algorithms`] for shared heuristics and the
//! `diff_deadline_raw` API.
use core::hash::Hash;
use core::ops::{Index, Range};

use crate::algorithms::{DiffHook, NoFinishHook, Replace, myers, preflight};
use crate::deadline_support::{Instant, deadline_exceeded};

use super::utils::{UniqueItem, check_deadline, common_edge_len, emit_unmatched, unique_at_deadline};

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

/// Patience diff algorithm.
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
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
    D: DiffHook,
{
    diff_deadline(d, old, old_range, new, new_range, None)
}

/// Patience diff algorithm with deadline.
///
/// Diff `old`, between indices `old_range` and `new` between indices `new_range`.
///
/// This diff is done with an optional deadline that defines the maximal
/// execution time permitted before it bails and falls back to an approximation.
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
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
    D: DiffHook,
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

/// Raw patience diff algorithm with deadline and without shared heuristics.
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
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
    D: DiffHook,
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
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
    D: DiffHook,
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

    // A one sided input has no anchors; emit it without building the maps.
    if old_range.is_empty() || new_range.is_empty() {
        if !new_range.is_empty() {
            d.insert(old_range.start, new_range.start, new_range.len())?;
        } else if !old_range.is_empty() {
            d.delete(old_range.start, old_range.len(), new_range.start)?;
        }
        return d.finish();
    }

    if old_range.len().min(new_range.len()) == 1 {
        return myers::diff_deadline_raw(d, old, old_range, new, new_range, deadline);
    }

    // Uniqueness is computed over complete ranges: a common edge can
    // disqualify an otherwise unique interior anchor.
    if old_range.len() == new_range.len() {
        let prefix = common_edge_len(old, old_range.clone(), new, new_range.clone(), deadline, false);
        if prefix == old_range.len() {
            d.equal(old_range.start, new_range.start, prefix)?;
            return d.finish();
        }
    }

    let anchors = unique_at_deadline(old, old_range.clone(), deadline)
        .and_then(|old| Some((old, unique_at_deadline(new, new_range.clone(), deadline)?)));
    let Some((old_indexes, new_indexes)) = anchors else {
        emit_unmatched(d, old_range, new_range)?;
        return d.finish();
    };

    let mut patience_d = Replace::new(Patience {
        d,
        old,
        old_current: old_range.start,
        old_end: old_range.end,
        old_indexes: &old_indexes,
        new,
        new_current: new_range.start,
        new_end: new_range.end,
        new_indexes: &new_indexes,
        deadline,
        use_raw_myers: options.use_raw_myers,
        shared_hash: options.shared_hash,
    });

    if options.use_raw_myers {
        myers::diff_deadline_raw(
            &mut patience_d,
            &old_indexes,
            0..old_indexes.len(),
            &new_indexes,
            0..new_indexes.len(),
            deadline,
        )?;
    } else {
        // Anchor hash implementations use the underlying lookup output.
        myers::diff_deadline_with_hash(
            &mut patience_d,
            &old_indexes,
            0..old_indexes.len(),
            &new_indexes,
            0..new_indexes.len(),
            deadline,
            options.shared_hash,
        )?;
    }
    Ok(())
}

struct Patience<'old, 'new, 'd, Old: ?Sized, New: ?Sized, D> {
    d: &'d mut D,
    old: &'old Old,
    old_current: usize,
    old_end: usize,
    old_indexes: &'old [UniqueItem<'old, Old>],
    new: &'new New,
    new_current: usize,
    new_end: usize,
    new_indexes: &'new [UniqueItem<'new, New>],
    deadline: Option<Instant>,
    use_raw_myers: bool,
    shared_hash: bool,
}

impl<'old, 'new, 'd, Old, New, D> DiffHook for Patience<'old, 'new, 'd, Old, New, D>
where
    D: DiffHook + 'd,
    Old: Index<usize> + ?Sized + 'old,
    New: Index<usize> + ?Sized + 'new,
    Old::Output: Hash + Eq,
    New::Output: PartialEq<Old::Output> + Hash + Eq,
{
    type Error = D::Error;
    fn equal(&mut self, old_base: usize, new_base: usize, len: usize) -> Result<(), D::Error> {
        let mut i = 0;
        while i < len {
            if deadline_exceeded(self.deadline) {
                break;
            }
            let old_start = self.old_indexes[old_base + i].original_index();
            let new_start = self.new_indexes[new_base + i].original_index();
            let mut run = 1;
            while i + run < len
                && !check_deadline(self.deadline, run)
                && self.old_indexes[old_base + i + run].original_index() == old_start + run
                && self.new_indexes[new_base + i + run].original_index() == new_start + run
            {
                run += 1;
            }

            let prefix = common_edge_len(
                self.old, self.old_current..old_start, self.new, self.new_current..new_start,
                self.deadline, false,
            );
            let old_gap = self.old_current + prefix..old_start;
            let new_gap = self.new_current + prefix..new_start;
            if old_gap.is_empty() && new_gap.is_empty() {
                self.d.equal(self.old_current, self.new_current, prefix + run)?;
            } else {
                if prefix > 0 {
                    self.d.equal(self.old_current, self.new_current, prefix)?;
                }
                let mut no_finish = NoFinishHook::new(&mut self.d);
                if self.use_raw_myers {
                    myers::diff_deadline_raw(&mut no_finish, self.old, old_gap, self.new, new_gap, self.deadline)?;
                } else {
                    myers::diff_deadline_with_hash(
                        &mut no_finish, self.old, old_gap, self.new, new_gap, self.deadline,
                        self.shared_hash,
                    )?;
                }
                self.d.equal(old_start, new_start, run)?;
            }
            self.old_current = old_start + run;
            self.new_current = new_start + run;
            i += run;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), D::Error> {
        if self.old_current == self.old_end && self.new_current == self.new_end {
            return self.d.finish();
        }
        if self.use_raw_myers {
            myers::diff_deadline_raw(
                self.d,
                self.old,
                self.old_current..self.old_end,
                self.new,
                self.new_current..self.new_end,
                self.deadline,
            )
        } else {
            myers::diff_deadline(
                self.d,
                self.old,
                self.old_current..self.old_end,
                self.new,
                self.new_current..self.new_end,
                self.deadline,
            )
        }
    }
}

#[test]
fn test_patience_coalesces_contiguous_anchors() {
    use crate::algorithms::Capture;

    let old: alloc::vec::Vec<_> = (0..4096).collect();
    let mut new = old.clone();
    new[4095] = 4096;
    let mut d = Capture::new();
    diff_deadline_raw(&mut d, &old, 0..old.len(), &new, 0..new.len(), None).unwrap();
    assert_eq!(d.ops().len(), 3);
    assert_eq!(d.ops()[0].old_range(), 0..4095);
    assert_eq!(d.ops()[0].new_range(), 0..4095);
    assert_eq!(d.ops()[0].tag(), crate::DiffTag::Equal);

    #[cfg(feature = "std")]
    {
        let mut d = Capture::new();
        diff_deadline(
            &mut d, &old, 0..old.len(), &old, 0..old.len(),
            Some(Instant::now() + core::time::Duration::from_secs(60)),
        ).unwrap();
        assert_eq!(d.ops().len(), 1);
        assert_eq!(d.ops()[0].old_range(), 0..old.len());
        assert_eq!(d.ops()[0].tag(), crate::DiffTag::Equal);
    }
}

#[test]
fn test_patience() {
    let a: &[usize] = &[11, 1, 2, 2, 3, 4, 4, 4, 5, 47, 19];
    let b: &[usize] = &[10, 1, 2, 2, 8, 9, 4, 4, 7, 47, 18];

    let mut d = Replace::new(crate::algorithms::Capture::new());
    diff(&mut d, a, 0..a.len(), b, 0..b.len()).unwrap();

    insta::assert_debug_snapshot!(d.into_inner().ops());
}

#[test]
fn test_uniqueness_includes_common_edges() {
    let old = [1, 1, 0, 0];
    let new = [0, 1, 1, 0];
    let mut d = Replace::new(crate::algorithms::Capture::new());
    diff(&mut d, &old, 0..old.len(), &new, 0..new.len()).unwrap();

    assert_eq!(
        d.into_inner().into_ops(),
        vec![
            crate::DiffOp::Insert {
                old_index: 0,
                new_index: 0,
                new_len: 1,
            },
            crate::DiffOp::Equal {
                old_index: 0,
                new_index: 1,
                len: 2,
            },
            crate::DiffOp::Delete {
                old_index: 2,
                old_len: 1,
                new_index: 3,
            },
            crate::DiffOp::Equal {
                old_index: 3,
                new_index: 3,
                len: 1,
            },
        ]
    );
}

#[test]
fn test_patience_out_of_bounds_bug() {
    // this used to be a bug
    let a: &[usize] = &[1, 2, 3, 4];
    let b: &[usize] = &[1, 2, 3];

    let mut d = Replace::new(crate::algorithms::Capture::new());
    diff(&mut d, a, 0..a.len(), b, 0..b.len()).unwrap();

    insta::assert_debug_snapshot!(d.into_inner().ops());
}

#[test]
fn test_finish_called() {
    struct HasRunFinish(bool);

    impl DiffHook for HasRunFinish {
        type Error = ();
        fn finish(&mut self) -> Result<(), Self::Error> {
            self.0 = true;
            Ok(())
        }
    }

    let mut d = HasRunFinish(false);
    let slice = &[1, 2];
    let slice2 = &[1, 2, 3];
    diff(&mut d, slice, 0..slice.len(), slice2, 0..slice2.len()).unwrap();
    assert!(d.0);

    let mut d = HasRunFinish(false);
    let slice = &[1, 2];
    diff(&mut d, slice, 0..slice.len(), slice, 0..slice.len()).unwrap();
    assert!(d.0);

    let mut d = HasRunFinish(false);
    let slice: &[u8] = &[];
    diff(&mut d, slice, 0..slice.len(), slice, 0..slice.len()).unwrap();
    assert!(d.0);
}
