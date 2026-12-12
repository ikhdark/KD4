/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use std::collections::HashMap;
use std::mem::size_of;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex, MutexGuard};

use allocator_api2::alloc::{AllocError, Allocator, Global, Layout};
use allocator_api2::vec::Vec;

use crate::{Allocative, Key, SizeOverflow, Visitor};

#[derive(Clone, Copy)]
struct Block {
    requested: usize,
    usable: usize,
}

/// Live, nonempty backing storage allocated through one tracking scope.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TrackedStorage {
    /// Number of live blocks.
    pub blocks: usize,
    /// Sum of the most recent successful allocation or resize layout sizes.
    pub requested_bytes: usize,
    /// Sum of the block lengths returned by the wrapped allocator.
    pub usable_bytes: usize,
}

/// An allocator-api2 adapter that measures live blocks, not process heap usage.
///
/// Pass a fresh allocator to each collection for a per-collection
/// [snapshot](Self::storage). Cloning or borrowing an adapter shares its scope;
/// two collections using the same scope contribute to the same snapshot.
/// The count excludes bookkeeping, allocator-private metadata and allocations
/// (including element allocations) made outside the adapter. It does not
/// measure peak usage, temporary allocator work or the resident set.
///
/// Tracking uses heap bookkeeping and serializes operations within each
/// scope. The wrapped allocator must not reenter that scope, including by
/// reading its storage from an allocator callback. Zero-sized requests are
/// handled without calling the wrapped allocator.
#[derive(Clone)]
pub struct TrackedAllocator<A = Global> {
    inner: A,
    blocks: Arc<Mutex<HashMap<usize, Block>>>,
}

impl TrackedAllocator {
    /// Start a fresh scope using the standard allocator without installing
    /// any process-wide allocator.
    pub fn new() -> Self {
        Self::new_in(Global)
    }
}

impl Default for TrackedAllocator {
    fn default() -> Self {
        Self::new()
    }
}

impl<A: Allocator> TrackedAllocator<A> {
    /// Start a fresh scope wrapping an allocator.
    pub fn new_in(inner: A) -> Self {
        Self {
            inner,
            blocks: Arc::default(),
        }
    }

    /// Read one consistent snapshot. This locks and scans the bookkeeping.
    /// An unrepresentable aggregate returns an error.
    pub fn storage(&self) -> Result<TrackedStorage, SizeOverflow> {
        let blocks = self.blocks();
        let mut storage = TrackedStorage {
            blocks: blocks.len(),
            ..TrackedStorage::default()
        };
        for block in blocks.values() {
            storage.requested_bytes = storage
                .requested_bytes
                .checked_add(block.requested)
                .ok_or(SizeOverflow)?;
            storage.usable_bytes = storage
                .usable_bytes
                .checked_add(block.usable)
                .ok_or(SizeOverflow)?;
        }
        Ok(storage)
    }

    fn blocks(&self) -> MutexGuard<'_, HashMap<usize, Block>> {
        self.blocks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn allocate_with(
        &self,
        layout: Layout,
        allocate: impl FnOnce(&A, Layout) -> Result<NonNull<[u8]>, AllocError>,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if layout.size() == 0 {
            return Ok(empty_block(layout));
        }
        let mut blocks = self.blocks();
        // Reserve metadata before the delegate can create a live block.
        blocks.try_reserve(1).map_err(|_| AllocError)?;
        let block = allocate(&self.inner, layout)?;
        record(&mut blocks, block, layout);
        Ok(block)
    }

    // SAFETY: The caller must uphold the forwarded resize operation's contract.
    unsafe fn resize(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
        resize: impl FnOnce(&A, NonNull<u8>, Layout, Layout) -> Result<NonNull<[u8]>, AllocError>,
        allocate: impl FnOnce(&A, Layout) -> Result<NonNull<[u8]>, AllocError>,
    ) -> Result<NonNull<[u8]>, AllocError> {
        if old_layout.size() == 0 {
            return self.allocate_with(new_layout, allocate);
        }
        if new_layout.size() == 0 {
            // SAFETY: The caller supplies the live block and its fitting layout.
            unsafe { self.deallocate(ptr, old_layout) };
            return Ok(empty_block(new_layout));
        }

        let mut blocks = self.blocks();
        blocks.try_reserve(1).map_err(|_| AllocError)?;
        let addr = ptr.addr().get();
        // Retain the old record on failure. The lock prevents reuse of a
        // moved allocation's address from being published before removal.
        let block = resize(&self.inner, ptr, old_layout, new_layout)?;
        blocks.remove(&addr);
        record(&mut blocks, block, new_layout);
        Ok(block)
    }
}

fn empty_block(layout: Layout) -> NonNull<[u8]> {
    let ptr = NonNull::new(ptr::without_provenance_mut(layout.align())).unwrap();
    NonNull::slice_from_raw_parts(ptr, 0)
}

fn record(blocks: &mut HashMap<usize, Block>, block: NonNull<[u8]>, layout: Layout) {
    blocks.insert(
        block.cast::<u8>().addr().get(),
        Block {
            requested: layout.size(),
            usable: block.len(),
        },
    );
}

// SAFETY: Forward nonzero blocks to the wrapped allocator, preserving its
// layout, validity and initialization guarantees. No pointer is reconstructed
// from bookkeeping keys. Clones share bookkeeping as well as the underlying
// allocation scope. Empty blocks have no memory to invalidate.
unsafe impl<A: Allocator> Allocator for TrackedAllocator<A> {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_with(layout, A::allocate)
    }

    fn allocate_zeroed(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.allocate_with(layout, A::allocate_zeroed)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        if layout.size() != 0 {
            let mut blocks = self.blocks();
            let addr = ptr.addr().get();
            // SAFETY: The caller supplies a live pointer and a fitting layout.
            unsafe { self.inner.deallocate(ptr, layout) };
            blocks.remove(&addr);
        }
    }

    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: The caller upholds grow's contract for the forwarded block.
        unsafe {
            self.resize(
                ptr,
                old_layout,
                new_layout,
                |inner, ptr, old, new| inner.grow(ptr, old, new),
                A::allocate,
            )
        }
    }

    unsafe fn grow_zeroed(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: The caller upholds grow_zeroed's contract for the forwarded block.
        unsafe {
            self.resize(
                ptr,
                old_layout,
                new_layout,
                |inner, ptr, old, new| inner.grow_zeroed(ptr, old, new),
                A::allocate_zeroed,
            )
        }
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old_layout: Layout,
        new_layout: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        // SAFETY: The caller upholds shrink's contract for the forwarded block.
        unsafe {
            self.resize(
                ptr,
                old_layout,
                new_layout,
                |inner, ptr, old, new| inner.shrink(ptr, old, new),
                A::allocate,
            )
        }
    }
}

/// An allocator-api2 vector with exact attribution of its own backing block.
///
/// The visitor uses the allocator-reported block length, excluding tracker
/// metadata. Even when two vectors share an allocator scope, each visitor
/// attributes only its own block. Initialized elements are visited normally;
/// nested allocations remain subject to their own visitor limits.
///
/// ```
/// use allocative::{TrackedAllocator, TrackedVec, estimate_unique_allocated_data};
///
/// let allocator = TrackedAllocator::new();
/// let mut words = TrackedVec::with_capacity_in(20, allocator.clone());
/// words.push(123_u32);
/// let storage = allocator.storage().unwrap();
/// assert_eq!(storage.requested_bytes, 80);
/// let estimate = estimate_unique_allocated_data(&words);
/// assert_eq!(estimate.bytes, storage.usable_bytes);
/// assert!(estimate.complete);
/// drop(words);
/// assert_eq!(allocator.storage().unwrap().blocks, 0);
/// ```
pub type TrackedVec<T, A = Global> = Vec<T, TrackedAllocator<A>>;

impl<T: Allocative, A: Allocator> Allocative for TrackedVec<T, A> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self(self);
        if size_of::<T>() == 0 {
            visitor.visit_slice(self.as_slice());
        } else if self.capacity() != 0 {
            let reported = self
                .allocator()
                .blocks()
                .get(&self.as_ptr().addr())
                .copied();
            let bytes = reported.map_or_else(
                || {
                    visitor.mark_incomplete("TrackedVec backing block was not observed");
                    self.capacity() * size_of::<T>()
                },
                |block| block.usable,
            );
            visitor
                .enter_unique(Key::new("ptr"), size_of::<*const T>())
                .enter(Key::new("storage"), bytes)
                .visit_slice(self.as_slice());
        }
    }
}
