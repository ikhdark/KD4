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
