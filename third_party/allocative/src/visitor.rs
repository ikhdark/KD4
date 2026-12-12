/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::mem;

use crate::allocative_trait::Allocative;
use crate::impls::common::CAPACITY_NAME;
use crate::impls::common::DATA_NAME;
use crate::impls::common::KEY_NAME;
use crate::impls::common::UNUSED_CAPACITY_NAME;
use crate::impls::common::VALUE_NAME;
use crate::key::Key;

/// Actual implementation of the visitor.
///
/// The flamegraph and unique-size visitors use different allocation scopes.
pub(crate) trait VisitorImpl {
    /// Enter simple field like `u32`.
    /// All sizes are in bytes.
    fn enter_inline_impl(&mut self, name: Key, size: usize, parent: NodeKind);
    /// Enter field which points to heap-allocated unique memory (e.g. `Box<T>`).
    fn enter_unique_impl(&mut self, name: Key, size: usize, parent: NodeKind);
    /// Enter field which points to heap-allocated shared memory (e.g. `Arc<T>`).
    /// This function returns `false` if pointee already visited.
    #[must_use]
    fn enter_shared_impl(
        &mut self,
        name: Key,
        size: usize,
        ptr: *const (),
        parent: NodeKind,
    ) -> bool;

    /// Record unavailable storage without manufacturing a byte count.
    fn mark_incomplete_impl(&mut self, reason: &'static str);

    /// Report an unrepresentable (rather than a missing) size.
    fn size_overflow_impl(&mut self);

    fn tracks_shared(&self) -> bool {
        true
    }

    /// Exit the field. Each `enter_` must be matched by `exit_`.
    /// `Visitor` wrapper guarantees that.
    fn exit_inline_impl(&mut self);
    fn exit_unique_impl(&mut self);
    fn exit_shared_impl(&mut self);
    // Exit "root" visitor.
    fn exit_root_impl(&mut self);
}

#[derive(Copy, Clone)]
pub(crate) enum NodeKind {
    Inline,
    Unique,
    Shared,
    Root,
}

#[must_use] // Exit explicitly or close automatically when dropped.
pub struct Visitor<'a> {
    pub(crate) visitor: &'a mut dyn VisitorImpl,
    pub(crate) node_kind: NodeKind,
    #[cfg(feature = "serde_json")]
    pub(crate) json_depth: u16,
}

impl Drop for Visitor<'_> {
    fn drop(&mut self) {
        self.exit_impl();
    }
}

impl<'a> Visitor<'a> {
    pub fn enter<'b>(&'b mut self, name: Key, size: usize) -> Visitor<'b>
    where
        'a: 'b,
    {
        self.visitor.enter_inline_impl(name, size, self.node_kind);
        Visitor {
            visitor: self.visitor,
            node_kind: NodeKind::Inline,
            #[cfg(feature = "serde_json")]
            json_depth: self.json_depth,
        }
    }

    /// Enter an inline pointer slot whose children belong to its unique allocation.
    pub fn enter_unique<'b>(&'b mut self, name: Key, size: usize) -> Visitor<'b>
    where
        'a: 'b,
    {
        self.visitor.enter_unique_impl(name, size, self.node_kind);
        Visitor {
            visitor: self.visitor,
            node_kind: NodeKind::Unique,
            #[cfg(feature = "serde_json")]
            json_depth: self.json_depth,
        }
    }

    /// Enter a field containing a shared pointer.
    ///
    /// The handle's bytes are recorded even when this returns `None` (for
    /// example, if the pointee was already visited). `None` skips only the
    /// pointee. The identity `ptr` must remain valid as an allocation identity
    /// for the whole measurement; address reuse within it is not supported.
    pub fn enter_shared<'b>(
        &'b mut self,
        name: Key,
        size: usize,
        ptr: *const (),
    ) -> Option<Visitor<'b>>
    where
        'a: 'b,
    {
        if self
            .visitor
            .enter_shared_impl(name, size, ptr, self.node_kind)
        {
            Some(Visitor {
                visitor: self.visitor,
                node_kind: NodeKind::Shared,
                #[cfg(feature = "serde_json")]
                json_depth: self.json_depth,
            })
        } else {
            None
        }
    }

    /// This function is typically called as the first function of an `Allocative`
    /// implementation to record self.
    pub fn enter_self_sized<'b, T>(&'b mut self) -> Visitor<'b>
    where
        'a: 'b,
    {
        self.enter(Key::for_type_name::<T>(), mem::size_of::<T>())
    }

    /// This function is typically called as first function of an `Allocative`
    /// implementation to record self.
    pub fn enter_self<'b, T: ?Sized>(&'b mut self, this: &T) -> Visitor<'b>
    where
        'a: 'b,
    {
        self.enter(Key::for_type_name::<T>(), mem::size_of_val(this))
    }

    /// Report that some storage reachable through this node cannot be counted.
    ///
    /// Use a static reason; the flamegraph output exposes incomplete traversals in
    /// its warnings and the unique-allocation estimate exposes their status.
    pub fn mark_incomplete(&mut self, reason: impl Into<Key>) {
        self.visitor
            .mark_incomplete_impl(reason.into().as_static_str());
    }

    /// Visit simple sized field (e.g. `u32`) without descending into children.
    pub fn visit_simple<'b>(&'b mut self, name: Key, size: usize)
    where
        'a: 'b,
    {
        self.enter(name, size).exit();
    }

    /// Visit simple sized field (e.g. `u32`) without descending into children.
    pub fn visit_simple_sized<'b, T>(&'b mut self)
    where
        'a: 'b,
    {
        self.enter_self_sized::<T>().exit();
    }

    pub fn visit_field<'b, T: Allocative + ?Sized>(&'b mut self, name: Key, field: &T)
    where
        'a: 'b,
    {
        self.visit_field_with(name, mem::size_of_val::<T>(field), |visitor| {
            field.visit(visitor);
        })
    }

    /// Similar to `visit_field` but instead of calling [`Allocative::visit`] for
    /// whichever is the field type, you can provide a custom closure to call
    /// instead.
    ///
    /// Useful if the field type does not implement [`Allocative`].
    pub fn visit_field_with<'b, 'f, F: for<'c, 'd> FnOnce(&'d mut Visitor<'c>)>(
        &'b mut self,
        name: Key,
        field_size: usize,
        visit: F,
    ) {
        let mut visitor = self.enter(name, field_size);
        visit(&mut visitor);
        visitor.exit();
    }

    pub(crate) fn tracks_shared(&self) -> bool {
        self.visitor.tracks_shared()
    }

    pub fn visit_slice<'b, T: Allocative>(&'b mut self, slice: &[T])
    where
        'a: 'b,
    {
        if T::__allocative_is_trivial() {
            self.visit_simple(Key::for_type_name::<T>(), mem::size_of_val(slice));
        } else {
            self.visit_iter(slice);
        }
    }

    pub fn visit_iter<'b, 'i, T: Allocative + 'i, I: IntoIterator<Item = &'i T>>(
        &'b mut self,
        iter: I,
    ) where
        'a: 'b,
    {
        if T::__allocative_is_trivial() {
            let bytes = iter
                .into_iter()
                .try_fold(0usize, |bytes, _| bytes.checked_add(mem::size_of::<T>()));
            match bytes {
                Some(bytes) => self.visit_simple(Key::for_type_name::<T>(), bytes),
                None => self.visitor.size_overflow_impl(),
            }
        } else {
            for item in iter {
                item.visit(self);
            }
        }
    }

    /// Visit initialized elements and spare capacity below a unique pointer.
    ///
    /// Panics if `capacity < data.len()`. An unrepresentable byte size is
    /// reported as overflow by the measurement.
    pub fn visit_vec_like_body<'b, T>(&'b mut self, data: &[T], capacity: usize)
    where
        'a: 'b,
        T: Allocative,
    {
        let unused = capacity
            .checked_sub(data.len())
            .expect("capacity below initialized length");
        let Some(bytes) = mem::size_of::<T>().checked_mul(capacity) else {
            self.visitor.size_overflow_impl();
            return;
        };
        self.visit_field_with(CAPACITY_NAME, bytes, |visitor| {
            visitor.visit_slice(data);
            // The spare element count is bounded by checked capacity above.
            visitor.visit_simple(UNUSED_CAPACITY_NAME, mem::size_of::<T>() * unused);
        });
    }

    /// Count one pointer slot and the initialized key and value slots stored
    /// out-of-line in a uniquely owned map. This is a lower-bound estimate;
    /// it excludes entry padding, spare capacity and allocation metadata.
    /// Use explicit visits for known layouts and for inline or shared storage.
    pub fn visit_generic_map_fields<'b, 'x, K: Allocative + 'x, V: Allocative + 'x>(
        &'b mut self,
        entries: impl IntoIterator<Item = (&'x K, &'x V)>,
    ) {
        let mut visitor = self.enter_unique(DATA_NAME, mem::size_of::<*const ()>());
        for (k, v) in entries {
            visitor.visit_field(KEY_NAME, k);
            visitor.visit_field(VALUE_NAME, v);
        }
        visitor.exit();
    }

    /// Count one pointer slot and the initialized key slots stored out-of-line
    /// in a uniquely owned set. This is a lower-bound estimate; it excludes
    /// entry padding, spare capacity and allocation metadata.
    /// Use explicit visits for known layouts and for inline or shared storage.
    pub fn visit_generic_set_fields<'b, 'x, K: Allocative + 'x>(
        &'b mut self,
        entries: impl IntoIterator<Item = &'x K>,
    ) where
        'a: 'b,
    {
        let mut visitor = self.enter_unique(DATA_NAME, mem::size_of::<*const ()>());
        for k in entries {
            visitor.visit_field(KEY_NAME, k);
        }
        visitor.exit();
    }

    fn exit_impl(&mut self) {
        match self.node_kind {
            NodeKind::Inline => self.visitor.exit_inline_impl(),
            NodeKind::Unique => self.visitor.exit_unique_impl(),
            NodeKind::Shared => self.visitor.exit_shared_impl(),
            NodeKind::Root => self.visitor.exit_root_impl(),
        }
    }

    pub fn exit(mut self) {
        self.exit_impl();
        // Prevent `drop`.
        mem::forget(self);
    }
}
