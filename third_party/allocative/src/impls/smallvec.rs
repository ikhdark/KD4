/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "smallvec")]

use smallvec::Array;
use smallvec::SmallVec;

use crate::allocative_trait::Allocative;
use crate::impls::common::PTR_NAME;
use crate::impls::common::UNUSED_CAPACITY_NAME;
use crate::key::Key;
use crate::visitor::Visitor;

impl<A> Allocative for SmallVec<A>
where
    A: Array,
    A::Item: Allocative,
{
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if self.spilled() {
            let mut visitor = visitor.enter_unique(PTR_NAME, std::mem::size_of::<*const A::Item>());
            visit_items(self.as_slice(), &mut visitor);
            visitor.visit_simple(
                UNUSED_CAPACITY_NAME,
                (self.capacity() - self.len()) * std::mem::size_of::<A::Item>(),
            );
            visitor.exit();
        } else {
            visit_items(self.as_slice(), &mut visitor);
        }
        visitor.exit();
    }
}

fn visit_items<T: Allocative>(items: &[T], visitor: &mut Visitor<'_>) {
    const DATA: Key = Key::new("data");
    if T::__allocative_is_trivial() && !items.is_empty() {
        let bytes = std::mem::size_of_val(items);
        visitor.visit_field_with(DATA, bytes, |visitor| {
            visitor.visit_simple(Key::for_type_name::<T>(), bytes);
        });
    } else {
        for item in items {
            visitor.visit_field(DATA, item);
        }
    }
}

#[cfg(test)]
mod tests {
    use smallvec::SmallVec;

    use crate::size_of_unique_allocated_data;

    #[test]
    fn test_capacity_through_spill_truncate_and_shrink() {
        let mut v = SmallVec::<[u64; 4]>::with_capacity(32);
        let bytes = v.capacity() * std::mem::size_of::<u64>();
        assert!(v.is_empty() && v.spilled());
        assert_eq!(size_of_unique_allocated_data(&v), bytes);
        v.push(1);
        assert_eq!(size_of_unique_allocated_data(&v), bytes);
        v.resize(v.capacity(), 2);
        assert_eq!(size_of_unique_allocated_data(&v), bytes);
        v.truncate(2);
        assert!(v.spilled());
        assert_eq!(size_of_unique_allocated_data(&v), bytes);
        v.shrink_to_fit();
        assert!(!v.spilled());
        assert_eq!(size_of_unique_allocated_data(&v), 0);
    }

    #[test]
    fn test_batching_preserves_field_attribution_and_manual_owners() {
        use std::mem::ManuallyDrop;

        let v = SmallVec::<[u8; 2]>::from_slice(&[1, 2, 3]);
        let mut graph = crate::FlameGraphBuilder::default();
        graph.visit_root(&v);
        let text = graph.finish_and_write_flame_graph();
        assert!(
            text.lines().any(|line| line.ends_with(";ptr;data;u8 3")),
            "{text}"
        );

        let mut owners = SmallVec::<[ManuallyDrop<Box<[u8; 20]>>; 1]>::new();
        owners.push(ManuallyDrop::new(Box::new([0; 20])));
        assert_eq!(size_of_unique_allocated_data(&owners), 20);
        owners.reserve(8);
        assert_eq!(
            size_of_unique_allocated_data(&owners),
            owners.capacity() * std::mem::size_of::<Box<[u8; 20]>>() + 20,
        );
        drop(ManuallyDrop::into_inner(owners.pop().unwrap()));
    }

    #[test]
    fn test_inline_and_spilled_child_allocations() {
        let mut v = SmallVec::<[String; 1]>::new();
        v.push(String::with_capacity(31));
        assert_eq!(size_of_unique_allocated_data(&v), v[0].capacity());
        v.reserve(16);
        assert!(v.spilled());
        assert_eq!(
            size_of_unique_allocated_data(&v),
            v.capacity() * std::mem::size_of::<String>() + v[0].capacity(),
        );
    }
}
