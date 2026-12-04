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

#[cfg(test)]
mod tests {
    use crate::estimate_unique_allocated_data;

    #[test]
    fn held_locks_report_incomplete_without_waiting() {
        let data = Vec::<u8>::with_capacity(37);
        let bytes = data.capacity();
        let lock = parking_lot::Mutex::new(data);
        let guard = lock.try_lock().unwrap();
        let held = estimate_unique_allocated_data(&lock);
        assert_eq!(held.bytes, 0);
        assert!(!held.complete);
        drop(guard);
        let available = estimate_unique_allocated_data(&lock);
        assert_eq!(available.bytes, bytes);
        assert!(available.complete);

        let data = Vec::<u8>::with_capacity(39);
        let bytes = data.capacity();
        let lock = parking_lot::RwLock::new(data);
        let guard = lock.try_write().unwrap();
        let held = estimate_unique_allocated_data(&lock);
        assert_eq!(held.bytes, 0);
        assert!(!held.complete);
        drop(guard);
        let available = estimate_unique_allocated_data(&lock);
        assert_eq!(available.bytes, bytes);
        assert!(available.complete);
    }

    #[test]
    fn unsized_payloads_keep_ownership() {
        let lock: Box<parking_lot::Mutex<[String]>> =
            Box::new(parking_lot::Mutex::new([String::with_capacity(37)]));
        let bytes = lock.try_lock().unwrap()[0].capacity();
        assert_eq!(
            estimate_unique_allocated_data(&lock).bytes,
            std::mem::size_of_val(&*lock) + bytes,
        );
        let lock: Box<parking_lot::RwLock<[String]>> =
            Box::new(parking_lot::RwLock::new([String::with_capacity(39)]));
        let bytes = lock.try_read().unwrap()[0].capacity();
        assert_eq!(
            estimate_unique_allocated_data(&lock).bytes,
            std::mem::size_of_val(&*lock) + bytes,
        );
    }
}
