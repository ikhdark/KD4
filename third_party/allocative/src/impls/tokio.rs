/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "tokio")]

use tokio::sync::Mutex;
use tokio::sync::RwLock;

use crate::Allocative;
use crate::Key;
use crate::Visitor;

impl<T: Allocative + ?Sized> Allocative for RwLock<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        if let Ok(data) = self.try_read() {
            // The guard keeps the borrowed payload valid throughout the visit.
            visitor.visit_field::<T>(Key::new("data"), &*data);
        } else {
            visitor.mark_incomplete("Tokio RwLock payload unavailable");
        }
        visitor.exit();
    }
}

impl<T: Allocative + ?Sized> Allocative for Mutex<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        if let Ok(data) = self.try_lock() {
            // The guard keeps the borrowed payload valid throughout the visit.
            visitor.visit_field::<T>(Key::new("data"), &*data);
        } else {
            visitor.mark_incomplete("Tokio Mutex payload unavailable");
        }
        visitor.exit();
    }
}
