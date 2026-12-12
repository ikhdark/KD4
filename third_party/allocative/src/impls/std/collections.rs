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
