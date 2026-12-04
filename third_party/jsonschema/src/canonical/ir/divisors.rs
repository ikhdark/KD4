//! The divisors a numeric leaf admits values of.
use std::sync::OnceLock;

use super::BoundRational;

/// Divisors every admitted value is a multiple of.
///
/// `members` keeps the sorted, deduplicated original divisors, so future intersections always
/// start with the same arithmetic inputs regardless of grouping. `folded` caches the canonical
/// view on first use rather than refolding at each step of a growing intersection.
#[derive(Debug, Clone, Default)]
pub(crate) struct Divisors {
    members: Vec<BoundRational>,
    folded: OnceLock<Vec<BoundRational>>,
}

// Two sets constrain the same values exactly when they fold alike, and the folded form is what a
// leaf is emitted and sorted by, so it is what equality and order read.
impl PartialEq for Divisors {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for Divisors {}

impl std::hash::Hash for Divisors {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl PartialOrd for Divisors {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Divisors {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_slice().cmp(other.as_slice())
    }
}

impl Divisors {
    pub(crate) fn one(step: BoundRational) -> Self {
        Self {
            members: vec![step],
            folded: OnceLock::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    /// The divisors as a leaf is emitted and compared by.
    pub(crate) fn as_slice(&self) -> &[BoundRational] {
        if self.members.len() < 2 {
            return &self.members;
        }
        self.folded.get_or_init(|| fold(self.members.clone()))
    }

    /// The divisor standing for the whole set, when one does.
    pub(crate) fn sole(&self) -> Option<&BoundRational> {
        match self.as_slice() {
            [step] => Some(step),
            _ => None,
        }
    }

    /// The divisors admitting exactly the values both sets do.
    pub(crate) fn intersect(mut self, mut other: Self) -> Self {
        if self.members.len() < other.members.len() {
            std::mem::swap(&mut self, &mut other);
        }
        for member in other.members {
            if let Err(index) = self.members.binary_search(&member) {
                self.members.insert(index, member);
                // A duplicate does not change the cached view.
                self.folded.take();
            }
        }
        self
    }

    /// The divisors still constraining a whole value; the rest every integer already meets.
    pub(crate) fn over_integers(mut self) -> Self {
        let old_len = self.members.len();
        self.members.retain(|step| !step.is_vacuous_over_integers());
        if self.members.len() != old_len {
            self.folded.take();
        }
        self
    }

    /// Whether the interval holds a value every divisor admits. A folded divisor constrains more
    /// than the ones it came from, so the answer is taken on the folded set.
    pub(crate) fn admit_between(
        &self,
        minimum: Option<&super::BoundNumber>,
        maximum: Option<&super::BoundNumber>,
    ) -> bool {
        self.as_slice()
            .iter()
            .all(|step| step.admits_between(minimum, maximum))
    }

    /// Whether `value` is a multiple of every divisor, as the validator decides it.
    pub(crate) fn divide(&self, value: &serde_json::Number) -> bool {
        self.members.iter().all(|step| step.divides(value))
    }

    /// Whether every value the `other` divisors admit is also a multiple of all of these. Divisors
    /// taking different arithmetic are left incomparable, since neither stands for the other.
    pub(crate) fn divide_all(&self, other: &Self) -> bool {
        self.as_slice().iter().all(|step| {
            other
                .as_slice()
                .iter()
                .any(|finer| step.shares_arithmetic(finer) && step.divides_divisor(finer))
        })
    }
}

/// Divisors no admitted value is a multiple of.
///
/// The dual of [`Divisors`]: each member bars its multiples, so the set demands every one of its
/// exclusions at once and folds the other way — a member whose multiples another member's already cover is
/// dropped, where [`Divisors`] folds a pair up to their least common multiple.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ExcludedDivisors {
    members: Vec<BoundRational>,
}

impl ExcludedDivisors {
    pub(crate) fn one(step: BoundRational) -> Self {
        Self::from_members(vec![step])
    }

    /// The only way to build a set, so the dominated members can never linger.
    /// e.g.  not multipleOf 2, not multipleOf 4  =>  not multipleOf 2
    ///       (every multiple of 4 is a multiple of 2, so the wider bar covers it)
    fn from_members(mut members: Vec<BoundRational>) -> Self {
        members.sort();
        members.dedup();
        // A divisor is at most its multiples, so a dominator sorts before what it dominates and one
        // forward pass keeps exactly the undominated members.
        let mut kept: Vec<BoundRational> = Vec::with_capacity(members.len());
        for member in members {
            if !kept
                .iter()
                .any(|prior| prior.shares_arithmetic(&member) && prior.divides_divisor(&member))
            {
                kept.push(member);
            }
        }
        Self { members: kept }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    pub(crate) fn as_slice(&self) -> &[BoundRational] {
        &self.members
    }

    /// The exclusions barring exactly the values either set bars.
    pub(crate) fn intersect(mut self, other: Self) -> Self {
        self.members.extend(other.members);
        Self::from_members(self.members)
    }

    /// Whether `value` is a multiple of any barred divisor, as the validator decides it.
    pub(crate) fn bars(&self, value: &serde_json::Number) -> bool {
        self.members.iter().any(|step| step.divides(value))
    }

    /// Whether every value the demanded divisors admit is barred, which leaves the leaf empty.
    pub(crate) fn conflicts(&self, demanded: &Divisors) -> bool {
        self.members.iter().any(|barred| {
            demanded
                .as_slice()
                .iter()
                .any(|step| barred.shares_arithmetic(step) && barred.divides_divisor(step))
        })
    }

    /// Whether every integer is a multiple of some barred divisor, which leaves no integer at all.
    pub(crate) fn empties_integers(&self) -> bool {
        self.members
            .iter()
            .any(BoundRational::is_vacuous_over_integers)
    }

    /// Whether every value these exclusions bar, `other` bars too.
    pub(crate) fn bars_no_more_than(&self, other: &Self) -> bool {
        self.members.iter().all(|barred| {
            other
                .members
                .iter()
                .any(|finer| finer.shares_arithmetic(barred) && finer.divides_divisor(barred))
        })
    }
}

/// Fold pairs one divisor can stand for until none is left. Folding starts from the sorted set and
/// always takes the first foldable pair, so the divisors a leaf was built from decide the result
/// and the order they arrived in does not.
fn fold(mut divisors: Vec<BoundRational>) -> Vec<BoundRational> {
    // Divisors without an exact rational sort first and cannot participate in either arithmetic
    // rewrite. Keep them for membership/emission, but don't probe pairs involving them.
    let first_exact = divisors.partition_point(|step| step.exact_value().is_none());
    // Folding drops a divisor and stripping shrinks one, so neither can run forever.
    loop {
        if let Some((left, right, lcm)) = first_foldable_pair(&divisors[first_exact..]) {
            divisors[first_exact + left] = lcm;
            divisors.remove(first_exact + right);
        } else if let Some((index, stripped)) = first_strippable(&divisors[first_exact..]) {
            divisors[first_exact + index] = stripped;
        } else {
            break;
        }
        divisors[first_exact..].sort_unstable();
        divisors.dedup();
    }
    // Every multiple of a whole divisor is whole, so "whole" beside one adds nothing.
    if divisors
        .iter()
        .any(|step| step.admits_only_whole() && !step.is_identity())
    {
        divisors.retain(|step| !step.is_identity());
    }
    divisors
}

/// The first divisor carrying factors another already supplies, in sorted order.
fn first_strippable(divisors: &[BoundRational]) -> Option<(usize, BoundRational)> {
    divisors.iter().enumerate().find_map(|(index, step)| {
        divisors
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .find_map(|(_, other)| step.without_factors_of(other))
            .map(|stripped| (index, stripped))
    })
}

fn first_foldable_pair(divisors: &[BoundRational]) -> Option<(usize, usize, BoundRational)> {
    divisors.iter().enumerate().find_map(|(left, step)| {
        divisors
            .iter()
            .enumerate()
            .skip(left + 1)
            .find_map(|(right, other)| step.checked_lcm(other).map(|lcm| (left, right, lcm)))
    })
}
