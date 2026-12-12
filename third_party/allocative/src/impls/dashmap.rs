/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "dashmap")]

use std::hash::{BuildHasher, Hash};
use std::mem;

use dashmap::{DashMap, DashSet};

use crate::impls::common::{CAPACITY_NAME, DATA_NAME, KEY_NAME, PTR_NAME, UNUSED_CAPACITY_NAME, VALUE_NAME};
use crate::{Allocative, Key, Visitor};

// DashMap's raw API exposes both map and set shards (the set's value is ()).
macro_rules! visit_shards {
    ($shards:expr, $visitor:ident, $entry_size:expr, $entry:expr) => {{
        let shards = $shards;
        $visitor.visit_simple(Key::new("shards"), mem::size_of_val(shards));
        for shard in shards {
            let Some(table) = shard.try_read() else {
                $visitor.mark_incomplete("DashMap/DashSet shard busy");
                continue;
            };
            let mut capacity = $visitor.enter(CAPACITY_NAME, table.allocation_info().1.size());
            let visit_entry = $entry;
            // SAFETY: The shard read guard prevents changes to the table and its
            // buckets throughout iteration, including when borrowing each bucket.
            for bucket in unsafe { table.iter() } {
                let (key, value) = unsafe { bucket.as_ref() };
                visit_entry(&mut capacity, key, value.get());
            }
            capacity.visit_simple(UNUSED_CAPACITY_NAME, (table.capacity() - table.len()) * $entry_size);
        }
        $visitor.mark_incomplete("DashMap/DashSet hasher heap state is opaque");
    }};
}

// Each readable shard is internally consistent; this is not an atomic snapshot.
// Element visitors run with a read guard, so must not try to take its write
// lock or introduce a lock-order cycle. A busy shard is skipped, not waited on.
impl<K: Allocative + Eq + Hash, V: Allocative, S: BuildHasher + Clone> Allocative
    for DashMap<K, V, S>
{
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        let mut ptr = visitor.enter_unique(PTR_NAME, mem::size_of::<*const ()>());
        visit_shards!(self.shards(), ptr, mem::size_of::<(K, V)>(),
            |capacity: &mut Visitor<'_>, key: &K, value: &V| {
                capacity.visit_field(KEY_NAME, key);
                capacity.visit_field(VALUE_NAME, value);
            });
    }
}

impl<T: Allocative + Eq + Hash, S: BuildHasher + Clone> Allocative for DashSet<T, S> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        let mut ptr = visitor.enter_unique(PTR_NAME, mem::size_of::<*const ()>());
        visit_shards!(self.shards(), ptr, mem::size_of::<T>(),
            |capacity: &mut Visitor<'_>, key: &T, _: &()| {
                capacity.visit_field(DATA_NAME, key);
            });
    }
}
