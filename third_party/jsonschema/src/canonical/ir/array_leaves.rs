use crate::canonical::ir::{
    drop_subsumed as prune, ArrayLeaf, BoundCardinality, Bounds, ContainsFacet, Distinctness,
    LengthBounds, Schema,
};

/// Array leaves merged per distinctness state and item schema, free of subsumed windows.
/// A read caches a projection, not a new batch: absorbed or widened leaves must not affect the
/// result of later inserts. Removing leaves explicitly starts a new batch from the survivors.
#[derive(Debug, Clone, Default)]
pub(crate) struct ArrayLeaves {
    leaves: Vec<ArrayLeaf>,
    canonical: Option<Vec<ArrayLeaf>>,
}

impl ArrayLeaves {
    pub(crate) fn insert(&mut self, mut leaf: ArrayLeaf) {
        if !leaf.contains.is_sorted() {
            leaf.contains.sort_unstable();
        }
        self.canonical = None;
        self.leaves.push(leaf);
    }

    pub(crate) fn clear(&mut self) {
        self.leaves.clear();
        self.canonical = None;
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&ArrayLeaf) -> bool) {
        // Test the canonical leaves, as callers use their settled bounds to move or remove them.
        // A no-op retain still leaves the original batch intact.
        let old_len = self.as_slice().len();
        if let Some(canonical) = &mut self.canonical {
            canonical.retain(keep);
            if canonical.len() != old_len {
                self.leaves.clone_from(canonical);
            }
        } else {
            self.leaves.retain(&mut keep);
        }
    }

    /// Merging never removes the last leaf, so this reads the batch without canonicalizing.
    pub(crate) fn is_empty(&self) -> bool {
        self.leaves.is_empty()
    }

    pub(crate) fn as_slice(&mut self) -> &[ArrayLeaf] {
        if self.leaves.len() < 2 {
            return &self.leaves;
        }
        self.canonical
            .get_or_insert_with(|| canonicalize(self.leaves.clone()))
    }
}

impl IntoIterator for ArrayLeaves {
    type Item = ArrayLeaf;
    type IntoIter = std::vec::IntoIter<ArrayLeaf>;

    fn into_iter(self) -> Self::IntoIter {
        self.canonical
            .unwrap_or_else(|| canonicalize(self.leaves))
            .into_iter()
    }
}

fn canonicalize(leaves: Vec<ArrayLeaf>) -> Vec<ArrayLeaf> {
    if leaves.len() < 2 {
        return leaves;
    }
    let mut leaves = merge(leaves);
    extend_over_bare_windows(&mut leaves);
    hand_off_empty(&mut leaves);
    // Extending can overlap the windows of leaves sharing their facets; fold those again.
    let mut leaves = merge(leaves);
    absorb_trivially_distinct(&mut leaves);
    absorb_trivially_conforming(&mut leaves);
    drop_subsumed(&mut leaves);
    debug_assert!(!leaves.is_empty(), "merging emptied the leaves");
    leaves
}

/// Fold the length windows of leaves that agree on distinctness and the item schema.
/// e.g.  anyOf [
///         {"type": "array", "uniqueItems": true, "maxItems": 2},
///         {"type": "array", "uniqueItems": true, "minItems": 3}
///       ]  =>  {"type": "array", "uniqueItems": true}
///
/// One demanding distinct items admits fewer arrays, so those leaves stay apart.
/// e.g.  anyOf [
///         {"type": "array", "uniqueItems": true, "minItems": 5},
///         {"type": "array", "maxItems": 2}
///       ]  =>  unchanged
fn merge(mut leaves: Vec<ArrayLeaf>) -> Vec<ArrayLeaf> {
    if leaves.len() < 2 {
        return leaves;
    }
    leaves.sort_by(|left, right| {
        (left.distinctness, &left.prefix, &left.items, &left.contains).cmp(&(
            right.distinctness,
            &right.prefix,
            &right.items,
            &right.contains,
        ))
    });
    let mut merged: Vec<ArrayLeaf> = Vec::with_capacity(leaves.len());
    let mut windows: Vec<LengthBounds> = Vec::new();
    let mut facets: Option<Facets> = None;
    for leaf in leaves {
        if facets.as_ref().is_none_or(|group| {
            group.distinctness != leaf.distinctness
                || group.prefix != leaf.prefix
                || group.items != leaf.items
                || group.contains != leaf.contains
        }) {
            flush_group(&mut merged, facets.take(), &mut windows);
            facets = Some(Facets {
                distinctness: leaf.distinctness,
                prefix: leaf.prefix,
                items: leaf.items,
                contains: leaf.contains,
            });
        }
        windows.push(leaf.lengths);
    }
    flush_group(&mut merged, facets, &mut windows);
    merged
}

/// The facets shared by a merge group; only the length window differs within one.
struct Facets {
    distinctness: Distinctness,
    prefix: Vec<Schema>,
    items: Option<Schema>,
    contains: Vec<ContainsFacet>,
}

/// Emit one leaf per merged window, all carrying the group's facets.
fn flush_group(
    merged: &mut Vec<ArrayLeaf>,
    facets: Option<Facets>,
    windows: &mut Vec<LengthBounds>,
) {
    let Some(Facets {
        distinctness,
        prefix,
        items,
        contains,
    }) = facets
    else {
        return;
    };
    let mut lengths = Bounds::merge_all(std::mem::take(windows));
    let last = lengths.pop().expect("a group holds at least one window");
    for window in lengths {
        merged.push(ArrayLeaf {
            lengths: window,
            distinctness,
            prefix: prefix.clone(),
            items: items.clone(),
            contains: contains.clone(),
        });
    }
    merged.push(ArrayLeaf {
        lengths: last,
        distinctness,
        prefix,
        items,
        contains,
    });
}

/// Whether the leaf admits every array whose length sits in its window.
fn constrains_only_length(leaf: &ArrayLeaf) -> bool {
    matches!(leaf.distinctness, Distinctness::Unconstrained)
        && leaf.prefix.is_empty()
        && leaf.items.is_none()
        && leaf.contains.is_empty()
}

/// Widen a facet-carrying window over a bare sibling window it touches: the lengths gained lie
/// inside the bare window, which admits those arrays with any content, so the union is unchanged.
/// The boundary between the two then has one form, whatever the facet leaf's window said.
/// ```text
/// e.g.  anyOf [
///         {"type": "array", "maxItems": 1},
///         {"type": "array", "items": {"type": "integer"}, "minItems": 2}
///       ]  =>  anyOf [
///         {"type": "array", "maxItems": 1},
///         {"type": "array", "items": {"type": "integer"}}
///       ]
/// ```
fn extend_over_bare_windows(leaves: &mut [ArrayLeaf]) {
    let one = BoundCardinality::from(1);
    let bare = Bounds::merge_all(
        leaves
            .iter()
            .filter_map(|leaf| {
                if constrains_only_length(leaf) {
                    return Some(leaf.lengths.clone());
                }
                // An earlier union may already have absorbed a bare short window into this
                // branch. Recover the lengths for which that branch still accepts every array.
                if leaf.distinctness == Distinctness::AllDistinct
                    && leaf.items.is_none()
                    && leaf.prefix.is_empty()
                    && leaf.contains.is_empty()
                    && leaf.lengths.minimum.as_ref().is_none_or(|min| min <= &one)
                {
                    return Some(leaf.lengths.clone().intersect(LengthBounds {
                        minimum: None,
                        maximum: Some(one.clone()),
                    }));
                }
                None
            })
            .collect(),
    );
    if bare.is_empty() {
        return;
    }
    for leaf in leaves.iter_mut() {
        if constrains_only_length(leaf) {
            continue;
        }
        // A grown window can reach the next bare window, so retry until none applies.
        loop {
            let mut grown = false;
            for window in &bare {
                let merged = Bounds::merge_all(vec![leaf.lengths.clone(), window.clone()]);
                if let Ok([merged]) = <[_; 1]>::try_from(merged) {
                    if merged != leaf.lengths {
                        leaf.lengths = merged;
                        grown = true;
                    }
                }
            }
            if !grown {
                break;
            }
        }
    }
}

/// Whether the empty array satisfies all facets except the length window.
fn facets_accept_empty(leaf: &ArrayLeaf) -> bool {
    leaf.distinctness != Distinctness::SomeRepeated
        && leaf.contains.iter().all(|facet| {
            facet.minimum.as_ref().is_some_and(BoundCardinality::is_zero)
        })
}

fn accepts_empty(leaf: &ArrayLeaf) -> bool {
    facets_accept_empty(leaf)
        && leaf.lengths.minimum.as_ref().is_none_or(BoundCardinality::is_zero)
}

/// Drop a `minItems: 1` when another branch admits the empty array: the drop adds only `[]`, which
/// that branch accepts. The empty array vacuously satisfies any item schema.
/// ```text
/// e.g.  anyOf [
///         {"type": "array", "uniqueItems": true, "minItems": 1},
///         {"type": "array", "items": {"type": "integer"}}
///       ]  =>  anyOf [
///         {"type": "array", "uniqueItems": true},
///         {"type": "array", "items": {"type": "integer"}}
///       ]
/// ```
fn hand_off_empty(leaves: &mut [ArrayLeaf]) {
    if !leaves.iter().any(accepts_empty) {
        return;
    }
    let one = BoundCardinality::from(1);
    for leaf in leaves.iter_mut() {
        if leaf.lengths.minimum.as_ref() == Some(&one) {
            leaf.lengths.minimum = None;
        }
    }
}

/// A window of at most one item holds nothing that can repeat, so its arrays are distinct already:
/// widen a neighbouring leaf that demands distinctness over it.
/// e.g.  anyOf [
///         {"type": "array", "maxItems": 1},
///         {"type": "array", "uniqueItems": true, "minItems": 2}
///       ]  =>  {"type": "array", "uniqueItems": true}
///
/// A gap between the two leaves keeps them apart, since the lengths between them admit repeats.
/// e.g.  anyOf [
///         {"type": "array", "maxItems": 1},
///         {"type": "array", "uniqueItems": true, "minItems": 4}
///       ]  =>  unchanged
fn absorb_trivially_distinct(leaves: &mut Vec<ArrayLeaf>) {
    let Some(trivial) = leaves.iter().position(|leaf| {
        constrains_only_length(leaf)
            && leaf
                .lengths
                .maximum
                .as_ref()
                .is_some_and(|max| *max <= BoundCardinality::from(1))
    }) else {
        return;
    };
    let window = leaves[trivial].lengths.clone();
    // Merging the pair yields one window exactly when they overlap or touch. An element-constrained
    // leaf cannot widen over arrays of one item, whose element it never checked; a `contains` leaf
    // cannot widen over the empty array, which its demand rejects.
    let Some((target, widened)) = leaves.iter().enumerate().find_map(|(index, leaf)| {
        // A demand for a repeat is not met there, so only a demand for distinct elements widens.
        let met_by_short_arrays = match leaf.distinctness {
            Distinctness::AllDistinct => true,
            Distinctness::Unconstrained | Distinctness::SomeRepeated => false,
        };
        if !met_by_short_arrays
            || leaf.items.is_some()
            || !leaf.prefix.is_empty()
            || !leaf.contains.is_empty()
        {
            return None;
        }
        let mut merged = Bounds::merge_all(vec![leaf.lengths.clone(), window.clone()]);
        (merged.len() == 1).then(|| (index, merged.pop().expect("a merged window")))
    }) else {
        return;
    };
    leaves[target].lengths = widened;
    leaves.remove(trivial);
}

/// A window of no items holds only the empty array, whose elements satisfy any item schema
/// vacuously: widen a neighbouring item-constrained leaf over it.
/// ```text
/// e.g.  anyOf [
///         {"const": []},
///         {"type": "array", "items": {"type": "integer"}, "minItems": 1}
///       ]  =>  {"type": "array", "items": {"type": "integer"}}
/// ```
///
/// A gap between the two windows keeps them apart: widening would admit the lengths between them.
/// ```text
/// e.g.  anyOf [
///         {"const": []},
///         {"type": "array", "items": {"type": "integer"}, "minItems": 2}
///       ]  =>  unchanged
/// ```
fn absorb_trivially_conforming(leaves: &mut Vec<ArrayLeaf>) {
    let Some(trivial) = leaves.iter().position(|leaf| {
        constrains_only_length(leaf)
            && leaf
                .lengths
                .maximum
                .as_ref()
                .is_some_and(BoundCardinality::is_zero)
    }) else {
        return;
    };
    let window = leaves[trivial].lengths.clone();
    // Merging the pair yields one window exactly when they overlap or touch. Only targets whose
    // other facets already admit the empty array can absorb the whole window.
    let Some((target, widened)) = leaves
        .iter()
        .enumerate()
        .filter(|(_, leaf)| {
            (leaf.items.is_some() || !leaf.prefix.is_empty()) && facets_accept_empty(leaf)
        })
        .find_map(|(index, leaf)| {
            let merged = Bounds::merge_all(vec![leaf.lengths.clone(), window.clone()]);
            match <[_; 1]>::try_from(merged) {
                Ok([widened]) => Some((index, widened)),
                Err(_) => None,
            }
        })
    else {
        return;
    };
    leaves[target].lengths = widened;
    leaves.remove(trivial);
}

/// Drop a leaf whose arrays another leaf already admits: a window that contains it, saying nothing
/// about distinctness the leaf does not say too.
/// e.g.  anyOf [
///         {"type": "array"},
///         {"type": "array", "uniqueItems": true}
///       ]  =>  {"type": "array"}
fn drop_subsumed(leaves: &mut Vec<ArrayLeaf>) {
    let one = BoundCardinality::from(1);
    prune(
        leaves,
        |leaf| Some((leaf.lengths.minimum.clone(), leaf.lengths.maximum.clone())),
        |_, other, _, leaf| {
            // A one-item window is already distinct. Check this and the indexed length window
            // before comparing any per-index schemas or demands.
            let looser_distinctness = match other.distinctness {
                Distinctness::Unconstrained => true,
                Distinctness::AllDistinct => {
                    leaf.distinctness == Distinctness::AllDistinct
                        || leaf.lengths.maximum.as_ref().is_some_and(|max| max <= &one)
                }
                Distinctness::SomeRepeated => leaf.distinctness == Distinctness::SomeRepeated,
            };
            if !looser_distinctness {
                return false;
            }
            // Equality, or a strict prefix/subset of constraints, is the only implication we
            // recognize here. Matching counts must cover precisely the same schema and window.
            let free_of_distinctness = other.distinctness == Distinctness::Unconstrained
                && leaf.distinctness != Distinctness::Unconstrained;
            let same_elements = free_of_distinctness
                && other.items == leaf.items
                && other.prefix == leaf.prefix
                && other.contains == leaf.contains;
            let looser_items = other.items.is_none()
                && (leaf.items.is_some()
                    || leaf.prefix.len() > other.prefix.len()
                    || leaf.contains.len() > other.contains.len())
                && leaf.prefix.starts_with(&other.prefix)
                && contains_all(&leaf.contains, &other.contains);
            same_elements || looser_items
        },
    );
}

/// Both slices are sorted when inserted. Reusing a matching facet preserves the original
/// membership (not multiplicity) test if a facet is repeated.
fn contains_all(facets: &[ContainsFacet], demands: &[ContainsFacet]) -> bool {
    debug_assert!(facets.is_sorted() && demands.is_sorted());
    let mut rest = facets;
    demands.iter().all(|demand| {
        while let Some((first, tail)) = rest.split_first() {
            match first.cmp(demand) {
                std::cmp::Ordering::Less => rest = tail,
                std::cmp::Ordering::Equal => return true,
                std::cmp::Ordering::Greater => return false,
            }
        }
        false
    })
}
