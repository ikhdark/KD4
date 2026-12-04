/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "triomphe")]

use std::alloc::Layout;
use std::mem;
use std::sync::atomic::AtomicUsize;

use triomphe::Arc;
use triomphe::HeaderSlice;
use triomphe::HeaderWithLength;
use triomphe::ThinArc;

use crate::Allocative;
use crate::Key;
use crate::Visitor;
use crate::impls::common::PTR_NAME;

impl<H: Allocative, T: Allocative + ?Sized> Allocative for HeaderSlice<H, T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        visitor.visit_field(Key::new("header"), &self.header);
        visitor.visit_field(Key::new("slice"), &self.slice);
        visitor.exit();
    }
}

impl<H: Allocative> Allocative for HeaderWithLength<H> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        visitor.visit_field(Key::new("header"), &self.header);
        visitor.visit_field(Key::new("len"), &self.length);
        visitor.exit();
    }
}

#[repr(C)]
struct ThinArcInnerRepr<H> {
    _counter: AtomicUsize,
    _header: H,
    _len: usize,
}

impl<H: Allocative, T: Allocative> Allocative for ThinArc<H, T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        {
            if let Some(mut visitor) = visitor.enter_shared(
                PTR_NAME,
                mem::size_of::<*mut u8>(),
                ThinArc::ptr(self) as *const (),
            ) {
                let size = Layout::new::<AtomicUsize>()
                    .extend(Layout::for_value(&**self))
                    .unwrap()
                    .0
                    .pad_to_align()
                    .size();
                {
                    let mut visitor =
                        visitor.enter(Key::for_type_name::<ThinArcInnerRepr<H>>(), size);
                    visitor.visit_field::<HeaderSlice<HeaderWithLength<H>, [T]>>(
                        Key::new("data"),
                        self,
                    );
                }
                visitor.exit();
            }
        }
        visitor.exit();
    }
}

struct ArcInnerRepr {
    _counter: AtomicUsize,
}

impl<T: Allocative + ?Sized> Allocative for Arc<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        {
            if let Some(mut visitor) = visitor.enter_shared(
                PTR_NAME,
                mem::size_of::<*mut T>(),
                Arc::heap_ptr(self) as *const (),
            ) {
                let size = Layout::new::<ArcInnerRepr>()
                    .extend(Layout::for_value::<T>(self))
                    .unwrap()
                    .0
                    .pad_to_align()
                    .size();
                {
                    let mut visitor = visitor.enter(Key::for_type_name::<ArcInnerRepr>(), size);
                    visitor.visit_field::<T>(Key::new("data"), self);
                    visitor.exit();
                }
                visitor.exit();
            }
        }
        visitor.exit();
    }
}

#[cfg(test)]
mod tests {
    use std::mem;
    use std::sync::atomic::AtomicUsize;

    use triomphe::Arc;
    use triomphe::HeaderSlice;
    use triomphe::HeaderWithLength;
    use triomphe::ThinArc;

    use crate as allocative;
    use crate::Allocative;
    use crate::FlameGraphBuilder;
    use crate::golden::golden_test;

    #[derive(Allocative)]
    #[repr(C, align(16))]
    struct Aligned16(u8);

    #[derive(Allocative)]
    #[repr(C, align(64))]
    struct Aligned64(u8);

    fn assert_thin_layout<H: Allocative, T: Allocative, const N: usize>(header: H, data: [T; N]) {
        #[repr(C)]
        struct SizedArc<H, T, const N: usize> {
            counter: AtomicUsize,
            payload: HeaderSlice<HeaderWithLength<H>, [T; N]>,
        }

        let thin = ThinArc::from_header_and_iter(header, data.into_iter());
        let allocation_size = mem::size_of::<SizedArc<H, T, N>>();
        let thin_size = mem::size_of_val(&thin);
        let mut builder = FlameGraphBuilder::default();
        builder.visit_root(&thin);
        let output = builder.finish();
        assert!(output.warnings().is_empty(), "{}", output.warnings());
        assert_eq!(
            output.flamegraph().total_size(),
            allocation_size + thin_size
        );

        thin.with_arc(|thick| {
            assert_eq!(thin.ptr(), Arc::heap_ptr(thick));
            for roots in [
                [&thin as &dyn Allocative, thick as &dyn Allocative],
                [thick as &dyn Allocative, &thin as &dyn Allocative],
            ] {
                let mut builder = FlameGraphBuilder::default();
                for root in roots {
                    builder.visit_root(root);
                }
                let output = builder.finish();
                assert!(output.warnings().is_empty(), "{}", output.warnings());
                assert_eq!(
                    output.flamegraph().total_size(),
                    allocation_size + thin_size + mem::size_of_val(thick),
                );
            }
        });
    }

    #[test]
    fn test_thin_arc_layout_and_shared_aliases() {
        assert_thin_layout((), [1u8, 2, 3]);
        assert_thin_layout((), [Aligned16(1)]);
        assert_thin_layout::<_, Aligned64, 0>((), []);
        assert_thin_layout(Aligned64(1), [Aligned16(2), Aligned16(3)]);
    }

    #[test]
    fn test_simple() {
        let arc = Arc::new("abc".to_owned());
        golden_test!(&arc);
    }

    #[test]
    fn test_shared() {
        let arc = Arc::new("a".repeat(100));
        let vec = vec![arc.clone(), arc.clone(), arc];
        golden_test!(&vec);
    }

    #[test]
    fn test_align() {
        let arc = Arc::new(0u8);
        golden_test!(&arc);
    }
}
