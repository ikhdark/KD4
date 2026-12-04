/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

//! # Allocative
//!
//! Crate implements lightweight memory profiler which allows
//! object traversal and size introspection.
//!
//! An object implementing [`Allocative`] trait is introspectable, and this crate
//! provides two utilities to work with such objects:
//! * [`FlameGraphBuilder`] to build a flame graph of object tree
//! * [`size_of_unique_allocated_data`] provides estimation
//!    of how much allocated memory the value holds
//!
//! ## Allocative overhead
//!
//! Ordinary [`Allocative`] implementations have no runtime or memory overhead
//! when they are not used. [`TrackedAllocator`] is different: collections using
//! it keep live allocation records, even between profiles.
//!
//! ## How it is different from other call-stack malloc profilers like jemalloc heap profiler
//!
//! Allocative is not a substitute for call stack malloc profiler,
//! it provides a different view on memory usage.
//!
//! Here are some differences between allocative and call-stack malloc profiler:
//!
//! * Allocative requires implementation of [`Allocative`] trait for each type
//!   which needs to be measured, and some setup in the program to enable it
//! * Allocative flamegraph shows object by object tree, not by call stack
//! * Allocative shows gaps in allocated memory,
//!   e.g. spare capacity of collections or too large padding in structs or enums
//! * Allocative allows profiling non-malloc allocations (for example, allocations within [bumpalo])
//! * Allocative allows profiling of memory for subset of the process data
//!   (for example, measure the size of RPC response before serialization)
//!
//! ## Exact tracked storage and incomplete measurements
//!
//! [`TrackedAllocator`] measures allocations routed through it. Use [`TrackedVec`]
//! for exact per-vector attribution, or query a dedicated allocator's
//! [storage](TrackedAllocator::storage) for another allocator-aware collection,
//! such as a hashbrown map, set, or table built with an allocator-aware
//! constructor. These totals exclude allocator overhead not returned as usable
//! storage and any allocations not routed through that allocator, including
//! those privately owned by entries or hash builders.
//! Stable stock maps and sets do not expose their exact table or node layouts
//! to a borrowed visitor; their backing measurements remain estimates. Bare
//! expired weak pointers similarly do not expose their layout; see
//! [`TrackedArcWeak`] and [`TrackedRcWeak`] for modeled backing storage through
//! strong-owner expiry.
//!
//! Use [`estimate_unique_allocated_data`] or [`FlameGraphBuilder::finish`] to
//! detect adapter-reported limits such as opaque capacity or inaccessible
//! payloads. A lock adapter does not wait for a guard, but successful acquisition
//! holds the guard for the entire recursive visit, not just for its first field.
//! There is no built-in time budget for that visit. For large or latency-sensitive
//! graphs, run profiling in an application-controlled quiescent phase or visit a
//! purpose-built snapshot that preserves the allocation properties you need. Avoid
//! running a long synchronous visit on an async executor's scheduler thread.
//!
//! The generic lock_api adapters count the raw lock's inline state but assume that
//! it owns no separate heap allocations. This is true for the provided parking_lot
//! raw locks. A custom raw lock's heap is not included even if the estimate reports
//! no other omissions. To measure that heap, implement `Allocative` at the type
//! that owns the custom state and can inspect it under its own synchronization.
//!
//! DashMap and DashSet measure each readable shard under one guard, not as an
//! atomic snapshot. Key/value visitors must not attempt to write-lock that shard
//! or introduce a lock-order cycle. Locked shards are skipped, and heap
//! allocations owned by the hash builder are opaque.
//!
//! Bump chunk measurements include space consumed by alignment but omit chunk
//! metadata and allocations owned by objects in the arena. `CompactString`
//! reports usable capacity, which can omit heap-resident metadata for large
//! strings on 32-bit builds.
//!
//! `anyhow::Error` and `AtomicWaker` report shallow storage only. A `Shared`
//! future can additionally report completed output; the pending future,
//! backing shared allocation and notifier are opaque. If its upstream peek
//! panics on a poisoned future, unwind builds skip that payload (the panic hook
//! still runs); abort builds cannot recover from that panic.
//!
//! The completed flamegraph result is publicly nameable:
//!
//! ```
//! fn snapshot(root: &dyn allocative::Allocative) -> allocative::FlameGraphOutput {
//!     let mut builder = allocative::FlameGraphBuilder::default();
//!     builder.visit_root(root);
//!     builder.finish()
//! }
//! assert_eq!(snapshot(&1_u32).flamegraph().total_size(), 4);
//! ```
//!
//! [bumpalo]: https://github.com/fitzgen/bumpalo

#![cfg_attr(rust_nightly, feature(const_type_name))]
#![cfg_attr(rust_nightly, feature(never_type))]
// Used so that we can have `rustc_trivial_field_reads`. If it in any way becomes a problem for a
// rustc upgrade, just delete it
#![cfg_attr(rust_nightly, allow(internal_features))]
#![cfg_attr(rust_nightly, feature(rustc_attrs))]
#![deny(rustdoc::broken_intra_doc_links)]
#![allow(clippy::empty_enums)]

// The derive macros use an absolute runtime path, including in this crate.
extern crate self as allocative;

mod allocative_trait;
mod flamegraph;
mod global_root;
pub(crate) mod golden;
mod impls;
mod key;
mod size_of;
mod test_derive;
mod tracked_allocator;
mod visitor;

pub use allocative_derive::Allocative;
/// Register a static as a global profiling root. This attribute takes no arguments.
pub use allocative_derive::root;

pub use crate::allocative_trait::Allocative;
pub use crate::flamegraph::FlameGraph;
pub use crate::flamegraph::FlameGraphBuilder;
pub use crate::flamegraph::FlameGraphOutput;
pub use crate::global_root::register_root;
pub use crate::impls::{TrackedArcWeak, TrackedRcWeak};
pub use crate::impls::visit_std_hash_map_with_hasher;
pub use crate::impls::visit_std_hash_set_with_hasher;
#[cfg(feature = "indexmap")]
pub use crate::impls::{visit_index_map_with_hasher, visit_index_set_with_hasher};
pub use crate::key::Key;
pub use crate::size_of::SizeOverflow;
pub use crate::size_of::UniqueAllocationEstimate;
pub use crate::size_of::estimate_unique_allocated_data;
pub use crate::size_of::size_of_unique;
pub use crate::size_of::size_of_unique_allocated_data;
pub use crate::size_of::try_estimate_unique_allocated_data;
pub use crate::size_of::try_size_of_unique;
pub use crate::tracked_allocator::{TrackedAllocator, TrackedStorage, TrackedVec};
pub use crate::visitor::Visitor;

#[doc(hidden)]
pub mod __macro_refs {
    pub use ctor;
}

/// Create a `const` of type `Key` with the provided `ident` as the value and
/// return that value. This allows the keys to be placed conveniently inline
/// without any performance hit because unlike calling `Key::new` this is
/// guaranteed to be evaluated at compile time.
///
/// The main use case is manual implementations of [`Allocative`], like so:
///
/// ```
/// use allocative::Allocative;
/// use allocative::Visitor;
/// use allocative::ident_key;
///
/// struct MyStruct {
///     foo: usize,
///     bar: Vec<()>,
/// }
///
/// impl Allocative for MyStruct {
///     fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
///         let mut visitor = visitor.enter_self(self);
///         visitor.visit_field(ident_key!(foo), &self.foo);
///         visitor.visit_field(ident_key!(bar), &self.bar);
///         visitor.exit();
///     }
/// }
/// ```
#[macro_export]
macro_rules! ident_key {
    ($name:ident) => {{
        const KEY: $crate::Key = $crate::Key::new(stringify!($name));
        KEY
    }};
}

#[test]
fn ident_key() {
    assert_eq!(ident_key!(foo), Key::new("foo"));
}
