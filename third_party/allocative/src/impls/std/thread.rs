/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::thread::ThreadId;

use crate::allocative_trait::Allocative;
use crate::visitor::Visitor;

impl Allocative for ThreadId {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[test]
fn thread_id_reports_its_inline_size() {
    let current = std::thread::current();
    let id = current.id();
    let mut builder = crate::FlameGraphBuilder::default();
    builder.visit_root(&id);
    assert_eq!(
        builder.finish().flamegraph().total_size(),
        std::mem::size_of::<ThreadId>()
    );
}
