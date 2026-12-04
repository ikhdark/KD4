/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::alloc::Layout;
use std::mem;
use std::rc;
use std::rc::Rc;
use std::rc::Weak as RcWeak;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::TryLockError;
use std::sync::Weak;
#[cfg(target_has_atomic = "8")]
use std::sync::atomic::AtomicBool;
#[cfg(target_has_atomic = "8")]
use std::sync::atomic::AtomicI8;
#[cfg(target_has_atomic = "16")]
use std::sync::atomic::AtomicI16;
#[cfg(target_has_atomic = "32")]
use std::sync::atomic::AtomicI32;
#[cfg(target_has_atomic = "64")]
use std::sync::atomic::AtomicI64;
#[cfg(target_has_atomic = "ptr")]
use std::sync::atomic::AtomicIsize;
#[cfg(target_has_atomic = "8")]
use std::sync::atomic::AtomicU8;
#[cfg(target_has_atomic = "16")]
use std::sync::atomic::AtomicU16;
#[cfg(target_has_atomic = "32")]
use std::sync::atomic::AtomicU32;
#[cfg(target_has_atomic = "64")]
use std::sync::atomic::AtomicU64;
#[cfg(target_has_atomic = "ptr")]
use std::sync::atomic::AtomicUsize;

use crate::allocative_trait::Allocative;
use crate::impls::common::PTR_NAME;
use crate::key::Key;
use crate::visitor::Visitor;

impl<T: Allocative + ?Sized> Allocative for RwLock<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        match self.try_read() {
            Ok(data) => visitor.visit_field(Key::new("data"), &*data),
            // The guard was acquired without blocking. Observe the valid payload
            // without clearing or otherwise changing application poison state.
            Err(TryLockError::Poisoned(error)) => {
                visitor.visit_field(Key::new("data"), &*error.into_inner());
            }
            Err(TryLockError::WouldBlock) => {
                visitor.mark_incomplete("RwLock payload unavailable (contended)");
            }
        }
    }
}

const ARC_INNER: Key = Key::new("ArcInner");
const RC_INNER: Key = Key::new("RcInner");

// This is modeled shared storage, not an allocator measurement. The public
// API does not expose the header layout or whether a specific Arc uses static
// backing (e.g. some default empty slices).
fn shared_storage<T: ?Sized>(value: &T) -> usize {
    Layout::new::<[usize; 2]>()
        .extend(Layout::for_value(value))
        .unwrap()
        .0
        .pad_to_align()
        .size()
}

fn visit_live_shared<T: Allocative + ?Sized>(
    visitor: &mut Visitor<'_>,
    identity: *const (),
    key: Key,
    value: &T,
) {
    if let Some(mut visitor) = visitor.enter_shared(PTR_NAME, mem::size_of::<*const T>(), identity)
    {
        let mut visitor = visitor.enter(key, shared_storage(value));
        value.visit(&mut visitor);
    }
}

impl<T: Allocative + ?Sized> Allocative for Arc<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visit_live_shared(&mut visitor, Arc::as_ptr(self).cast(), ARC_INNER, &**self);
    }
}

impl<T: Allocative + ?Sized> Allocative for Weak<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if visitor.tracks_shared() {
            if let Some(arc) = self.upgrade() {
                visit_live_shared(&mut visitor, Arc::as_ptr(&arc).cast(), ARC_INNER, &*arc);
            } else {
                visitor.mark_incomplete(
                    "Weak<Arc> is empty or its retained backing layout is unknown",
                );
            }
        }
    }
}

impl<T: Allocative + ?Sized> Allocative for Rc<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        visit_live_shared(&mut visitor, Rc::as_ptr(self).cast(), RC_INNER, &**self);
    }
}

impl<T: Allocative + ?Sized> Allocative for rc::Weak<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        if visitor.tracks_shared() {
            if let Some(rc) = self.upgrade() {
                visit_live_shared(&mut visitor, Rc::as_ptr(&rc).cast(), RC_INNER, &*rc);
            } else {
                visitor
                    .mark_incomplete("Weak<Rc> is empty or its retained backing layout is unknown");
            }
        }
    }
}

macro_rules! tracked_weak {
    ($(#[$doc:meta])* $tracked:ident, $strong:ident, $weak:ident, $key:ident) => {
        $(#[$doc])*
        ///
        /// Size and identity are captured while the pointee is live. After it is
        /// destroyed, only its estimated backing storage is reported, not the
        /// dropped value or its children. The estimate models a two-counter
        /// header and can include static backing.
        pub struct $tracked<T: ?Sized> {
            weak: $weak<T>,
            address: usize,
            size: usize,
        }

        impl<T: ?Sized> $tracked<T> {
            /// Make a tracked weak handle without extending the strong lifetime.
            pub fn downgrade(owner: &$strong<T>) -> Self {
                Self {
                    weak: $strong::downgrade(owner),
                    address: $strong::as_ptr(owner).cast::<()>().addr(),
                    size: shared_storage(&**owner),
                }
            }

            /// Borrow the standard weak handle, e.g. to call `upgrade`.
            pub fn as_weak(&self) -> &$weak<T> {
                &self.weak
            }
        }

        impl<T: ?Sized> Clone for $tracked<T> {
            fn clone(&self) -> Self {
                Self {
                    weak: self.weak.clone(),
                    address: self.address,
                    size: self.size,
                }
            }
        }

        impl<T: Allocative + ?Sized> Allocative for $tracked<T> {
            fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
                let mut visitor = visitor.enter_self_sized::<Self>();
                // The Weak retains the allocation; the address is an identity
                // token only, never dereferenced.
                let identity = std::ptr::without_provenance(self.address);
                if let Some(mut visitor) =
                    visitor.enter_shared(PTR_NAME, mem::size_of::<*const T>(), identity)
                {
                    let mut visitor = visitor.enter($key, self.size);
                    if let Some(owner) = self.weak.upgrade() {
                        (*owner).visit(&mut visitor);
                    }
                }
            }
        }
    };
}

tracked_weak!(
    /// A weak Arc handle that can report retained storage after the last strong owner is dropped.
    TrackedArcWeak,
    Arc,
    Weak,
    ARC_INNER
);
tracked_weak!(
    /// A weak Rc handle that can report retained storage after the last strong owner is dropped.
    TrackedRcWeak,
    Rc,
    RcWeak,
    RC_INNER
);

#[cfg(target_has_atomic = "8")]
impl Allocative for AtomicU8 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "16")]
impl Allocative for AtomicU16 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "32")]
impl Allocative for AtomicU32 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "64")]
impl Allocative for AtomicU64 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "ptr")]
impl Allocative for AtomicUsize {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "8")]
impl Allocative for AtomicI8 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "16")]
impl Allocative for AtomicI16 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "32")]
impl Allocative for AtomicI32 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "64")]
impl Allocative for AtomicI64 {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "8")]
impl Allocative for AtomicBool {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

#[cfg(target_has_atomic = "ptr")]
impl Allocative for AtomicIsize {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.enter_self_sized::<Self>().exit();
    }
}

impl<T: Allocative + ?Sized> Allocative for Mutex<T> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        match self.try_lock() {
            Ok(data) => visitor.visit_field(Key::new("data"), &*data),
            // The guard was acquired without blocking. Observe the valid payload
            // without clearing or otherwise changing application poison state.
            Err(TryLockError::Poisoned(error)) => {
                visitor.visit_field(Key::new("data"), &*error.into_inner());
            }
            Err(TryLockError::WouldBlock) => {
                visitor.mark_incomplete("Mutex payload unavailable (contended)");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    #[test]
    fn held_std_locks_report_incomplete() {
        use crate::estimate_unique_allocated_data;
        let mutex = std::sync::Mutex::new(Vec::<u8>::with_capacity(50));
        let guard = mutex.lock().unwrap();
        assert!(!estimate_unique_allocated_data(&mutex).complete);
        drop(guard);
        assert!(estimate_unique_allocated_data(&mutex).complete);
        let rwlock = std::sync::RwLock::new(Vec::<u8>::with_capacity(50));
        let guard = rwlock.write().unwrap();
        assert!(!estimate_unique_allocated_data(&rwlock).complete);
        drop(guard);
        assert!(estimate_unique_allocated_data(&rwlock).complete);
    }

    fn profile(root: &dyn crate::Allocative) -> (usize, String) {
        let mut builder = crate::FlameGraphBuilder::default();
        builder.visit_root(root);
        let output = builder.finish();
        (output.flamegraph().total_size(), output.warnings())
    }

    #[test]
    fn poisoned_std_locks_still_visit_without_clearing_poison() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        use std::sync::{Mutex, RwLock};

        let data = Vec::<u8>::with_capacity(57);
        let bytes = data.capacity();
        let mutex = Mutex::new(data);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = mutex.lock().unwrap();
                panic!("disposable test mutex poison");
            }))
            .is_err()
        );
        let estimate = crate::estimate_unique_allocated_data(&mutex);
        assert_eq!(estimate.bytes, bytes);
        assert!(estimate.complete);
        assert!(mutex.is_poisoned());

        let data = Vec::<u8>::with_capacity(59);
        let bytes = data.capacity();
        let rwlock = RwLock::new(data);
        assert!(
            catch_unwind(AssertUnwindSafe(|| {
                let _guard = rwlock.write().unwrap();
                panic!("disposable test rwlock poison");
            }))
            .is_err()
        );
        let estimate = crate::estimate_unique_allocated_data(&rwlock);
        assert_eq!(estimate.bytes, bytes);
        assert!(estimate.complete);
        assert!(rwlock.is_poisoned());
    }

    #[test]
    fn tracked_arc_weak_retains_box_storage_only_and_deduplicates() {
        use std::mem::size_of_val;
        let vec = Vec::<u8>::with_capacity(127);
        let heap = vec.capacity();
        let owner = Arc::new(vec);
        let weak = super::TrackedArcWeak::downgrade(&owner);
        let shared = 2 * std::mem::size_of::<usize>() + size_of_val(&*owner);

        let live = (weak.clone(), owner.clone(), weak.clone());
        assert_eq!(
            profile(&live),
            (size_of_val(&live) + shared + heap, String::new())
        );
        drop(live);
        assert_eq!(Arc::strong_count(&owner), 1);
        drop(owner);
        assert!(weak.as_weak().upgrade().is_none());
        let expired = [weak.clone(), weak];
        assert_eq!(
            profile(&expired),
            (size_of_val(&expired) + shared, String::new())
        );
        assert_eq!(crate::size_of_unique_allocated_data(&expired), 0);
    }

    #[test]
    fn rc_weak_stock_and_tracked_support_unsized_values() {
        use std::mem::size_of_val;
        use std::rc::Rc;
        let owner: Rc<[u8]> = Rc::from([1_u8, 2, 3, 4].as_slice());
        let tracked = super::TrackedRcWeak::downgrade(&owner);
        let stock = Rc::downgrade(&owner);
        let shared = super::shared_storage(&*owner);
        assert_eq!(
            profile(&stock),
            (size_of_val(&stock) + shared, String::new())
        );
        drop(owner);
        assert!(tracked.as_weak().upgrade().is_none());
        assert_eq!(
            profile(&tracked),
            (size_of_val(&tracked) + shared, String::new())
        );
        let (bytes, warnings) = profile(&stock);
        assert_eq!(bytes, size_of_val(&stock));
        assert!(warnings.contains("retained backing layout is unknown"));
    }

    #[test]
    fn bare_empty_and_expired_arc_weak_report_only_supported_storage() {
        use std::mem::size_of_val;
        for weak in [std::sync::Weak::new(), {
            let owner = Arc::new([0_u8; 23]);
            Arc::downgrade(&owner)
        }] {
            let (bytes, warnings) = profile(&weak);
            assert_eq!(bytes, size_of_val(&weak));
            assert!(warnings.contains("retained backing layout is unknown"));
            assert_eq!(crate::size_of_unique_allocated_data(&weak), 0);
        }
    }

    #[test]
    fn std_locks_and_cell_support_unsized_payloads() {
        use std::cell::RefCell;
        use std::sync::{Mutex, RwLock};
        let mutex: Box<Mutex<[Box<u64>]>> = Box::new(Mutex::new([Box::new(1)]));
        let lock: Box<RwLock<[Box<u64>]>> = Box::new(RwLock::new([Box::new(1)]));
        let cell: Box<RefCell<[Box<u64>]>> = Box::new(RefCell::new([Box::new(1)]));
        for root in [&mutex as &dyn crate::Allocative, &lock, &cell] {
            let estimate = crate::estimate_unique_allocated_data(root);
            assert!(estimate.complete);
            assert!(estimate.bytes >= std::mem::size_of::<Box<u64>>() + std::mem::size_of::<u64>());
        }
    }

    use super::super::check_std_snapshot;
    use crate as allocative;
    use crate::Allocative;

    #[derive(Allocative)]
    #[repr(align(64))]
    #[expect(dead_code)]
    struct CacheLine(u8);

    #[test]
    fn test_arc_align() {
        assert_eq!(std::mem::size_of::<CacheLine>(), 64);

        // ArcInner has two usizes, and then a 64-byte-aligned CacheLine
        // in repr(C) order. So it should have a self size of 64 including
        // padding.
        check_std_snapshot::<_, CacheLine>(
            &Arc::new(CacheLine(0)),
            include_str!("sync_test_arc_align.src"),
            &[("{ptr}", std::mem::size_of::<*const CacheLine>())],
            None,
        );
    }
}
