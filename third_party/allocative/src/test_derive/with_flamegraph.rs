/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::mem;

use allocative::Allocative;

use crate::FlameGraphBuilder;

#[derive(Allocative)]
struct TestData {
    data: Box<[u8]>,
    b: u8,
}

#[test]
fn test_flamegraph() {
    let mut fg = FlameGraphBuilder::default();
    fg.visit_root(&TestData {
        data: vec![0; 100].into_boxed_slice(),
        b: 1,
    });
    let path = "allocative::test_derive::with_flamegraph::TestData";
    let graph = fg
        .finish_and_write_flame_graph()
        // When running test with buck, crate name is `allocative_unittest`.
        .replace("allocative_unittest::", "allocative::");
    let box_size = mem::size_of::<Box<[u8]>>();
    let inline_remainder = mem::size_of::<TestData>() - box_size - mem::size_of::<u8>();
    let mut expected = String::new();
    if inline_remainder != 0 {
        expected.push_str(&format!("{path} {inline_remainder}\n"));
    }
    expected.push_str(&format!(
        "{path};b;u8 1\n\
         {path};data;alloc::boxed::Box<[u8]>;ptr {box_size}\n\
         {path};data;alloc::boxed::Box<[u8]>;ptr;[u8];data;u8 100\n"
    ));
    assert_eq!(expected, graph);
}
