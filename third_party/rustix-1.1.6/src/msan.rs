#![allow(unsafe_code)]

use core::ffi::c_void;
use core::mem::{size_of, MaybeUninit};

extern "C" {
    /// <https://github.com/gcc-mirror/gcc/blob/28219f7f99a80519d1c6ab5e5dc83b4c7f8d7251/libsanitizer/include/sanitizer/msan_interface.h#L40>
    #[link_name = "__msan_unpoison"]
    pub(crate) fn unpoison(a: *const c_void, size: usize);
}

/// Unpoison the storage in MemorySanitizer's shadow memory. This does not
/// initialize a Rust value or make it safe to call `assume_init`.
pub(crate) fn unpoison_maybe_uninit<T>(t: &MaybeUninit<T>) {
    // SAFETY: The reference guarantees storage for size_of::<T>() bytes.
    unsafe { unpoison(t.as_ptr().cast(), size_of::<T>()) }
}
