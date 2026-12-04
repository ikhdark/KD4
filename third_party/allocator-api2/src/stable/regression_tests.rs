use super::alloc::{AllocError, Allocator, Global, Layout, System};
use super::boxed::Box;
use super::vec::Vec;
use core::cell::{Cell, RefCell};
use core::ops::{Bound, RangeBounds};
use core::ptr::NonNull;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Recording {
    blocks: RefCell<BTreeMap<usize, (NonNull<u8>, Layout)>>,
    allocations: Cell<usize>,
    deallocations: Cell<usize>,
    shrinks: Cell<usize>,
    requested: Cell<usize>,
}

unsafe impl Allocator for Recording {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        let backing = Layout::from_size_align(layout.size().max(1), layout.align()).unwrap();
        let block = Global.allocate(backing)?;
        let ptr = block.cast::<u8>();
        assert!(self
            .blocks
            .borrow_mut()
            .insert(ptr.as_ptr() as usize, (ptr, backing))
            .is_none());
        self.allocations.set(self.allocations.get() + 1);
        self.requested.set(layout.size());
        Ok(block)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        let (_, backing) = self
            .blocks
            .borrow_mut()
            .remove(&(ptr.as_ptr() as usize))
            .expect("not a live block");
        assert_eq!(backing.align(), layout.align());
        assert!(backing.size() >= layout.size());
        unsafe { Global.deallocate(ptr, backing) };
        self.deallocations.set(self.deallocations.get() + 1);
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        assert_eq!(old.align(), new.align());
        assert!(old.size() >= new.size());
        self.shrinks.set(self.shrinks.get() + 1);
        let (_, backing) = self.blocks.borrow()[&(ptr.as_ptr() as usize)];
        let slice = core::ptr::slice_from_raw_parts_mut(ptr.as_ptr(), backing.size());
        Ok(NonNull::new(slice).unwrap())
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        for (_, (ptr, backing)) in core::mem::take(self.blocks.get_mut()) {
            unsafe { Global.deallocate(ptr, backing) };
        }
    }
}

struct ChangingBounds {
    start: Cell<usize>,
    end: Cell<usize>,
    starts: (usize, usize),
    ends: (usize, usize),
}

impl ChangingBounds {
    fn new() -> Self {
        Self {
            start: Cell::new(0),
            end: Cell::new(0),
            // Both ranges are valid independently, but only the first is
            // selected. The baseline check never needs to exercise UB.
            starts: (1, 2),
            ends: (3, 4),
        }
    }

    fn assert_read_once(&self) {
        assert_eq!((self.start.get(), self.end.get()), (1, 1));
    }
}

impl RangeBounds<usize> for &ChangingBounds {
    fn start_bound(&self) -> Bound<&usize> {
        let calls = self.start.get();
        self.start.set(calls + 1);
        Bound::Included(if calls == 0 { &self.starts.0 } else { &self.starts.1 })
    }

    fn end_bound(&self) -> Bound<&usize> {
        let calls = self.end.get();
        self.end.set(calls + 1);
        Bound::Excluded(if calls == 0 { &self.ends.0 } else { &self.ends.1 })
    }
}

#[test]
fn range_callbacks_and_panics_preserve_vector() {
    let range = ChangingBounds::new();
    let mut values = crate::vec![0, 1, 2, 3, 4];
    assert_eq!(values.drain(&range).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(values, [0, 3, 4]);
    range.assert_read_once();

    let range = ChangingBounds::new();
    let mut values = crate::vec![0, 1, 2, 3, 4];
    values.extend_from_within(&range);
    assert_eq!(values, [0, 1, 2, 3, 4, 1, 2]);
    range.assert_read_once();

    let range = ChangingBounds::new();
    let mut values = crate::vec![0, 1, 2, 3, 4];
    assert_eq!(values.splice(&range, [8]).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(values, [0, 8, 3, 4]);
    range.assert_read_once();

    for range in [
        (Bound::Excluded(usize::MAX), Bound::Unbounded),
        (Bound::Unbounded, Bound::Included(usize::MAX)),
        (Bound::Included(3), Bound::Excluded(2)),
        (Bound::Included(1), Bound::Excluded(5)),
    ] {
        assert!(catch_unwind(AssertUnwindSafe(|| drop(values.drain(range)))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| values.extend_from_within(range))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| drop(values.splice(range, [9])))).is_err());
        assert_eq!(values, [0, 8, 3, 4]);
    }
}

#[test]
fn insert_rejects_invalid_index_before_growth() {
    let allocator = Recording::default();
    let mut values = Vec::with_capacity_in(2, &allocator);
    values.extend([10, 20]);
    for index in [3, usize::MAX] {
        assert!(catch_unwind(AssertUnwindSafe(|| values.insert(index, 30))).is_err());
        assert_eq!(values, [10, 20]);
        assert_eq!(allocator.allocations.get(), 1);
    }

    values.insert(1, 15);
    values.insert(values.len(), 30);
    assert_eq!(values, [10, 15, 20, 30]);
    values.reserve(8);
    let allocations = allocator.allocations.get();
    assert!(catch_unwind(AssertUnwindSafe(|| values.insert(5, 0))).is_err());
    assert_eq!(allocator.allocations.get(), allocations);
    assert_eq!(values, [10, 15, 20, 30]);
}

#[test]
fn splice_initializes_holes_and_restores_tail_on_unwind() {
    let mut values = Vec::with_capacity(4);
    values.extend([&0, &9]);
    drop(values.splice(1..1, [&1, &2, &3]));
    assert_eq!(values, [&0, &1, &2, &3, &9]);

    let mut values = crate::vec![&0, &9];
    drop(values.splice(1..1, core::iter::IntoIterator::into_iter([&1, &2, &3]).filter(|_| true)));
    assert_eq!(values, [&0, &1, &2, &3, &9]);

    struct Partial(bool);
    impl Iterator for Partial {
        type Item = &'static u8;
        fn next(&mut self) -> Option<Self::Item> {
            if core::mem::replace(&mut self.0, true) {
                panic!("replacement failed");
            }
            Some(&7)
        }
        fn size_hint(&self) -> (usize, Option<usize>) {
            (3, None)
        }
    }
    let mut values = crate::vec![&0, &9];
    assert!(catch_unwind(AssertUnwindSafe(|| drop(values.splice(1..1, Partial(false))))).is_err());
    assert_eq!(values, [&0, &7, &9]);
}

#[test]
fn zero_byte_boxes_drop_pointees_without_allocator_calls() {
    static DROPS: AtomicUsize = AtomicUsize::new(0);

    #[repr(align(64))]
    struct Aligned;
    impl Drop for Aligned {
        fn drop(&mut self) {
            DROPS.fetch_add(1, Ordering::Relaxed);
        }
    }

    let allocator = Recording::default();
    drop(Box::new_in(Aligned, &allocator));
    drop(Box::into_inner(Box::new_in(Aligned, &allocator)));
    drop(Box::<Aligned, _>::try_new_uninit_in(&allocator).unwrap());
    drop(Box::<Aligned, _>::try_new_zeroed_in(&allocator).unwrap());
    drop(Box::<[u32], _>::try_new_uninit_slice_in(0, &allocator).unwrap());
    drop(Box::<[u32], _>::try_new_zeroed_slice_in(0, &allocator).unwrap());
    drop(Box::<[i32], Recording>::default());
    drop(Box::<str, Recording>::default());
    drop(Vec::<i32, _>::new_in(&allocator).into_boxed_slice());
    drop(crate::vec![in &allocator; Aligned].into_boxed_slice());
    assert_eq!(DROPS.load(Ordering::Relaxed), 3);
    assert_eq!(allocator.allocations.get(), 0);
    assert_eq!(allocator.deallocations.get(), 0);

    let layout = Layout::new::<Aligned>();
    let raw = allocator.allocate(layout).unwrap().cast::<Aligned>();
    unsafe {
        raw.as_ptr().write(Aligned);
        drop(Box::from_raw_in(raw.as_ptr(), &allocator));
    }
    assert_eq!(DROPS.load(Ordering::Relaxed), 4);
    assert_eq!(allocator.blocks.borrow().len(), 1);
    unsafe { allocator.deallocate(raw.cast(), layout) };
    assert!(allocator.blocks.borrow().is_empty());
}

#[test]
fn box_allocation_is_released_if_destructor_unwinds() {
    struct DropProbe<'a>(&'a Cell<usize>, bool);
    impl Drop for DropProbe<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
            if self.1 {
                panic!("drop failed");
            }
        }
    }

    let allocator = Recording::default();
    let calls = Cell::new(0);
    let value = Box::new_in(DropProbe(&calls, true), &allocator);
    assert!(catch_unwind(AssertUnwindSafe(|| drop(value))).is_err());
    assert_eq!(calls.get(), 1);
    assert!(allocator.blocks.borrow().is_empty());
    assert_eq!(allocator.deallocations.get(), 1);

    let value = Box::slice(Box::new_in(
        [DropProbe(&calls, true), DropProbe(&calls, false)],
        &allocator,
    ));
    assert!(catch_unwind(AssertUnwindSafe(|| drop(value))).is_err());
    assert_eq!(calls.get(), 3);
    assert!(allocator.blocks.borrow().is_empty());
    assert_eq!(allocator.deallocations.get(), 2);
}

#[test]
fn shrink_releases_zero_capacity_and_skips_unchanged_capacity() {
    let allocator = Recording::default();
    let mut values = Vec::with_capacity_in(4, &allocator);
    values.shrink_to_fit();
    assert_eq!(values.capacity(), 0);
    assert_eq!(allocator.shrinks.get(), 0);
    assert_eq!(allocator.deallocations.get(), 1);
    assert!(allocator.blocks.borrow().is_empty());

    values.extend([1, 2, 3, 4]);
    let cap = values.capacity();
    let before = (
        allocator.allocations.get(),
        allocator.shrinks.get(),
        allocator.deallocations.get(),
    );
    values.shrink_to(0);
    let after = (
        allocator.allocations.get(),
        allocator.shrinks.get(),
        allocator.deallocations.get(),
    );
    assert_eq!(after, before);
    assert_eq!(values.capacity(), cap);
    assert_eq!(values, [1, 2, 3, 4]);
    values.truncate(2);
    values.shrink_to_fit();
    assert_eq!(allocator.shrinks.get(), before.1 + 1);
    assert_eq!(values, [1, 2]);
    drop(values);
    assert!(allocator.blocks.borrow().is_empty());
}

#[derive(Clone)]
struct Owned(Rc<Recording>);

unsafe impl Allocator for Owned {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        self.0.allocate(layout)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        unsafe { self.0.deallocate(ptr, layout) };
    }
}

#[test]
fn raw_extraction_preserves_allocator_when_requested() {
    let alloc = Rc::new(Recording::default());
    let weak = Rc::downgrade(&alloc);
    let values = crate::vec![in Owned(alloc); 1, 2];
    let (ptr, len, cap, allocator) = values.into_raw_parts_with_alloc();
    assert_eq!(weak.strong_count(), 1);
    let values = unsafe { Vec::from_raw_parts_in(ptr, len, cap, allocator) };
    assert_eq!(values, [1, 2]);
    drop(values);
    assert_eq!(weak.strong_count(), 0);

    let alloc = Rc::new(Recording::default());
    let weak = Rc::downgrade(&alloc);
    let value = Box::new_in(42, Owned(alloc));
    let (ptr, allocator) = Box::into_raw_with_allocator(value);
    assert_eq!(weak.strong_count(), 1);
    let value = unsafe { Box::from_raw_in(ptr, allocator) };
    assert_eq!(*value, 42);
    drop(value);
    assert_eq!(weak.strong_count(), 0);

    let alloc = Rc::new(Recording::default());
    let weak = Rc::downgrade(&alloc);
    let value = Box::new_in(42, Owned(alloc));
    let _ptr = Box::into_raw(value);
    // Deliberately do not access the pointer after the last allocator drops.
    assert_eq!(weak.strong_count(), 0);
}

#[test]
fn flatten_and_macro_forms_keep_valid_uses() {
    let mut rows = Vec::with_capacity(5);
    rows.extend([[1, 2], [3, 4]]);
    let original = rows.as_ptr();
    let flattened = rows.into_flattened();
    assert_eq!(flattened.as_ptr(), original.cast::<i32>());
    assert_eq!(flattened, [1, 2, 3, 4]);
    let empty = crate::vec![[0u32; 0]; 2].into_flattened();
    assert!(empty.is_empty());

    let rows = crate::vec![[(); 2]; 3];
    assert_eq!(rows.into_flattened().len(), 6);

    let rec = Recording::default();
    let mut list: Vec<_, &Recording> = crate::vec![in &rec; 1, 2];
    assert_eq!(list, [1, 2]);
    list.push(3);
    let (ptr, len, cap) = list.into_raw_parts();
    let rebuilt = unsafe { Vec::from_raw_parts_in(ptr, len, cap, &rec) };
    assert_eq!(rebuilt, [1, 2, 3]);
    drop(rebuilt);
    assert!(rec.blocks.borrow().is_empty());
    let system: Vec<_, System> = crate::vec![in System; 4, 5];
    assert_eq!(system, [4, 5]);
    assert_eq!(crate::vec![in System; 6; 2], [6, 6]);
    let empty: Vec<u8, System> = crate::vec![in System];
    assert!(empty.is_empty());
    assert_eq!(crate::vec![in Global; 7, 8], [7, 8]);

    let boxed: Box<dyn core::any::Any> = crate::unsize_box!(Box::new(42u32));
    assert_eq!(*boxed.downcast::<u32>().unwrap(), 42);
}

#[cfg(not(miri))]
#[test]
fn flatten_overflow_drops_original_elements() {
    const CHILD: &str = "ALLOCATOR_API2_TEST_FLATTEN_OVERFLOW_CHILD";
    if std::env::var_os(CHILD).is_some() {
        struct Probe;
        impl Drop for Probe {
            fn drop(&mut self) {
                // This test exercises an enormous logical length with no actual
                // allocation. Observe the first drop without running the rest.
                std::process::exit(77);
            }
        }
        let len = usize::MAX / 2 + 1;
        // The zero-size, inhabited arrays are initialized without any bytes;
        // the dangling pointer is aligned and no backing allocation is owned.
        let values = unsafe {
            Vec::<[Probe; 2]>::from_raw_parts(NonNull::dangling().as_ptr(), len, len)
        };
        let _ = values.into_flattened();
        panic!("flatten overflow should panic");
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "stable::regression_tests::flatten_overflow_drops_original_elements"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(77), "{output:?}");
}

#[test]
fn boxed_io_preserves_vectored_dispatch() {
    #[derive(Default)]
    struct IoProbe {
        scalar: usize,
        vectored: usize,
    }
    impl Read for IoProbe {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            self.scalar += 1;
            Ok(0)
        }
        fn read_vectored(&mut self, bufs: &mut [io::IoSliceMut<'_>]) -> io::Result<usize> {
            self.vectored += 1;
            for buf in bufs.iter_mut() {
                buf[0] = self.vectored as u8;
            }
            Ok(bufs.len())
        }
    }
    impl Write for IoProbe {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.scalar += 1;
            Ok(buf.len())
        }
        fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
            self.vectored += 1;
            Ok(bufs.iter().map(|b| b.len()).sum())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut boxed = Box::new_in(IoProbe::default(), System);
    let mut left = [0];
    let mut right = [0];
    assert_eq!(
        Read::read_vectored(
            &mut boxed,
            &mut [io::IoSliceMut::new(&mut left), io::IoSliceMut::new(&mut right)]
        )
        .unwrap(),
        2,
    );
    assert_eq!((left, right), ([1], [1]));
    assert_eq!(
        Write::write_vectored(&mut boxed, &[io::IoSlice::new(b"a"), io::IoSlice::new(b"bc")])
            .unwrap(),
        3,
    );
    assert_eq!((boxed.vectored, boxed.scalar), (2, 0));

    let mut erased: Box<dyn Write, _> = crate::unsize_box!(Box::new_in(IoProbe::default(), System));
    assert_eq!(
        Write::write_vectored(&mut erased, &[io::IoSlice::new(b"a"), io::IoSlice::new(b"bc")])
            .unwrap(),
        3,
    );
}

#[cfg(feature = "serde")]
#[test]
fn serde_bounds_preallocation_bytes_and_serializes_unsized_boxes() {
    use serde::de::value::{Error, SeqDeserializer, U32Deserializer};
    use serde::{Deserialize, Serialize};

    struct EmptyHint;
    impl Iterator for EmptyHint {
        type Item = u8;
        fn next(&mut self) -> Option<u8> {
            None
        }
        fn size_hint(&self) -> (usize, Option<usize>) {
            (4096, Some(4096))
        }
    }

    #[allow(dead_code)]
    struct Large([u8; 1024]);
    impl<'de> Deserialize<'de> for Large {
        fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
            Ok(Self([u8::deserialize(de)?; 1024]))
        }
    }

    let input = || SeqDeserializer::<_, Error>::new(EmptyHint);
    let values = Vec::<Large, Recording>::deserialize(input()).unwrap();
    assert!(values.is_empty());
    assert_eq!(values.allocator().requested.get(), 1024 * 1024);
    assert_eq!(values.capacity(), 1024);

    let mut values = Vec::<Large, Recording>::with_capacity_in(600, Recording::default());
    values.push(Large([1; 1024]));
    Deserialize::deserialize_in_place(input(), &mut values).unwrap();
    assert!(values.is_empty());
    assert_eq!(values.allocator().requested.get(), 1024 * 1024);
    assert_eq!(values.capacity(), 1024);

    let small = Vec::<u8, Recording>::deserialize(input()).unwrap();
    assert!(small.is_empty());
    assert_eq!(small.allocator().requested.get(), 4096);

    let zst = Vec::<(), Recording>::deserialize(input()).unwrap();
    assert!(zst.is_empty());
    assert_eq!(zst.allocator().allocations.get(), 0);

    fn assert_serialize<T: Serialize>() {}
    assert_serialize::<Box<str>>();
    assert_serialize::<Box<[u8]>>();
    assert_serialize::<Box<str, Recording>>();
    assert_serialize::<Box<[u8], Recording>>();
    assert_serialize::<Box<u32>>();
    let value = Box::<u32>::deserialize(U32Deserializer::<Error>::new(7)).unwrap();
    assert_eq!(*value, 7);
}
