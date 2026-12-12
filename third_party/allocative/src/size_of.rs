/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

use crate::Allocative;
use crate::Key;
use crate::Visitor;
use crate::visitor::NodeKind;
use crate::visitor::VisitorImpl;

/// Size of data allocated in unique pointers in the struct.
/// Panics on overflow; use [`try_estimate_unique_allocated_data`] to handle it.
///
/// * For a status flag indicating skipped or estimated storage, use
///   [`estimate_unique_allocated_data`].
/// * Exclude self
/// * Exclude shared pointees, but include handles stored in a unique allocation
/// * For unique pointers, include the size of the pointee plus this function recursively
///
/// # Example
///
/// ```
/// use allocative::Allocative;
///
/// #[derive(Allocative)]
/// struct Foo {
///     data: Vec<u8>,
/// }
///
/// assert_eq!(
///     3,
///     allocative::size_of_unique_allocated_data(&Foo {
///         data: vec![10, 20, 30]
///     })
/// );
/// ```
pub fn size_of_unique_allocated_data(root: &dyn Allocative) -> usize {
    estimate_unique_allocated_data(root).bytes
}

/// The declared byte count exceeded the maximum representable measurement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SizeOverflow;

impl std::fmt::Display for SizeOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("allocation size exceeds usize::MAX")
    }
}

impl std::error::Error for SizeOverflow {}

/// Observed unique allocation size and whether the traversal reported limitations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UniqueAllocationEstimate {
    pub bytes: usize,
    /// False if an adapter declared skipped or estimated storage.
    /// True does not vouch for uninstrumented custom implementations.
    pub complete: bool,
}

/// Like [`size_of_unique_allocated_data`], with incomplete-traversal status.
/// Panics on overflow.
pub fn estimate_unique_allocated_data(root: &dyn Allocative) -> UniqueAllocationEstimate {
    try_estimate_unique_allocated_data(root).expect("unique allocation size overflow")
}

/// Measure unique allocations without panicking on size overflow.
pub fn try_estimate_unique_allocated_data<T: Allocative + ?Sized>(
    root: &T,
) -> Result<UniqueAllocationEstimate, SizeOverflow> {
    struct SizeOfUniqueAllocatedDataVisitor {
        estimate: UniqueAllocationEstimate,
        overflowed: bool,
    }

    impl SizeOfUniqueAllocatedDataVisitor {
        fn add_slot(&mut self, size: usize, parent: NodeKind) {
            if matches!(parent, NodeKind::Unique) {
                match self.estimate.bytes.checked_add(size) {
                    Some(bytes) => self.estimate.bytes = bytes,
                    None => self.overflowed = true,
                }
            }
        }
    }

    impl VisitorImpl for SizeOfUniqueAllocatedDataVisitor {
        fn enter_inline_impl(&mut self, _name: Key, size: usize, parent: NodeKind) {
            self.add_slot(size, parent);
        }

        fn enter_unique_impl(&mut self, _name: Key, size: usize, parent: NodeKind) {
            self.add_slot(size, parent);
        }

        fn enter_shared_impl(
            &mut self,
            _name: Key,
            size: usize,
            _ptr: *const (),
            parent: NodeKind,
        ) -> bool {
            self.add_slot(size, parent);
            false
        }

        fn mark_incomplete_impl(&mut self, _reason: &'static str) {
            self.estimate.complete = false;
        }

        fn tracks_shared(&self) -> bool {
            false
        }

        fn size_overflow_impl(&mut self) {
            self.overflowed = true;
        }

        fn exit_inline_impl(&mut self) {}

        fn exit_unique_impl(&mut self) {}

        fn exit_shared_impl(&mut self) {
            unreachable!("shared pointers are not visited")
        }

        fn exit_root_impl(&mut self) {}
    }

    let mut visitor_impl = SizeOfUniqueAllocatedDataVisitor {
        estimate: UniqueAllocationEstimate {
            bytes: 0,
            complete: true,
        },
        overflowed: false,
    };
    let mut visitor = Visitor {
        visitor: &mut visitor_impl,
        node_kind: NodeKind::Root,
        #[cfg(feature = "serde_json")]
        json_depth: 0,
    };
    root.visit(&mut visitor);
    visitor.exit();
    if visitor_impl.overflowed {
        Err(SizeOverflow)
    } else {
        Ok(visitor_impl.estimate)
    }
}

/// Size of a piece of data and data allocated in unique pointers in the struct.
///
/// * Excludes shared pointees.
/// * Panics on size overflow; use [`try_size_of_unique`] to handle it.
///
/// # Example
///
/// ```
/// use allocative::Allocative;
///
/// #[derive(Allocative)]
/// struct Foo {
///     data: Vec<u8>,
/// }
///
/// assert_eq!(
///     3 + std::mem::size_of::<Vec<u8>>(),
///     allocative::size_of_unique(&Foo {
///         data: vec![10, 20, 30]
///     })
/// );
/// ```
pub fn size_of_unique<T: Allocative + ?Sized>(root: &T) -> usize {
    try_size_of_unique(root).expect("unique size overflow")
}

/// Measure inline bytes and uniquely owned allocations without panicking on size overflow.
pub fn try_size_of_unique<T: Allocative + ?Sized>(root: &T) -> Result<usize, SizeOverflow> {
    std::mem::size_of_val(root)
        .checked_add(try_estimate_unique_allocated_data(root)?.bytes)
        .ok_or(SizeOverflow)
}
