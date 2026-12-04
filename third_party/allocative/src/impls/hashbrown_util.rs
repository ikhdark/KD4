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

/// Lower bound on the hashbrown allocation for a table of `usize` indices.
///
/// The inspected 0.14–0.17 tables keep an empty slot in small tables and
/// 1/8 of buckets in larger tables. The trailing control group is at least
/// a machine word on Windows.
pub(crate) fn index_table_minimum(capacity: usize) -> usize {
    let buckets = match capacity {
        0 => return 0,
        1..=3 => 4,
        4..=7 => 8,
        8..=14 => 16,
        _ => (capacity.checked_mul(8).expect("allocated index capacity") / 7).next_power_of_two(),
    };
    buckets * (mem::size_of::<usize>() + 1) + mem::size_of::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_bucket_occupancy_and_trailing_control_bytes() {
        assert_eq!(index_table_minimum(0), 0);
        for (capacity, buckets) in [(3, 4), (4, 8), (8, 16), (15, 32), (29, 64), (57, 128)] {
            assert_eq!(
                index_table_minimum(capacity),
                buckets * (mem::size_of::<usize>() + 1) + mem::size_of::<usize>(),
            );
        }
    }
}
