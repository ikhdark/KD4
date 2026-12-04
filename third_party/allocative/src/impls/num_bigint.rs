/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "num-bigint")]

use std::mem;

use num_bigint::BigInt;
use num_bigint::BigUint;

use crate::Allocative;
use crate::Visitor;
use crate::impls::common::DATA_NAME;
use crate::impls::common::PTR_NAME;

impl Allocative for BigInt {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visit_limbs(self.magnitude(), &mut visitor);
    }
}

impl Allocative for BigUint {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visit_limbs(self, &mut visitor);
    }
}

fn visit_limbs(digits: &BigUint, visitor: &mut Visitor<'_>) {
    // num-bigint 0.4 uses u64 limbs only on 64-bit pointer targets.
    #[cfg(target_pointer_width = "64")]
    let bytes = digits.iter_u64_digits().count() * mem::size_of::<u64>();
    #[cfg(not(target_pointer_width = "64"))]
    let bytes = digits.iter_u32_digits().count() * mem::size_of::<u32>();
    // An empty digit sequence can still retain a previously used buffer.
    visitor.mark_incomplete(
        "BigUint retained digit capacity is not exposed; counting only active digits",
    );
    let mut data = visitor.enter_unique(PTR_NAME, mem::size_of::<*const ()>());
    data.visit_simple(DATA_NAME, bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate_unique_allocated_data;

    #[test]
    fn test_active_limb_width() {
        let width = mem::size_of::<usize>();
        let assert_bytes = |u: BigUint, i: BigInt, n| {
            assert_eq!(estimate_unique_allocated_data(&u).bytes, n * width);
            assert_eq!(estimate_unique_allocated_data(&i).bytes, n * width);
        };
        assert_bytes(BigUint::from(1u8), BigInt::from(-1i8), 1);
        assert_bytes(
            BigUint::from(1u8) << usize::BITS,
            BigInt::from(-1i8) << usize::BITS,
            2,
        );
        assert_bytes(
            BigUint::from(1u8) << (2 * usize::BITS),
            BigInt::from(-1i8) << (2 * usize::BITS),
            3,
        );
    }

    #[test]
    fn test_zero_after_large_value_still_reports_unknown_capacity() {
        let mut u = BigUint::from(1u8) << 1_000_000u32;
        let mut i = BigInt::from(-1i8) << 1_000_000u32;
        assert!(estimate_unique_allocated_data(&u).bytes > 125_000);
        assert!(estimate_unique_allocated_data(&i).bytes > 125_000);
        u *= 0u32;
        i *= 0u32;
        for root in [&u as &dyn Allocative, &i as &dyn Allocative] {
            let estimate = estimate_unique_allocated_data(root);
            assert_eq!(estimate.bytes, 0);
            assert!(!estimate.complete);
        }
    }
}
