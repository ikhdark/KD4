/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "hashbrown")]

use std::mem;

use allocator_api2::alloc::Allocator;
use hashbrown::HashTable;

use crate::Allocative;
use crate::Key;
use crate::Visitor;

const CAPACITY_NAME: Key = Key::new("capacity");

impl<T: Allocative, A: Allocator> Allocative for HashTable<T, A> {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        use crate::impls::common::DATA_NAME;
        let mut visitor = visitor.enter_self_sized::<Self>();
        if mem::size_of::<A>() != 0 {
            visitor.mark_incomplete("HashTable custom allocator state is not visited");
        }
        {
            let mut visitor = visitor.enter_unique(DATA_NAME, mem::size_of::<*const T>());
            {
                let mut visitor = visitor.enter(CAPACITY_NAME, self.allocation_size());
                visitor.visit_iter::<T, _>(self.iter());
                visitor.exit();
            }
            visitor.exit();
        }
        visitor.exit();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::Hash;
    use std::hash::Hasher;

    use hashbrown::HashTable;

    use crate::golden::golden_test;

    #[derive(crate::Allocative)]
    #[repr(align(64))]
    struct Aligned(u8);

    use crate as allocative;
    use crate::size_of_unique_allocated_data;

    #[test]
    fn test_custom_allocator_table_storage() {
        use allocator_api2::alloc::{AllocError, Allocator, Global, Layout};
        use std::ptr::NonNull;

        struct Custom;
        // SAFETY: Allocation and deallocation follow the Global allocator's contract.
        unsafe impl Allocator for Custom {
            fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
                Global.allocate(layout)
            }

            unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
                // SAFETY: The caller supplies a matching pointer and layout.
                unsafe { Global.deallocate(ptr, layout) };
            }
        }
        let table = HashTable::<u32, _>::with_capacity_in(64, Custom);
        assert_eq!(
            crate::size_of_unique_allocated_data(&table),
            table.allocation_size(),
        );
    }

    #[test]
    fn test_physical_allocation_after_deletion() {
        let mut table = HashTable::with_capacity(28);
        assert_eq!(
            size_of_unique_allocated_data(&table),
            table.allocation_size()
        );
        let reserved = table.allocation_size();
        for i in 0u64..28 {
            table.insert_unique(0, i, |_| 0);
        }
        let capacity_before = table.capacity();
        for i in 0u64..28 {
            table.find_entry(0, |v| *v == i).ok().unwrap().remove();
        }
        assert!(table.is_empty());
        assert!(table.capacity() < capacity_before);
        table.clear();
        assert_eq!(table.allocation_size(), reserved);
        assert_eq!(size_of_unique_allocated_data(&table), reserved);
        table.shrink_to_fit(|_| 0);
        assert_eq!(size_of_unique_allocated_data(&table), 0);
    }

    #[test]
    fn test_small_and_empty_physical_allocations() {
        fn assert_size<T: crate::Allocative>() {
            let table = HashTable::<T>::with_capacity(1);
            assert!(table.allocation_size() > 0);
            assert_eq!(
                size_of_unique_allocated_data(&table),
                table.allocation_size()
            );
            assert_eq!(size_of_unique_allocated_data(&HashTable::<T>::new()), 0);
        }
        assert_size::<u8>();
        assert_size::<()>();
        assert_size::<Aligned>();
    }

    #[test]
    fn test_manually_dropped_child_is_visited() {
        let mut table = HashTable::new();
        table.insert_unique(0, std::mem::ManuallyDrop::new(Box::new([1u8; 64])), |_| 0);
        assert_eq!(
            size_of_unique_allocated_data(&table),
            table.allocation_size() + 64
        );
        let (item, _) = table.find_entry(0, |_| true).ok().unwrap().remove();
        drop(std::mem::ManuallyDrop::into_inner(item));
    }

    fn hash<H: Hash>(value: &H) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn test_hash_table() {
        let mut table = HashTable::with_capacity(100);
        for i in 0..100 {
            let mut s = i.to_string();
            s.shrink_to_fit(); // Make the string deterministically sized
            table.insert_unique(hash(&s), s, hash);
        }

        golden_test!(&table);
    }
}
