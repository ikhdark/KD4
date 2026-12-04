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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FlameGraphBuilder, estimate_unique_allocated_data};

    // Presents a larger block than requested and supports in-place nonzero
    // growth/shrink. The default grow_zeroed implementation moves the block.
    #[derive(Clone, Copy)]
    struct Padded;

    impl Padded {
        fn backing(layout: Layout) -> Result<Layout, AllocError> {
            if layout.size() > 128 || layout.align() != 8 {
                return Err(AllocError);
            }
            Ok(Layout::from_size_align(128, 8).unwrap())
        }
    }

    // SAFETY: All successful allocations use the same 128-byte Global layout,
    // which this allocator also uses to free them. In-place resizes preserve
    // the block and only succeed for requests compatible with that layout.
    unsafe impl Allocator for Padded {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            Global.allocate(Self::backing(layout)?)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, _layout: Layout) {
            // SAFETY: The test allocator created this pointer with this layout.
            unsafe { Global.deallocate(ptr, Layout::from_size_align(128, 8).unwrap()) }
        }

        unsafe fn grow(
            &self,
            ptr: NonNull<u8>,
            _old: Layout,
            new: Layout,
        ) -> Result<NonNull<[u8]>, AllocError> {
            Ok(NonNull::slice_from_raw_parts(
                ptr,
                Self::backing(new)?.size(),
            ))
        }

        unsafe fn shrink(
            &self,
            ptr: NonNull<u8>,
            _old: Layout,
            new: Layout,
        ) -> Result<NonNull<[u8]>, AllocError> {
            Ok(NonNull::slice_from_raw_parts(
                ptr,
                Self::backing(new)?.size(),
            ))
        }
    }

    fn check_storage<A: Allocator>(
        allocator: &TrackedAllocator<A>,
        blocks: usize,
        requested_bytes: usize,
        usable_bytes: usize,
    ) {
        assert_eq!(
            allocator.storage().unwrap(),
            TrackedStorage {
                blocks,
                requested_bytes,
                usable_bytes
            },
        );
    }

    #[test]
    fn allocator_lifecycle_records_requested_usable_failure_and_release() {
        let allocator = TrackedAllocator::new_in(Padded);
        let empty = Layout::from_size_align(0, 64).unwrap();
        let small = Layout::from_size_align(16, 8).unwrap();
        let medium = Layout::from_size_align(32, 8).unwrap();
        let large = Layout::from_size_align(64, 8).unwrap();
        let oversized = Layout::from_size_align(129, 8).unwrap();
        let incompatible = Layout::from_size_align(8, 16).unwrap();
        let zero = allocator.allocate(empty).unwrap();
        assert_eq!(zero.cast::<u8>().addr().get() % empty.align(), 0);
        check_storage(&allocator, 0, 0, 0);
        assert!(allocator.allocate(oversized).is_err());
        check_storage(&allocator, 0, 0, 0);

        // SAFETY: Every grow/shrink is given the most recent live pointer and
        // a fitting layout. All reads check bytes explicitly initialized by
        // allocate_zeroed, a write, or grow_zeroed.
        unsafe {
            let ptr = allocator.grow_zeroed(zero.cast(), empty, small).unwrap();
            let first = ptr.cast::<u8>();
            assert_eq!(first.as_ptr().read(), 0);
            first.as_ptr().write(42);
            check_storage(&allocator, 1, 16, 128);

            let first_addr = first.addr();
            let ptr = allocator.grow(first, small, medium).unwrap();
            assert_eq!(ptr.cast::<u8>().addr(), first_addr);
            check_storage(&allocator, 1, 32, 128);
            let ptr = ptr.cast::<u8>();
            assert!(allocator.grow(ptr, medium, oversized).is_err());
            assert!(allocator.shrink(ptr, medium, incompatible).is_err());
            assert_eq!(ptr.as_ptr().read(), 42);
            check_storage(&allocator, 1, 32, 128);

            let ptr = allocator.grow_zeroed(ptr, medium, large).unwrap();
            let ptr = ptr.cast::<u8>();
            assert_ne!(ptr.addr(), first_addr);
            assert_eq!(ptr.as_ptr().read(), 42);
            assert_eq!(ptr.as_ptr().add(32).read(), 0);
            check_storage(&allocator, 1, 64, 128);

            // A layout other than the most recent original request can fit
            // the block. Bookkeeping must not subtract its supplied size.
            let fitting = Layout::from_size_align(96, 8).unwrap();
            let ptr = allocator.shrink(ptr, fitting, small).unwrap();
            check_storage(&allocator, 1, 16, 128);
            let zero = allocator.shrink(ptr.cast(), small, empty).unwrap();
            allocator.deallocate(zero.cast(), empty);
            check_storage(&allocator, 0, 0, 0);
        }
    }

    #[test]
    fn vec_visitor_uses_observed_block_and_isolates_clones() {
        let allocator = TrackedAllocator::new_in(Padded);
        let mut a = TrackedVec::with_capacity_in(2, allocator.clone());
        a.push(11_u64);
        check_storage(&allocator, 1, 16, 128);
        let b = a.clone();
        check_storage(&allocator, 2, 24, 256);
        for vector in [&a, &b] {
            let estimate = estimate_unique_allocated_data(vector);
            assert_eq!(estimate.bytes, 128);
            assert!(estimate.complete);
            let mut builder = FlameGraphBuilder::default();
            builder.visit_root(vector);
            let graph = builder.finish();
            assert_eq!(graph.flamegraph().total_size(), size_of_val(vector) + 128);
            assert!(graph.warnings().is_empty());
        }
        drop(b);
        check_storage(&allocator, 1, 16, 128);

        // A capacity or bytes based on u64 slots could conceal a wrong
        // implementation if the Vec promoted its capacity to the whole
        // returned region. This padded element leaves unusable tail bytes.
        let mut array = TrackedVec::with_capacity_in(1, allocator.clone());
        array.push([1_u64, 2, 3]);
        assert_ne!(array.capacity() * size_of::<[u64; 3]>(), 128);
        assert_eq!(estimate_unique_allocated_data(&array).bytes, 128);
        drop((a, array));
        check_storage(&allocator, 0, 0, 0);
    }

    #[test]
    fn vec_nested_clear_shrink_and_zst() {
        let allocator = TrackedAllocator::new();
        let mut a = TrackedVec::with_capacity_in(2, allocator.clone());
        let nested = std::vec::Vec::<u8>::with_capacity(137);
        let nested_capacity = nested.capacity();
        a.push(nested);
        let initial = allocator.storage().unwrap().usable_bytes;
        assert_eq!(
            estimate_unique_allocated_data(&a).bytes,
            initial + nested_capacity
        );
        a.try_reserve_exact(10).unwrap();
        let grown = allocator.storage().unwrap().usable_bytes;
        assert!(grown > initial);
        assert_eq!(
            estimate_unique_allocated_data(&a).bytes,
            grown + nested_capacity
        );
        a.clear();
        assert_eq!(estimate_unique_allocated_data(&a).bytes, grown);
        a.shrink_to_fit();
        assert_eq!(estimate_unique_allocated_data(&a).bytes, 0);

        let mut zst = TrackedVec::with_capacity_in(50, allocator.clone());
        zst.push(());
        assert_eq!(zst.len(), 1);
        check_storage(&allocator, 0, 0, 0);
        assert_eq!(estimate_unique_allocated_data(&zst).bytes, 0);
        drop((a, zst));
        check_storage(&allocator, 0, 0, 0);
    }

    #[cfg(feature = "hashbrown")]
    #[test]
    fn hash_table_scope_matches_physical_layout_during_growth_removal_and_shrink() {
        let allocator = TrackedAllocator::new();
        let unrelated = TrackedAllocator::new();
        let mut table = hashbrown::HashTable::with_capacity_in(1, allocator.clone());
        let other = hashbrown::HashTable::<u64, _>::with_capacity_in(512, unrelated.clone());
        for i in 0_u64..65 {
            table.insert_unique(i, i, |v| *v);
            let bytes = table.allocation_size();
            check_storage(&allocator, 1, bytes, bytes);
            assert_eq!(estimate_unique_allocated_data(&table).bytes, bytes);
        }
        let grown = table.allocation_size();
        for i in 0_u64..65 {
            table.find_entry(i, |v| *v == i).ok().unwrap().remove();
        }
        assert!(table.is_empty());
        check_storage(&allocator, 1, grown, grown);
        table.shrink_to_fit(|v| *v);
        check_storage(&allocator, 0, 0, 0);
        let other_bytes = other.allocation_size();
        check_storage(&unrelated, 1, other_bytes, other_bytes);
        drop((other, table));
        check_storage(&unrelated, 0, 0, 0);
    }

    #[cfg(feature = "hashbrown")]
    #[test]
    fn hash_map_and_set_attribute_independent_backing_even_with_zero_sized_keys() {
        let map_allocator = TrackedAllocator::new();
        let set_allocator = TrackedAllocator::new();
        let mut map = hashbrown::HashMap::with_capacity_in(512, map_allocator.clone());
        let mut set = hashbrown::HashSet::with_capacity_in(1, set_allocator.clone());

        let bytes = map.allocation_size();
        let set_bytes = set.allocation_size();
        assert!(set_bytes > 0);
        let element = std::vec::Vec::<u8>::with_capacity(53);
        map.insert(1_u8, element);
        set.insert(());
        check_storage(&map_allocator, 1, bytes, bytes);
        check_storage(&set_allocator, 1, set_bytes, set_bytes);
        drop(map);
        check_storage(&map_allocator, 0, 0, 0);
        check_storage(&set_allocator, 1, set_bytes, set_bytes);
        drop(set);
        check_storage(&set_allocator, 0, 0, 0);
    }

    #[test]
    fn concurrent_collection_lifetimes_share_one_consistent_scope() {
        let allocator = TrackedAllocator::new();
        let barrier = std::sync::Barrier::new(3);
        std::thread::scope(|scope| {
            for size in [32, 80] {
                let allocator = allocator.clone();
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut vec = TrackedVec::with_capacity_in(size, allocator);
                    vec.push(1_u8);
                    barrier.wait();
                    barrier.wait();
                    drop(vec);
                });
            }
            barrier.wait();
            let storage = allocator.storage();
            barrier.wait();
            assert_eq!(
                storage.unwrap(),
                TrackedStorage {
                    blocks: 2,
                    requested_bytes: 112,
                    usable_bytes: 112
                }
            );
        });
        check_storage(&allocator, 0, 0, 0);
    }
}
