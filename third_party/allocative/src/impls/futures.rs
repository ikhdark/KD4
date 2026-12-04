/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is dual-licensed under either the MIT license found in the
 * LICENSE-MIT file in the root directory of this source tree or the Apache
 * License, Version 2.0 found in the LICENSE-APACHE file in the root directory
 * of this source tree. You may select, at your option, one of the
 * above-listed licenses.
 */

#![cfg(feature = "futures")]

use std::future::Future;
use std::mem;

use futures::future::Shared;
use futures::task::AtomicWaker;

use crate::allocative_trait::Allocative;
use crate::impls::common::PTR_NAME;
use crate::visitor::Visitor;

impl<F: Future> Allocative for Shared<F>
where
    F::Output: Allocative + Clone,
{
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        let mut visitor = visitor.enter_self_sized::<Self>();
        // A unique-only measurement excludes shared storage by contract.
        // Do not peek (and potentially trigger a panic hook) just to omit it.
        if !visitor.tracks_shared() {
            return;
        }
        visitor.mark_incomplete("Shared future only exposes completed output");
        // There is no non-panicking peek for poisoned state. Catch solely the
        // dependency call, not user visitor code. The panic hook still runs.
        #[cfg(panic = "unwind")]
        let output = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.peek())) {
            Ok(output) => output,
            Err(_) => {
                visitor.mark_incomplete("Shared future was poisoned");
                return;
            }
        };
        #[cfg(panic = "abort")]
        let output = self.peek();
        if let Some(result) = output {
            if let Some(mut visitor) = visitor.enter_shared(
                PTR_NAME,
                mem::size_of::<*const ()>(),
                result as *const _ as *const (),
            ) {
                result.visit(&mut visitor);
                visitor.exit();
            }
        }
        visitor.exit();
    }
}

impl Allocative for AtomicWaker {
    fn visit<'a, 'b: 'a>(&self, visitor: &'a mut Visitor<'b>) {
        visitor.visit_simple_sized::<Self>();
        visitor.mark_incomplete("AtomicWaker registered task state is opaque");
    }
}

#[cfg(test)]
mod tests {
    use futures::FutureExt;
    use super::*;
    use crate::FlameGraphBuilder;

    #[test]
    fn borrowed_future_reports_completed_output_only() {
        let value = String::from("non-static data");
        let shared = async { value.clone() }.shared();
        let mut builder = FlameGraphBuilder::default();
        builder.visit_root(&shared);
        assert_eq!(mem::size_of_val(&shared), builder.finish().flamegraph().total_size());

        futures::executor::block_on(shared.clone());
        let output = shared.peek().unwrap();
        let mut builder = FlameGraphBuilder::default();
        builder.visit_root(&shared);
        let profile = builder.finish();
        assert_eq!(
            mem::size_of_val(&shared) + mem::size_of_val(output) + output.capacity(),
            profile.flamegraph().total_size()
        );
        assert!(profile.warnings_str().contains("only exposes completed output"));
    }

    #[test]
    #[cfg(panic = "unwind")]
    fn poisoned_shared_future_is_skipped() {
        use std::task::{Context, Poll};

        let mut poller = std::future::poll_fn(|_| -> Poll<u32> { panic!("test panic") }).shared();
        let shared = poller.clone();
        let mut cx = Context::from_waker(futures::task::noop_waker_ref());
        let first = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            std::pin::Pin::new(&mut poller).poll(&mut cx)
        }));
        assert!(first.is_err());

        let mut builder = FlameGraphBuilder::default();
        builder.visit_root(&shared);
        let profile = builder.finish();
        assert_eq!(mem::size_of_val(&shared), profile.flamegraph().total_size());
        assert!(profile.warnings_str().contains("was poisoned"));
        let unique = crate::estimate_unique_allocated_data(&shared);
        assert_eq!(0, unique.bytes);
        assert!(unique.complete);
    }

    #[test]
    fn profiling_atomic_waker_does_not_consume_registration() {
        use std::sync::Arc;
        use std::task::{Wake, Waker};

        struct Task(Vec<u8>);
        impl Wake for Task {
            fn wake(self: Arc<Self>) {
                assert_eq!(64, self.0.len());
            }
        }
        let task = Arc::new(Task(vec![0; 64]));
        let atomic = AtomicWaker::new();
        let waker = Waker::from(task.clone());
        atomic.register(&waker);
        let mut builder = FlameGraphBuilder::default();
        builder.visit_root(&atomic);
        let profile = builder.finish();
        assert_eq!(mem::size_of_val(&atomic), profile.flamegraph().total_size());
        assert!(profile.warnings_str().contains("registered task state is opaque"));
        assert!(atomic.take().unwrap().will_wake(&waker));
    }
}
