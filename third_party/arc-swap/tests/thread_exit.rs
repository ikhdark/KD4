#![cfg(windows)]

use arc_swap::ArcSwap;
#[cfg(feature = "experimental-thread-local")]
use arc_swap::ArcSwapOption;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;
use std::thread;

thread_local! {
    // Count only allocations inside the measured load on this worker. The
    // harness, worker startup, TLS teardown, and the test's own Arc allocations
    // do not count.
    static LOAD_ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
    #[cfg(feature = "experimental-thread-local")]
    static LOAD_ON_DETACH: Cell<bool> = const { Cell::new(false) };
}

struct CountAllocations;

unsafe impl GlobalAlloc for CountAllocations {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LOAD_ALLOCATIONS.try_with(|count| {
            if let Some(n) = count.get() {
                count.set(Some(n + 1));
            }
        });
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static ALLOCATOR: CountAllocations = CountAllocations;

#[cfg(feature = "experimental-thread-local")]
static DETACH_LOADS: AtomicUsize = AtomicUsize::new(0);

#[cfg(feature = "experimental-thread-local")]
#[used]
#[link_section = ".CRT$XLY"]
static LATE_DETACH: extern "system" fn(*mut core::ffi::c_void, u32, *mut core::ffi::c_void) =
    late_detach;

#[cfg(feature = "experimental-thread-local")]
extern "system" fn late_detach(
    _module: *mut core::ffi::c_void,
    reason: u32,
    _reserved: *mut core::ffi::c_void,
) {
    if reason == 3 && LOAD_ON_DETACH.with(Cell::get) {
        // The application's PE TLS callback runs after ArcSwap's .CRT$XLB
        // callback. This must work without leaving a node owned by a dead
        // worker, even on a worker that has not used ArcSwap before.
        static EMPTY: ArcSwapOption<u32> = ArcSwapOption::const_empty();
        if EMPTY.load().is_none() {
            DETACH_LOADS.fetch_add(1, Relaxed);
        }
    }
}

struct Tracked {
    value: u32,
    drops: Arc<AtomicUsize>,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Relaxed);
    }
}

#[test]
fn thread_exit_reuses_node_with_live_guard() {
    const WORKERS: usize = 64;
    #[cfg(feature = "experimental-thread-local")]
    unsafe {
        std::ptr::read_volatile(&LATE_DETACH);
    }

    let drops = Arc::new(AtomicUsize::new(0));
    let shared = Arc::new(ArcSwap::from_pointee(Tracked {
        value: 1,
        drops: Arc::clone(&drops),
    }));

    let current = Arc::clone(&shared);
    let guard = thread::spawn(move || current.load()).join().unwrap();

    let mut allocations = 0;
    for _ in 0..WORKERS {
        let current = Arc::clone(&shared);
        #[cfg(feature = "experimental-thread-local")]
        thread::spawn(|| LOAD_ON_DETACH.with(|enabled| enabled.set(true)))
            .join()
            .unwrap();
        allocations += thread::spawn(move || {
            #[cfg(feature = "experimental-thread-local")]
            LOAD_ON_DETACH.with(|enabled| enabled.set(true));
            LOAD_ALLOCATIONS.with(|count| count.set(Some(0)));
            let guard = current.load();
            let during_load = LOAD_ALLOCATIONS.with(|count| count.take().unwrap());
            assert_eq!(guard.value, 1);
            during_load
        })
        .join()
        .unwrap();
    }
    #[cfg(feature = "experimental-thread-local")]
    assert_eq!(DETACH_LOADS.load(Relaxed), WORKERS * 2);
    assert_eq!(allocations, 0, "reader allocated after prior worker exit");

    shared.store(Arc::new(Tracked {
        value: 2,
        drops: Arc::clone(&drops),
    }));
    assert_eq!(shared.load().value, 2);
    assert_eq!(guard.value, 1);
    assert_eq!(drops.load(Relaxed), 0);
    drop(guard);
    assert_eq!(drops.load(Relaxed), 1);
}
