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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate_unique_allocated_data;

    #[test]
    fn held_locks_report_incomplete_without_waiting() {
        let data = Vec::<u8>::with_capacity(37);
        let bytes = data.capacity();
        let lock = Mutex::new(data);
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
        let lock = RwLock::new(data);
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
    fn guard_is_held_during_callback_then_released() {
        use std::sync::mpsc;
        use std::time::Duration;

        struct Probe {
            entered: mpsc::Sender<()>,
            resume: mpsc::Receiver<()>,
        }

        impl Allocative for Probe {
            fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
                self.entered.send(()).unwrap();
                self.resume.recv_timeout(Duration::from_secs(5)).unwrap();
                visitor.enter_self(self).exit();
            }
        }

        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let lock = Mutex::new(Probe {
            entered: entered_tx,
            resume: resume_rx,
        });
        std::thread::scope(|scope| {
            let running = scope.spawn(|| estimate_unique_allocated_data(&lock));
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let unavailable = lock.try_lock().is_err();
            resume_tx.send(()).unwrap();
            assert!(unavailable);
            assert!(running.join().unwrap().complete);
            assert!(lock.try_lock().is_ok());
        });
    }

    #[test]
    fn unsized_payloads_keep_ownership() {
        let lock: Box<Mutex<[String]>> = Box::new(Mutex::new([String::with_capacity(37)]));
        let bytes = lock.try_lock().unwrap()[0].capacity();
        assert_eq!(
            estimate_unique_allocated_data(&lock).bytes,
            std::mem::size_of_val(&*lock) + bytes,
        );
        let lock: Box<RwLock<[String]>> = Box::new(RwLock::new([String::with_capacity(39)]));
        let bytes = lock.try_read().unwrap()[0].capacity();
        assert_eq!(
            estimate_unique_allocated_data(&lock).bytes,
            std::mem::size_of_val(&*lock) + bytes,
        );
    }
}
