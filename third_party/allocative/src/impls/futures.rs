/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "futures")]

use std::future::Future;
use std::mem;

use futures::future::Shared;
use futures::task::AtomicWaker;

use crate::allocative_trait::Allocative;
use crate::impls::common::PTR_NAME;
use crate::visitor::Visitor;

impl<F: Future> Allocative for Shared<F>
where
    F::Output: Allocative + Clone,
{
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        // A unique-only measurement excludes shared storage by contract.
        // Do not peek (and potentially trigger a panic hook) just to omit it.
        if !visitor.tracks_shared() {
            return;
        }
        visitor.mark_incomplete("Shared future only exposes completed output");
        // There is no non-panicking peek for poisoned state. Catch solely the
        // dependency call, not user visitor code. The panic hook still runs.
        #[cfg(panic = "unwind")]
        let output = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.peek())) {
            Ok(output) => output,
            Err(_) => {
                visitor.mark_incomplete("Shared future was poisoned");
                return;
            }
        };
        #[cfg(panic = "abort")]
        let output = self.peek();
        if let Some(result) = output {
            if let Some(mut visitor) = visitor.enter_shared(
                PTR_NAME,
                mem::size_of::<*const ()>(),
                result as *const _ as *const (),
            ) {
                result.visit(&mut visitor);
                visitor.exit();
            }
        }
        visitor.exit();
    }
}

impl Allocative for AtomicWaker {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
        visitor.mark_incomplete("AtomicWaker registered task state is opaque");
    }
}
