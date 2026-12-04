/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::cell::OnceCell;
use std::cell::RefCell;
use std::sync::OnceLock;

use crate::Allocative;
use crate::Visitor;
use crate::impls::common::DATA_NAME;

impl<T: Allocative + ?Sized> Allocative for RefCell<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        match self.try_borrow() {
            Ok(value) => visitor.visit_field(DATA_NAME, &*value),
            Err(_) => visitor.mark_incomplete("RefCell payload unavailable (mutably borrowed)"),
        }
        visitor.exit();
    }
}

impl<T: Allocative> Allocative for OnceCell<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(v) = self.get() {
            visitor.visit_field::<T>(DATA_NAME, v);
        }
        visitor.exit();
    }
}

impl<T: Allocative> Allocative for OnceLock<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if let Some(v) = self.get() {
            visitor.visit_field::<T>(DATA_NAME, v);
        } else {
            // get() cannot tell an empty cell from one being initialized.
            visitor.mark_incomplete("OnceLock payload absent or still initializing");
        }
        visitor.exit();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{OnceCell, RefCell};
    use std::mem::size_of;
    use std::sync::OnceLock;

    use super::super::check_std_snapshot;

    fn check_string_snapshot<Root: crate::Allocative>(root: &Root, template: &str) {
        let size = size_of::<String>();
        let ptr = size_of::<*const u8>();
        check_std_snapshot::<_, String>(
            root,
            template,
            &[
                ("{wrapper}", size_of::<Root>() - size),
                ("{inline}", size - ptr),
                ("{ptr}", ptr),
                ("{buffer}", 3),
            ],
            None,
        );
    }

    #[test]
    fn test_default_and_shared_borrow() {
        let cell = RefCell::new(String::from("abc"));
        let snapshot = include_str!("cell_test_default.src");
        check_string_snapshot(&cell, snapshot);
        let _borrow = cell.borrow();
        check_string_snapshot(&cell, snapshot);
    }

    #[test]
    fn test_borrowed() {
        let cell = RefCell::new(String::from("abc"));
        let _borrow = cell.borrow_mut();
        check_std_snapshot::<_, String>(
            &cell,
            include_str!("cell_test_borrowed.src"),
            &[("{wrapper}", size_of::<RefCell<String>>())],
            Some("RefCell payload unavailable (mutably borrowed)"),
        );
    }

    #[test]
    fn test_once_cell_and_lock() {
        let cell = OnceCell::<String>::new();
        assert!(crate::estimate_unique_allocated_data(&cell).complete);
        cell.set(String::from("abc")).unwrap();
        let snapshot = include_str!("cell_test_once_cell.src");
        check_string_snapshot(&cell, snapshot);

        let lock = OnceLock::<String>::new();
        assert!(!crate::estimate_unique_allocated_data(&lock).complete);
        lock.set(String::from("abc")).unwrap();
        assert!(crate::estimate_unique_allocated_data(&lock).complete);
        check_string_snapshot(&lock, snapshot);
    }

    #[test]
    fn reports_in_progress_once_lock_without_waiting() {
        use std::sync::mpsc::sync_channel;
        use std::time::Duration;

        let lock = OnceLock::<Vec<u8>>::new();
        std::thread::scope(|scope| {
            let (ready, wait_ready) = sync_channel(1);
            let (release, wait_release) = sync_channel(1);
            let lock = &lock;
            scope.spawn(move || {
                lock.get_or_init(|| {
                    ready.send(()).unwrap();
                    let _ = wait_release.recv_timeout(Duration::from_secs(3));
                    Vec::with_capacity(17)
                });
            });
            wait_ready.recv_timeout(Duration::from_secs(3)).unwrap();
            let estimate = crate::estimate_unique_allocated_data(lock);
            let _ = release.send(());
            assert_eq!(estimate.bytes, 0);
            assert!(!estimate.complete);
        });
        let estimate = crate::estimate_unique_allocated_data(&lock);
        assert_eq!(estimate.bytes, lock.get().unwrap().capacity());
        assert!(estimate.complete);
    }
}
