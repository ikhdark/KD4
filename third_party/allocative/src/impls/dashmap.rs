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

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Weak};

    use super::*;
    use crate::{FlameGraphBuilder, estimate_unique_allocated_data};

    #[test]
    fn busy_shard_is_skipped_without_waiting() {
        let map = DashMap::with_shard_amount(4);
        map.insert(1_u32, 2_u32);
        let expected = mem::size_of_val(map.shards());
        let held = map.get_mut(&1).unwrap();
        let mut builder = FlameGraphBuilder::default();
        builder.visit_root(&map);
        let output = builder.finish();
        assert_eq!(mem::size_of_val(&map) + expected, output.flamegraph().total_size());
        assert!(output.warnings_str().contains("shard busy"));
        assert!(!estimate_unique_allocated_data(&map).complete);
        drop(held);
        let mut builder = FlameGraphBuilder::default();
        builder.visit_root(&map);
        let output = builder.finish();
        assert!(output.flamegraph().total_size() > mem::size_of_val(&map) + expected);
        assert!(!output.warnings_str().contains("shard busy"));
    }

    #[test]
    fn empty_and_populated_shard_storage_is_counted() {
        let set = DashSet::<u32>::new();
        assert_eq!(mem::size_of_val(set.shards()), estimate_unique_allocated_data(&set).bytes);
        for value in 0..200u32 {
            set.insert(value);
        }
        for value in 0..100u32 {
            set.remove(&value);
        }
        let expected = mem::size_of_val(set.shards()) + set.shards().iter()
            .map(|shard| shard.read().allocation_info().1.size()).sum::<usize>();
        assert_eq!(expected, estimate_unique_allocated_data(&set).bytes);
    }

    #[test]
    fn callbacks_run_under_read_guard_and_reentrant_try_write_returns_locked() {
        struct Reentrant(Weak<DashMap<u32, Reentrant>>);
        impl Allocative for Reentrant {
            fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
                assert!(self.0.upgrade().unwrap().try_get_mut(&1).is_locked());
                visitor.visit_simple_sized::<Self>();
            }
        }
        let map = Arc::new(DashMap::with_shard_amount(4));
        map.insert(1, Reentrant(Arc::downgrade(&map)));
        let mut builder = FlameGraphBuilder::default();
        builder.visit_root(&*map);
        let output = builder.finish();
        assert!(!output.warnings_str().contains("Incorrect size declaration"));
    }

    #[test]
    fn independent_shard_mutation_is_counted_under_that_shards_guard() {
        use std::sync::{Mutex, mpsc};
        use std::time::Duration;

        type Gate = (mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>);
        struct Value(Option<Gate>);
        impl Allocative for Value {
            fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
                if let Some((entered, updated)) = &self.0 {
                    entered.send(()).unwrap();
                    updated.lock().unwrap().recv_timeout(Duration::from_secs(2)).unwrap();
                }
                visitor.visit_simple_sized::<Self>();
            }
        }

        let map = DashMap::<u32, Value>::with_shard_amount(4);
        let first = (0..100).find(|k| map.determine_map(k) == 0).unwrap();
        let mut keys = (0..10000).filter(|k| map.determine_map(k) == 3);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (updated_tx, updated_rx) = mpsc::channel();
        map.insert(first, Value(Some((entered_tx, Mutex::new(updated_rx)))));

        let output = std::thread::scope(|scope| {
            let writer_map = &map;
            scope.spawn(move || {
                entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                for key in keys.by_ref().take(256) {
                    writer_map.insert(key, Value(None));
                }
                updated_tx.send(()).unwrap();
            });
            let mut builder = FlameGraphBuilder::default();
            builder.visit_root(&map);
            builder.finish()
        });
        let allocations = mem::size_of_val(map.shards()) + map.shards().iter()
            .map(|shard| shard.read().allocation_info().1.size()).sum::<usize>();
        assert_eq!(257, map.len());
        assert_eq!(mem::size_of_val(&map) + allocations, output.flamegraph().total_size());
        assert!(!output.warnings_str().contains("Incorrect size declaration"), "{}", output.warnings_str());
    }
}
