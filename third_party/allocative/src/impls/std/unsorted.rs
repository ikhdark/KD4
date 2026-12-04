/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::VecDeque;
use std::convert::Infallible;
use std::ffi::OsStr;
use std::marker::PhantomData;
use std::mem;
use std::num::NonZeroI8;
use std::num::NonZeroI16;
use std::num::NonZeroI32;
use std::num::NonZeroI64;
use std::num::NonZeroI128;
use std::num::NonZeroIsize;
use std::num::NonZeroU8;
use std::num::NonZeroU16;
use std::num::NonZeroU32;
use std::num::NonZeroU64;
use std::num::NonZeroU128;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use crate::allocative_trait::Allocative;
use crate::impls::common::DATA_NAME;
use crate::impls::common::PTR_NAME;
use crate::impls::common::UNUSED_CAPACITY_NAME;
use crate::key::Key;
use crate::visitor::Visitor;

// Borrowed references own only the handle (including any metadata), not the referent.
impl<T: ?Sized> Allocative for &T {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl<T: ?Sized> Allocative for &mut T {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for str {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple(Key::new("str"), self.len());
    }
}

impl Allocative for OsStr {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple(Key::new("OsStr"), self.len());
    }
}

impl<T: Allocative + ?Sized> Allocative for Box<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        {
            let mut visitor = visitor.enter_unique(PTR_NAME, mem::size_of::<*const T>());
            (**self).visit(&mut visitor);
        }
        visitor.exit();
    }
}

impl<T: Allocative, E: Allocative> Allocative for Result<T, E> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        match self {
            Ok(v) => visitor.visit_field(Key::new("Ok"), v),
            Err(e) => visitor.visit_field(Key::new("Err"), e),
        }
    }
}

impl<T: Allocative> Allocative for Option<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(value) = self {
            visitor.visit_field(Key::new("Some"), value);
        }
    }
}

impl<T: Allocative> Allocative for Vec<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if mem::size_of::<T>() == 0 {
            // ZSTs have no element buffer, but their visitors can still report resources.
            visitor.visit_slice(self.as_slice());
        } else if self.capacity() != 0 {
            let mut visitor = visitor.enter_unique(PTR_NAME, mem::size_of::<*const T>());
            visitor.visit_slice(self.as_slice());
            visitor.visit_simple(
                UNUSED_CAPACITY_NAME,
                (self.capacity() - self.len()) * mem::size_of::<T>(),
            );
        }
        visitor.exit();
    }
}

impl<T: Allocative> Allocative for VecDeque<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        let (head, tail) = self.as_slices();
        if mem::size_of::<T>() == 0 {
            visitor.visit_slice(head);
            visitor.visit_slice(tail);
        } else if self.capacity() != 0 {
            let mut visitor = visitor.enter_unique(PTR_NAME, mem::size_of::<*const T>());
            visitor.visit_slice(head);
            visitor.visit_slice(tail);
            visitor.visit_simple(
                UNUSED_CAPACITY_NAME,
                (self.capacity() - self.len()) * mem::size_of::<T>(),
            );
        }
        visitor.exit();
    }
}

impl Allocative for String {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if self.capacity() != 0 {
            let mut visitor = visitor.enter_unique(PTR_NAME, mem::size_of::<*const u8>());
            visitor.visit_vec_like_body(self.as_bytes(), self.capacity());
            visitor.exit();
        }
        visitor.exit();
    }
}

impl Allocative for PathBuf {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if self.capacity() != 0 {
            let mut visitor = visitor.enter_unique(PTR_NAME, mem::size_of::<*const u8>());
            visitor.visit_simple(Key::new("path"), self.as_os_str().len());
            visitor.visit_simple(
                UNUSED_CAPACITY_NAME,
                self.capacity() - self.as_os_str().len(),
            );
        }
        visitor.exit();
    }
}

impl Allocative for NonZeroU64 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroU32 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroU16 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroU8 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroI64 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroI32 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroI16 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroI8 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroUsize {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroIsize {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

impl Allocative for NonZeroU128 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }

    fn __allocative_is_trivial() -> bool {
        true
    }
}

impl Allocative for NonZeroI128 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }

    fn __allocative_is_trivial() -> bool {
        true
    }
}

impl<T: ?Sized> Allocative for PhantomData<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let _ = visitor;
    }
}

impl Allocative for Infallible {
    fn visit<'a, 'b: 'a>(&self, _visitor: &'a mut Visitor<'b>) {
        match *self {}
    }
}

#[cfg(allocative_distinct_never_type)]
impl Allocative for ! {
    fn visit<'a, 'b: 'a>(&self, _visitor: &'a mut Visitor<'b>) {
        match *self {}
    }
}

fn visit_items<T: Allocative>(items: &[T], visitor: &mut Visitor<'_>) {
    if T::__allocative_is_trivial() {
        let size = mem::size_of_val(items);
        // Preserve the element attribution without visiting each primitive.
        visitor.visit_field_with(DATA_NAME, size, |visitor| {
            visitor.visit_simple(Key::for_type_name::<T>(), size);
        });
    } else {
        for item in items {
            visitor.visit_field(DATA_NAME, item);
        }
    }
}

impl<T: Allocative> Allocative for [T] {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visit_items(self, &mut visitor.enter_self(self));
    }
}

impl<T: Allocative, const N: usize> Allocative for [T; N] {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visit_items(self, &mut visitor.enter_self_sized::<Self>());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{ManuallyDrop, size_of};
    use std::num::{NonZeroI128, NonZeroU128};

    use crate::{FlameGraphBuilder, size_of_unique_allocated_data};

    #[test]
    fn boxed_borrowed_handles_count_themselves_but_not_the_referent() {
        struct NotAllocative(Vec<u8>);
        let mut borrowed = NotAllocative(Vec::with_capacity(13));
        assert!(borrowed.0.capacity() >= 13);
        assert_eq!(
            size_of_unique_allocated_data(&Box::new(&borrowed)),
            size_of::<&NotAllocative>()
        );
        assert_eq!(
            size_of_unique_allocated_data(&Box::new(&mut borrowed)),
            size_of::<&mut NotAllocative>()
        );
        assert_eq!(
            size_of_unique_allocated_data(&Box::new("abc")),
            size_of::<&str>()
        );
        assert_eq!(
            size_of_unique_allocated_data(&Box::new(&7_u64)),
            size_of::<&u64>()
        );
    }

    #[test]
    fn manually_dropped_elements_are_still_visited() {
        fn check<T: Allocative>(make: impl Fn() -> T, heap_bytes: impl Fn(&T) -> usize) {
            let mut vec = vec![ManuallyDrop::new(make())];
            let expected = vec.capacity() * size_of::<T>() + heap_bytes(&vec[0]);
            let measured = size_of_unique_allocated_data(&vec);
            drop(ManuallyDrop::into_inner(vec.pop().unwrap()));
            assert_eq!(measured, expected);

            let mut deque = VecDeque::from([ManuallyDrop::new(make())]);
            let expected = deque.capacity() * size_of::<T>() + heap_bytes(&deque[0]);
            let measured = size_of_unique_allocated_data(&deque);
            drop(ManuallyDrop::into_inner(deque.pop_front().unwrap()));
            assert_eq!(measured, expected);

            let array = [ManuallyDrop::new(make())];
            let standalone = size_of_unique_allocated_data(&array[0]);
            let inline = size_of_unique_allocated_data(&array);
            let boxed_slice = vec![ManuallyDrop::new(make())].into_boxed_slice();
            let slice_expected = size_of::<T>() + heap_bytes(&boxed_slice[0]);
            let slice_measured = size_of_unique_allocated_data(&boxed_slice);
            for value in boxed_slice.into_vec() {
                drop(ManuallyDrop::into_inner(value));
            }
            let heap = heap_bytes(&array[0]);
            let [value] = array;
            drop(ManuallyDrop::into_inner(value));
            assert_eq!(standalone, heap);
            assert_eq!(inline, heap);
            assert_eq!(slice_measured, slice_expected);
        }

        check(|| Box::new(7_u64), |_| size_of::<u64>());
        check(|| String::from("abc"), String::capacity);
    }

    #[test]
    fn custom_zst_visitors_run_without_inventing_an_element_buffer() {
        struct Logical;
        impl Allocative for Logical {
            fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
                // A logical allocation does not require physical inline bytes.
                let mut visitor = visitor.enter_unique(Key::new("logical"), 0);
                visitor.visit_simple(DATA_NAME, 7);
            }
        }
        let vec = vec![Logical, Logical];
        let deque = VecDeque::from([Logical, Logical]);
        assert_eq!(size_of_unique_allocated_data(&vec), 14);
        assert_eq!(size_of_unique_allocated_data(&deque), 14);
    }

    #[test]
    fn scalar_array_slice_attribution_and_empty_string() {
        let mut graph = FlameGraphBuilder::default();
        graph.visit_root(&42_u32);
        graph.visit_root(&[1_u32, 2, 3]);
        graph.visit_root(&vec![1_u32, 2].into_boxed_slice());
        let output = graph.finish();
        let text = output.flamegraph().write();
        assert!(text.lines().any(|line| line == "u32 4"), "{text}");
        assert!(text.contains("[u32%3B 3];data;u32 12"), "{text}");
        assert!(text.contains(";[u32];data;u32 8"), "{text}");
        assert!(output.warnings().is_empty(), "{}", output.warnings());

        let mut graph = FlameGraphBuilder::default();
        graph.visit_root(&String::new());
        let output = graph.finish();
        assert_eq!(output.flamegraph().total_size(), size_of::<String>());
        assert!(!output.flamegraph().write().contains(";ptr"));
        let reserved = String::with_capacity(25);
        assert_eq!(
            size_of_unique_allocated_data(&reserved),
            reserved.capacity()
        );
    }

    #[test]
    fn char_nonzero_and_infallible_have_allocative_support() {
        fn assert_allocative<T: Allocative>() {}
        assert_allocative::<(char, NonZeroU128, NonZeroI128, Result<u8, Infallible>)>();
        #[cfg(allocative_distinct_never_type)]
        assert_allocative::<Result<u8, !>>();
    }

    #[test]
    fn primitive_array_box_and_arc_slices_use_constant_callbacks() {
        use crate::visitor::{NodeKind, VisitorImpl};

        #[derive(Default)]
        struct Counter(usize);
        impl VisitorImpl for Counter {
            fn enter_inline_impl(&mut self, _: Key, _: usize, _: NodeKind) {
                self.0 += 1;
            }
            fn enter_unique_impl(&mut self, _: Key, _: usize, _: NodeKind) {
                self.0 += 1;
            }
            fn enter_shared_impl(&mut self, _: Key, _: usize, _: *const (), _: NodeKind) -> bool {
                self.0 += 1;
                true
            }
            fn mark_incomplete_impl(&mut self, reason: &'static str) {
                panic!("unexpected incomplete result: {reason}");
            }
            fn size_overflow_impl(&mut self) {
                panic!("unexpected overflow");
            }
            fn exit_inline_impl(&mut self) {}
            fn exit_unique_impl(&mut self) {}
            fn exit_shared_impl(&mut self) {}
            fn exit_root_impl(&mut self) {}
        }

        fn callbacks(root: &dyn Allocative) -> usize {
            let mut count = Counter::default();
            root.visit(&mut Visitor {
                visitor: &mut count,
                node_kind: NodeKind::Root,
                #[cfg(feature = "serde_json")]
                json_depth: 0,
            });
            count.0
        }

        assert_eq!(callbacks(&[0u8; 1]), 3);
        assert_eq!(callbacks(&[0u8; 4096]), 3);
        let boxed = vec![0u8; 4096].into_boxed_slice();
        assert_eq!(size_of_unique_allocated_data(&boxed), 4096);
        assert_eq!(callbacks(&boxed), callbacks(&Box::<[u8]>::from([0u8; 1])));
        let arc = std::sync::Arc::<[u8]>::from(boxed);
        assert_eq!(
            callbacks(&arc),
            callbacks(&std::sync::Arc::<[u8]>::from([0u8; 1]))
        );
    }
}
