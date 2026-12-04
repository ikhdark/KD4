/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::mem::size_of;

use crate::allocative_trait::Allocative;
use crate::impls::common::KEY_NAME;
use crate::impls::common::PTR_NAME;
use crate::impls::common::VALUE_NAME;
use crate::key::Key;
use crate::visitor::Visitor;

const STORAGE: Key = Key::new("storage");
const HASHER: Key = Key::new("hasher");
const OPAQUE_HASHER: Key = Key::new("hash builder not visited");
const HASH_ESTIMATE: Key = Key::new("HashMap/HashSet backing storage estimated from capacity");
const BTREE_ESTIMATE: Key = Key::new("BTreeMap/BTreeSet node storage estimated from live entries");

fn visit_map_slots<'a, K: Allocative + 'a, V: Allocative + 'a>(
    visitor: &mut Visitor<'_>,
    len: usize,
    entries: impl IntoIterator<Item = (&'a K, &'a V)>,
) {
    let key_leaf = K::__allocative_is_trivial();
    let value_leaf = V::__allocative_is_trivial();
    if key_leaf {
        visitor.visit_simple(KEY_NAME, len * size_of::<K>());
    }
    if value_leaf {
        visitor.visit_simple(VALUE_NAME, len * size_of::<V>());
    }
    // For leaf-only sparse hash maps, do not scan the empty buckets at all.
    if !key_leaf || !value_leaf {
        for (key, value) in entries {
            if !key_leaf {
                visitor.visit_field(KEY_NAME, key);
            }
            if !value_leaf {
                visitor.visit_field(VALUE_NAME, value);
            }
        }
    }
}

fn visit_set_slots<'a, K: Allocative + 'a>(
    visitor: &mut Visitor<'_>,
    len: usize,
    entries: impl IntoIterator<Item = &'a K>,
) {
    if K::__allocative_is_trivial() {
        visitor.visit_simple(KEY_NAME, len * size_of::<K>());
    } else {
        for key in entries {
            visitor.visit_field(KEY_NAME, key);
        }
    }
}

impl<K: Allocative, V: Allocative> Allocative for BTreeMap<K, V> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete(BTREE_ESTIMATE);
        if !self.is_empty() {
            let mut visitor = visitor.enter_unique(PTR_NAME, size_of::<*const ()>());
            // The nodes store keys and values, not (K, V) tuple buckets. Only the
            // initialized slots are visible; node overhead (even a retained empty
            // node) and spare slots must not be inferred from a private std layout.
            let mut visitor =
                visitor.enter(STORAGE, self.len() * (size_of::<K>() + size_of::<V>()));
            visit_map_slots(&mut visitor, self.len(), self);
        }
    }
}

impl<K: Allocative> Allocative for BTreeSet<K> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete(BTREE_ESTIMATE);
        if !self.is_empty() {
            let mut visitor = visitor.enter_unique(PTR_NAME, size_of::<*const ()>());
            let mut visitor = visitor.enter(STORAGE, self.len() * size_of::<K>());
            visit_set_slots(&mut visitor, self.len(), self);
        }
    }
}

// Public capacity counts guaranteed usable slots, not raw buckets. Estimate
// one occupancy byte and a whole padded bucket per usable slot. The real
// bucket count, control suffix and allocator/layout overhead are not public.
fn hash_storage<T>(capacity: usize) -> usize {
    capacity.saturating_mul(size_of::<T>() + 1)
}

fn visit_hash_map_body<K: Allocative, V: Allocative, S>(
    map: &HashMap<K, V, S>,
    visitor: &mut Visitor<'_>,
) {
    let capacity = map.capacity();
    // Even capacity 0 can be a lower bound after deletion leaves tombstones.
    visitor.mark_incomplete(HASH_ESTIMATE);
    if capacity != 0 {
        let mut visitor = visitor.enter_unique(PTR_NAME, size_of::<*const ()>());
        let mut visitor = visitor.enter(STORAGE, hash_storage::<(K, V)>(capacity));
        visit_map_slots(&mut visitor, map.len(), map);
    }
}

fn visit_hash_set_body<K: Allocative, S>(set: &HashSet<K, S>, visitor: &mut Visitor<'_>) {
    let capacity = set.capacity();
    // Even capacity 0 can be a lower bound after deletion leaves tombstones.
    visitor.mark_incomplete(HASH_ESTIMATE);
    if capacity != 0 {
        let mut visitor = visitor.enter_unique(PTR_NAME, size_of::<*const ()>());
        let mut visitor = visitor.enter(STORAGE, hash_storage::<K>(capacity));
        visit_set_slots(&mut visitor, set.len(), set);
    }
}

impl<K: Allocative, V: Allocative, S> Allocative for HashMap<K, V, S> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete(OPAQUE_HASHER);
        visit_hash_map_body(self, &mut visitor);
    }
}

impl<K: Allocative, S> Allocative for HashSet<K, S> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete(OPAQUE_HASHER);
        visit_hash_set_body(self, &mut visitor);
    }
}

/// A custom field visitor for a standard hash map with an `Allocative` hash builder.
///
/// Use with `#[allocative(visit = allocative::visit_std_hash_map_with_hasher)]`.
/// The blanket `Allocative` implementation cannot visit a hash builder with no
/// `Allocative` bound. Backing table storage remains a capacity-based estimate.
pub fn visit_std_hash_map_with_hasher<K: Allocative, V: Allocative, S: Allocative>(
    map: &HashMap<K, V, S>,
    visitor: &mut Visitor<'_>,
) {
    let mut visitor = visitor.enter_self(map);
    visitor.visit_field(HASHER, map.hasher());
    visit_hash_map_body(map, &mut visitor);
}

/// Like [`visit_std_hash_map_with_hasher`], for a standard hash set.
pub fn visit_std_hash_set_with_hasher<K: Allocative, S: Allocative>(
    set: &HashSet<K, S>,
    visitor: &mut Visitor<'_>,
) {
    let mut visitor = visitor.enter_self(set);
    visitor.visit_field(HASHER, set.hasher());
    visit_hash_set_body(set, &mut visitor);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate as allocative;
    use crate::{FlameGraphBuilder, estimate_unique_allocated_data, size_of_unique_allocated_data};
    use std::hash::{BuildHasher, DefaultHasher};

    #[test]
    fn all_four_collections_count_their_backing_storage() {
        let tree_map = BTreeMap::from([(1_u64, 2_u64)]);
        let tree_set = BTreeSet::from([1_u64]);
        let hash_map = HashMap::from([(1_u64, 2_u64)]);
        let hash_set = HashSet::from([1_u64]);
        assert_eq!(
            size_of_unique_allocated_data(&tree_map),
            2 * size_of::<u64>()
        );
        assert_eq!(size_of_unique_allocated_data(&tree_set), size_of::<u64>());
        assert!(size_of_unique_allocated_data(&hash_map) >= 2 * size_of::<u64>());
        assert!(size_of_unique_allocated_data(&hash_set) >= size_of::<u64>());

        for root in [
            &tree_map as &dyn Allocative,
            &tree_set,
            &hash_map,
            &hash_set,
        ] {
            assert!(!estimate_unique_allocated_data(root).complete);
            let mut builder = FlameGraphBuilder::default();
            builder.visit_root(root);
            let warnings = builder.finish().warnings();
            assert!(warnings.contains("storage estimated"), "{warnings}");
            assert!(!warnings.contains("Incorrect size"), "{warnings}");
        }
    }

    #[test]
    fn reserved_and_sparse_hash_storage_uses_padded_slots() {
        assert_eq!(size_of_unique_allocated_data(&HashMap::<u8, u64>::new()), 0);
        let mut map = HashMap::<u8, u64>::with_capacity(5000);
        let bytes = map.capacity() * (size_of::<(u8, u64)>() + 1);
        assert_eq!(size_of_unique_allocated_data(&map), bytes);
        map.insert(1, 2);
        assert_eq!(size_of_unique_allocated_data(&map), bytes);
        map.remove(&1);
        assert!(size_of_unique_allocated_data(&map) >= 5000 * size_of::<(u8, u64)>());

        assert_eq!(size_of_unique_allocated_data(&HashSet::<()>::new()), 0);
        let set = HashSet::<()>::with_capacity(5000);
        assert_eq!(size_of_unique_allocated_data(&set), set.capacity());
    }

    #[test]
    fn nested_entry_allocations_survive_sparse_and_btree_estimates() {
        let mut map = HashMap::<u32, Vec<u8>>::with_capacity(5000);
        let represented = size_of_unique_allocated_data(&map);
        let value = Vec::with_capacity(73);
        let capacity = value.capacity();
        map.insert(1, value);
        assert_eq!(size_of_unique_allocated_data(&map), represented + capacity);

        let tree = BTreeMap::from([(1_u32, Vec::<u8>::with_capacity(73))]);
        assert_eq!(
            size_of_unique_allocated_data(&tree),
            size_of::<u32>() + size_of::<Vec<u8>>() + tree[&1].capacity()
        );
    }

    #[test]
    fn custom_hash_builder_field_visitors_account_for_builder_once() {
        #[derive(crate::Allocative)]
        struct Builder(Vec<u8>);
        impl BuildHasher for Builder {
            type Hasher = DefaultHasher;
            fn build_hasher(&self) -> Self::Hasher {
                DefaultHasher::new()
            }
        }

        #[derive(crate::Allocative)]
        struct Profiled {
            #[allocative(visit = crate::visit_std_hash_map_with_hasher)]
            map: HashMap<u8, u8, Builder>,
            #[allocative(visit = crate::visit_std_hash_set_with_hasher)]
            set: HashSet<u8, Builder>,
        }

        let map = HashMap::with_hasher(Builder(Vec::with_capacity(1024)));
        let set = HashSet::with_hasher(Builder(Vec::with_capacity(128)));
        let bytes = map.hasher().0.capacity() + set.hasher().0.capacity();
        assert_eq!(size_of_unique_allocated_data(&map), 0);
        assert_eq!(size_of_unique_allocated_data(&set), 0);

        let estimate = estimate_unique_allocated_data(&Profiled { map, set });
        assert_eq!(estimate.bytes, bytes);
        assert!(!estimate.complete); // Only the table storage is still estimated.
        let mut builder = FlameGraphBuilder::default();
        let profiled = Profiled {
            map: HashMap::with_hasher(Builder(Vec::with_capacity(1024))),
            set: HashSet::with_hasher(Builder(Vec::with_capacity(128))),
        };
        builder.visit_root(&profiled);
        let warnings = builder.finish().warnings();
        assert!(
            warnings.contains(HASH_ESTIMATE.as_static_str()),
            "{warnings}"
        );
        assert!(
            !warnings.contains(OPAQUE_HASHER.as_static_str()),
            "{warnings}"
        );

        // No Allocative trait or BuildHasher bound is added to the blanket visitor.
        let custom = HashMap::<u8, u8, _>::with_hasher(());
        assert_eq!(size_of_unique_allocated_data(&custom), 0);
    }
}
