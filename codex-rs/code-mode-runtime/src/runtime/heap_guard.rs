//! Owns V8's near-heap-limit callback: a cell that runs out of JavaScript heap
//! ends alone. Without it V8 aborts the host process and every session on it.

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub(super) const HEAP_LIMIT_EXCEEDED: &str = "The cell exceeded its JavaScript heap limit and was stopped. \
Nested calls it had already sent may have taken effect; check before repeating them.";

/// V8 keeps a raw pointer to this state, so its owner must drop the isolate first.
#[derive(Default)]
pub(super) struct HeapGuard {
    isolate: OnceLock<v8::IsolateHandle>,
    tripped: AtomicBool,
}

impl HeapGuard {
    pub(super) fn install(self: &Arc<Self>, isolate: &mut v8::Isolate) {
        let _ = self.isolate.set(isolate.thread_safe_handle());
        isolate.set_slot(Arc::clone(self));
        isolate.add_near_heap_limit_callback(near_heap_limit, Arc::as_ptr(self).cast_mut().cast());
    }
}

/// Once this is true the isolate must not run more JavaScript, and a promise
/// that is still pending can never settle.
pub(super) fn heap_limit_exceeded(isolate: &v8::Isolate) -> bool {
    isolate
        .get_slot::<Arc<HeapGuard>>()
        .is_some_and(|guard| guard.tripped.load(Ordering::Relaxed))
}

unsafe extern "C" fn near_heap_limit(
    data: *mut c_void,
    _current_limit: usize,
    initial_limit: usize,
) -> usize {
    // SAFETY: `install` passed a guard that outlives the isolate.
    let guard = unsafe { &*data.cast::<HeapGuard>() };
    guard.tripped.store(true, Ordering::Relaxed);
    // Script cannot swallow this: V8 rethrows a termination past every TryCatch
    // that still has JavaScript or another TryCatch beneath it.
    if let Some(isolate) = guard.isolate.get() {
        isolate.terminate_execution();
    }
    // V8 aborts the process if it reaches the limit again before unwinding.
    // Script stops at its next function call or loop, but may need its largest
    // array, 1 GiB, until then: leave it the initial limit once more. A native
    // operation such as parsing a huge JSON text never checks, so a second call
    // raises nothing and V8 aborts. Losing the host is better than one cell
    // taking all the memory of the machine.
    initial_limit.saturating_mul(2)
}
