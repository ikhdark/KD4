/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "anyhow")]

use crate::allocative_trait::Allocative;
use crate::visitor::Visitor;

impl Allocative for anyhow::Error {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
        visitor.mark_incomplete("anyhow::Error owned error data is opaque");
    }
}

#[test]
fn reports_the_handle_and_marks_opaque_storage() {
    let error = anyhow::anyhow!("opaque error");
    let mut builder = crate::FlameGraphBuilder::default();
    builder.visit_root(&error);
    let output = builder.finish();
    assert_eq!(std::mem::size_of_val(&error), output.flamegraph().total_size());
    assert!(output.warnings_str().contains("owned error data is opaque"));

    let mut builder = crate::FlameGraphBuilder::default();
    builder.root_visitor().visit_field(crate::Key::new("error"), &error);
    assert_eq!(std::mem::size_of_val(&error), builder.finish().flamegraph().total_size());
}
