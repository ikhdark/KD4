use alloc::vec::Vec;
use core::hash::Hash;

use crate::algorithms::utils::stable_hash;
use crate::common::ratio_from_counts;
use crate::types::IntKeyMap;

use super::DiffableStrRef;

// Upper bound without examining the tokens.
pub fn upper_seq_ratio(old_len: usize, new_len: usize) -> f32 {
    ratio_from_counts(old_len.min(new_len), old_len, new_len)
}

/// Multiset upper bound: counts matching tokens without regard to order.
pub struct QuickSeqRatio<'a, T: DiffableStrRef + ?Sized> {
    counts: IntKeyMap<u64, Vec<(&'a T, usize)>>,
    len: usize,
}

impl<'a, T: DiffableStrRef + Hash + Eq + ?Sized> QuickSeqRatio<'a, T> {
    pub fn new(seq: &[&'a T]) -> QuickSeqRatio<'a, T> {
        let mut counts = IntKeyMap::<u64, Vec<(&T, usize)>>::default();
        for &word in seq {
            let bucket = counts.entry(stable_hash(word)).or_default();
            if let Some((_, count)) = bucket.iter_mut().find(|(candidate, _)| *candidate == word) {
                *count += 1;
            } else {
                bucket.push((word, 1));
            }
        }
        QuickSeqRatio {
            counts,
            len: seq.len(),
        }
    }

    pub fn calc(&self, seq: &[&T]) -> f32 {
        let mut available = IntKeyMap::<u64, Vec<(&T, usize)>>::default();
        let mut matches = 0usize;
        for &word in seq {
            let hash = stable_hash(word);
            let bucket = available.entry(hash).or_default();
            let count = if let Some((_, count)) =
                bucket.iter_mut().find(|(candidate, _)| *candidate == word)
            {
                count
            } else {
                let initial = self
                    .counts
                    .get(&hash)
                    .and_then(|source_bucket| {
                        source_bucket.iter().find(|(candidate, _)| *candidate == word)
                    })
                    .map_or(0, |(_, count)| *count);
                bucket.push((word, initial));
                &mut bucket.last_mut().unwrap().1
            };
            if *count > 0 {
                *count -= 1;
                matches += 1;
            }
        }

        ratio_from_counts(matches, self.len, seq.len())
    }
}

#[test]
fn audit_repeated_tokens_are_bounded_by_total_count() {
    use crate::{DiffableStr, TextDiff};

    let query = "ab".repeat(500);
    let candidate = "xxaxb".repeat(200);
    let query_tokens = query.tokenize_chars();
    let candidate_tokens = candidate.tokenize_chars();
    let bound = QuickSeqRatio::new(&query_tokens).calc(&candidate_tokens);
    assert_eq!(bound, 0.4);
    std::println!("P03 repeated-query multiset bound={bound}; cutoff=0.6");
    assert!(bound >= TextDiff::from_slices(&query_tokens, &candidate_tokens).ratio());
    assert_eq!(QuickSeqRatio::new(&query_tokens).calc(&query_tokens), 1.0);
}
