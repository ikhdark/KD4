use core::sync::atomic::{AtomicPtr, Ordering};

use std::sync::RwLock;

use super::sealed::{CaS, InnerStrategy, Protected};
use crate::as_raw::AsRaw;
use crate::ref_cnt::RefCnt;

impl<T: RefCnt> Protected<T> for T {
    #[inline]
    fn from_inner(ptr: T) -> Self {
        ptr
    }

    #[inline]
    fn into_inner(self) -> T {
        self
    }
}

impl<T: RefCnt> InnerStrategy<T> for RwLock<()> {
    type Protected = T;
    unsafe fn load(&self, storage: &AtomicPtr<T::Base>) -> T {
        let _guard = self.read().expect("We don't panic in here");
        let ptr = storage.load(Ordering::Acquire);
        let ptr = T::from_ptr(ptr as *const T::Base);
        T::inc(&ptr);

        ptr
    }

    unsafe fn wait_for_readers(&self, _: *const T::Base, _: &AtomicPtr<T::Base>) {
        // By acquiring the write lock, we make sure there are no read locks present across it.
        drop(self.write().expect("We don't panic in here"));
    }
}

impl<T: RefCnt> CaS<T> for RwLock<()> {
    unsafe fn compare_and_swap<C: AsRaw<T::Base>>(
        &self,
        storage: &AtomicPtr<T::Base>,
        current: C,
        new: T,
    ) -> Self::Protected {
        let cur = current.as_raw();
        let lock = self.write().expect("We don't panic in here");
        let new = T::into_ptr(new);
        let result = storage.compare_exchange(cur, new, Ordering::AcqRel, Ordering::Acquire);
        let old = match result {
            Ok(old) => T::from_ptr(old),
            Err(old) => {
                // The storage still owns the old reference. Keep it protected
                // until the returned value has its own count.
                let old = T::from_ptr(old);
                T::inc(&old);
                old
            }
        };
        drop(lock);

        // Caller-owned values may run arbitrary code when dropped.
        if result.is_err() {
            drop(T::from_ptr(new));
        }
        drop(current);
        old
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    struct Value<'a>(&'a RwLock<()>);

    impl Drop for Value<'_> {
        fn drop(&mut self) {
            assert!(self.0.try_write().is_ok(), "caller value dropped while locked");
        }
    }

    #[test]
    fn failed_compare_and_swap_drops_caller_values_after_unlocking() {
        let lock = RwLock::new(());
        let initial = Arc::new(Value(&lock));
        let storage = AtomicPtr::new(Arc::into_raw(initial) as *mut _);
        let expected = crate::Guard::from_inner(Arc::new(Value(&lock)));
        let candidate = Arc::new(Value(&lock));
        let returned = unsafe { lock.compare_and_swap(&storage, expected, candidate) };
        assert_eq!(Arc::as_ptr(&returned), storage.load(Ordering::Relaxed));
        drop(returned);
        drop(unsafe { Arc::from_raw(storage.into_inner()) });
    }
}
