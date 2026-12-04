/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "slab")]

use std::mem;

use slab::Slab;

use crate::Allocative;
use crate::Key;
use crate::Visitor;
use crate::impls::common::PTR_NAME;
use crate::impls::common::UNUSED_CAPACITY_NAME;

impl<T: Allocative> Allocative for Slab<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if self.capacity() != 0 {
            // Entry<T> is private. Every slot must hold either T or a usize
            // free-list link and be aligned for both; the discriminant may
            // increase the real stride beyond this guaranteed lower bound.
            let align = mem::align_of::<T>().max(mem::align_of::<usize>());
            let stride = mem::size_of::<T>()
                .max(mem::size_of::<usize>())
                .next_multiple_of(align);
            visitor
                .mark_incomplete("Slab slot layout is not exposed; slot bytes are a lower bound");
            let mut backing = visitor.enter_unique(PTR_NAME, mem::size_of::<*const T>());
            let mut slots = backing.enter(Key::new("slots"), self.capacity() * stride);
            // Slab::iter otherwise scans historical vacant slots even when empty.
            if !self.is_empty() {
                // Slab::iter can scan vacant slots after the last occupied entry.
                slots.visit_iter(self.iter().take(self.len()).map(|(_key, value)| value));
            }
            slots.visit_simple(
                UNUSED_CAPACITY_NAME,
                (self.capacity() - self.len()) * stride,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::mem;
    use std::mem::ManuallyDrop;

    use slab::Slab;

    use crate as allocative;
    use crate::Allocative;
    use crate::estimate_unique_allocated_data;

    #[derive(Allocative)]
    #[repr(align(64))]
    struct Aligned(u8);

    #[test]
    fn test_reserved_zst_and_occupied_slots() {
        fn check<T: Allocative>(value: T, minimum_stride: usize) {
            let mut data = Slab::with_capacity(122);
            let expected = data.capacity() * minimum_stride;
            assert!(!estimate_unique_allocated_data(&data).complete);
            assert_eq!(estimate_unique_allocated_data(&data).bytes, expected);
            let index = data.insert(value);
            assert_eq!(estimate_unique_allocated_data(&data).bytes, expected);
            data.remove(index);
            assert_eq!(estimate_unique_allocated_data(&data).bytes, expected);
        }
        check((), mem::size_of::<usize>());
        check(1u8, mem::size_of::<usize>());
        check(Aligned(1), 64);
        assert!(estimate_unique_allocated_data(&Slab::<()>::new()).complete);
    }

    #[test]
    fn test_sparse_slab_traverses_live_owners_without_drop_glue() {
        let mut data = Slab::with_capacity(128);
        for _ in 0..64 {
            data.insert(ManuallyDrop::new(Box::new([1u8; 37])));
        }
        for i in 1..64 {
            drop(ManuallyDrop::into_inner(data.remove(i)));
        }
        let backed = data.capacity() * mem::size_of::<usize>();
        assert_eq!(estimate_unique_allocated_data(&data).bytes, backed + 37);
        drop(ManuallyDrop::into_inner(data.remove(0)));
        assert_eq!(estimate_unique_allocated_data(&data).bytes, backed);
    }
}
