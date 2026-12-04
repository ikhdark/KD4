/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use crate::allocative_trait::Allocative;
use crate::key::Key;
use crate::visitor::Visitor;

impl Allocative for () {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
    }
}

macro_rules! tuple {
    ($($ty:ident:$field:tt),+ $(,)?) => {
        impl<$($ty: Allocative),+> Allocative for ($($ty,)+) {
            fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
                let mut visitor = visitor.enter_self_sized::<Self>();
                $(visitor.visit_field(Key::new(stringify!($field)), &self.$field);)+
            }
        }
    };
}

tuple!(A:0);
tuple!(A:0, B:1);
tuple!(A:0, B:1, C:2);
tuple!(A:0, B:1, C:2, D:3);
tuple!(A:0, B:1, C:2, D:3, E:4);
tuple!(A:0, B:1, C:2, D:3, E:4, F:5);
tuple!(A:0, B:1, C:2, D:3, E:4, F:5, G:6);
tuple!(A:0, B:1, C:2, D:3, E:4, F:5, G:6, H:7);
tuple!(A:0, B:1, C:2, D:3, E:4, F:5, G:6, H:7, I:8);
tuple!(A:0, B:1, C:2, D:3, E:4, F:5, G:6, H:7, I:8, J:9);
tuple!(A:0, B:1, C:2, D:3, E:4, F:5, G:6, H:7, I:8, J:9, K:10);
tuple!(A:0, B:1, C:2, D:3, E:4, F:5, G:6, H:7, I:8, J:9, K:10, L:11);
#[test]
fn tuple_arity_twelve_visits_last_allocation() {
    let tuple = (
        1u8,
        2u16,
        3u32,
        4u64,
        5u128,
        6usize,
        7i8,
        8i16,
        9i32,
        10i64,
        11i128,
        Vec::<u8>::with_capacity(12),
    );
    assert_eq!(
        crate::size_of_unique_allocated_data(&tuple),
        tuple.11.capacity()
    );
}
