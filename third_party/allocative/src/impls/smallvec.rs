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
