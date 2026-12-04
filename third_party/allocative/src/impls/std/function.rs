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
use crate::visitor::Visitor;

macro_rules! function_type {
    ([$($qualifier:tt)*] [$($arg:ident),*]) => {
        impl<R $(, $arg)*> Allocative for $($qualifier)* fn($($arg),*) -> R {
            fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
                visitor.visit_simple_sized::<Self>();
            }
        }
    };
}

macro_rules! function {
    ($($arg:ident),*) => {
        function_type!([] [$($arg),*]);
        function_type!([unsafe] [$($arg),*]);
        function_type!([extern "C"] [$($arg),*]);
        function_type!([unsafe extern "C"] [$($arg),*]);
    };
}

function!();
function!(A);
function!(A, B);
function!(A, B, C);
function!(A, B, C, D);
function!(A, B, C, D, E);
function!(A, B, C, D, E, F);
function!(A, B, C, D, E, F, G);
function!(A, B, C, D, E, F, G, H);
function!(A, B, C, D, E, F, G, H, I);
function!(A, B, C, D, E, F, G, H, I, J);
function!(A, B, C, D, E, F, G, H, I, J, K);
function!(A, B, C, D, E, F, G, H, I, J, K, L);
#[test]
fn captures_c_and_rust_function_pointer_storage() {
    fn assert_allocative<T: Allocative>() {}
    assert_allocative::<fn()>();
    assert_allocative::<unsafe fn(u8) -> u8>();
    assert_allocative::<extern "C" fn(u8) -> u8>();
    assert_allocative::<unsafe extern "C" fn(u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8, u8)>();
}
