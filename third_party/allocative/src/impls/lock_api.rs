/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "parking_lot")]

use parking_lot::lock_api::Mutex;
use parking_lot::lock_api::RawMutex;
use parking_lot::lock_api::RawRwLock;
use parking_lot::lock_api::RwLock;

use crate::allocative_trait::Allocative;
use crate::key::Key;
use crate::visitor::Visitor;

// The raw lock's inline state is part of Self. Custom raw locks with their own
// heap require a custom visitor: the raw accessors are unsafe and the adapters
// cannot add an R: Allocative bound without excluding existing implementations.

impl<R: RawMutex, T: Allocative + ?Sized> Allocative for Mutex<R, T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        if let Some(data) = self.try_lock() {
            // The guard keeps the borrowed payload valid throughout the visit.
            visitor.visit_field(Key::new("data"), &*data);
        } else {
            visitor.mark_incomplete("lock_api Mutex payload unavailable");
        }
        visitor.exit();
    }
}

impl<R: RawRwLock, T: Allocative + ?Sized> Allocative for RwLock<R, T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        if let Some(data) = self.try_read() {
            // The guard keeps the borrowed payload valid throughout the visit.
            visitor.visit_field(Key::new("data"), &*data);
        } else {
            visitor.mark_incomplete("lock_api RwLock payload unavailable");
        }
        visitor.exit();
    }
}
