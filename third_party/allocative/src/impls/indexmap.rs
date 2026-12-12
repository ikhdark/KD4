/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "indexmap")]

use std::mem;

use indexmap::IndexMap;
use indexmap::IndexSet;

use crate::Allocative;
use crate::Key;
use crate::Visitor;
use crate::impls::common::DATA_NAME;
use crate::impls::common::KEY_NAME;
use crate::impls::common::UNUSED_CAPACITY_NAME;
use crate::impls::common::VALUE_NAME;
use crate::impls::hashbrown_util::index_table_minimum;

fn visit_storage<B: ?Sized>(
    visitor: &mut Visitor<'_>,
    capacity: usize,
    len: usize,
    slice: &B,
    fields_size: usize,
    visit: impl FnOnce(&mut Visitor<'_>),
) {
    let live_bytes = mem::size_of_val(slice);
    let stride = if len == 0 {
        // The IndexMap 2.x bucket stores these fields and a cached usize hash.
        // Its public transparent slice exposes the actual alignment.
        (mem::size_of::<usize>() + fields_size).next_multiple_of(mem::align_of_val(slice))
    } else {
        live_bytes / len
    };
    // Public capacity is the lower of the dense vector's capacity and the
    // index table's usable capacity. Neither physical capacity is exposed.
    visitor.mark_incomplete("IndexMap/IndexSet report lower bounds for their backing allocations");
    let spare_bytes = (capacity - len) * stride;
    {
        let mut data = visitor.enter_unique(DATA_NAME, mem::size_of::<*const ()>());
        let mut slots = data.enter(Key::new("entries"), live_bytes + spare_bytes);
        visit(&mut slots);
        slots.visit_simple(UNUSED_CAPACITY_NAME, spare_bytes);
    }
    if capacity != 0 {
        let mut indices = visitor.enter_unique(Key::new("raw_table"), mem::size_of::<*const ()>());
        indices.visit_simple(Key::new("alloc"), index_table_minimum(capacity));
    }
}

impl<T: Allocative, S> Allocative for IndexSet<T, S> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete("IndexSet custom hasher state is not visited");
        visit_index_set_body(self, &mut visitor);
    }
}

fn visit_index_set_body<T: Allocative, S>(value: &IndexSet<T, S>, visitor: &mut Visitor<'_>) {
    visit_storage(
        visitor,
        value.capacity(),
        value.len(),
        value.as_slice(),
        mem::size_of::<T>(),
        |data| {
            for v in value {
                data.visit_field(VALUE_NAME, v);
            }
        },
    );
}

impl<K: Allocative, V: Allocative, S> Allocative for IndexMap<K, V, S> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visitor.mark_incomplete("IndexMap custom hasher state is not visited");
        visit_index_map_body(self, &mut visitor);
    }
}

fn visit_index_map_body<K: Allocative, V: Allocative, S>(
    value: &IndexMap<K, V, S>,
    visitor: &mut Visitor<'_>,
) {
    visit_storage(
        visitor,
        value.capacity(),
        value.len(),
        value.as_slice(),
        mem::size_of::<K>() + mem::size_of::<V>(),
        |data| {
            for (k, v) in value {
                data.visit_field(KEY_NAME, k);
                data.visit_field(VALUE_NAME, v);
            }
        },
    );
}

/// Profile an IndexMap field whose hash builder owns allocations.
/// Use this as an `#[allocative(visit = allocative::visit_index_map_with_hasher)]`
/// callback; it keeps the same backing-storage lower bound as the default impl.
pub fn visit_index_map_with_hasher<K: Allocative, V: Allocative, S: Allocative>(
    value: &IndexMap<K, V, S>,
    visitor: &mut Visitor<'_>,
) {
    let mut visitor = visitor.enter_self(value);
    visit_index_map_body(value, &mut visitor);
    visitor.visit_field(Key::new("hasher"), value.hasher());
}

/// Like [`visit_index_map_with_hasher`], for an IndexSet field.
pub fn visit_index_set_with_hasher<T: Allocative, S: Allocative>(
    value: &IndexSet<T, S>,
    visitor: &mut Visitor<'_>,
) {
    let mut visitor = visitor.enter_self(value);
    visit_index_set_body(value, &mut visitor);
    visitor.visit_field(Key::new("hasher"), value.hasher());
}
