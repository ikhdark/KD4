//! The `select` function.
//!
//! # Safety
//!
//! `select` is unsafe due to I/O safety.
#![allow(unsafe_code)]

#[cfg(any(linux_like, target_os = "wasi"))]
use crate::backend::c;
use crate::event::Timespec;
use crate::fd::RawFd;
use crate::{backend, io};
use core::mem::size_of;
#[cfg(any(windows, target_os = "wasi"))]
use core::mem::{align_of, size_of_val};
#[cfg(any(windows, target_os = "wasi"))]
use core::slice;

/// wasi-libc's `fd_set` type. The libc bindings for it have private fields, so
/// we redeclare it for ourselves so that we can access the fields. They're
/// publicly exposed in wasi-libc.
#[cfg(target_os = "wasi")]
#[repr(C)]
struct FD_SET {
    /// The wasi-libc headers call this `__nfds`.
    fd_count: usize,
    /// The wasi-libc headers call this `__fds`.
    fd_array: [i32; c::FD_SETSIZE],
}

#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::FD_SET;

/// Storage element type for use with [`select`].
#[cfg(all(
    target_pointer_width = "64",
    any(windows, target_os = "freebsd", target_os = "dragonfly")
))]
#[repr(transparent)]
#[derive(Copy, Clone, Default)]
pub struct FdSetElement(pub(crate) u64);

/// Storage element type for use with [`select`].
#[cfg(linux_like)]
#[repr(transparent)]
#[derive(Copy, Clone, Default)]
pub struct FdSetElement(pub(crate) c::c_ulong);

/// Storage element type for use with [`select`].
#[cfg(not(any(
    linux_like,
    target_os = "wasi",
    all(
        target_pointer_width = "64",
        any(windows, target_os = "freebsd", target_os = "dragonfly")
    )
)))]
#[repr(transparent)]
#[derive(Copy, Clone, Default)]
pub struct FdSetElement(pub(crate) u32);

/// Storage element type for use with [`select`].
#[cfg(target_os = "wasi")]
#[repr(transparent)]
#[derive(Copy, Clone, Default)]
pub struct FdSetElement(pub(crate) usize);

/// `select(nfds, readfds, writefds, exceptfds, timeout)`—Wait for events on
/// sets of file descriptors.
///
/// If an unsupported timeout is passed, this function fails with
/// [`io::Errno::INVAL`].
///
/// For each supplied slice, allocate at least
/// [`fd_set_num_elements`](fd_set_num_elements)`(set_count, nfds)`
/// default-initialized elements, where `set_count` is the maximum number of
/// descriptors in that set and `nfds` is one greater than the highest
/// descriptor in any set. On Windows, `nfds` is ignored; pass zero to both
/// functions. On bitvector platforms, `set_count` is ignored.
///
/// Unlike POSIX, this wrapper accepts dynamically sized sets rather than
/// requiring a fixed-size `fd_set`. On WASI, the native call still limits
/// the number of active descriptors in a set to `FD_SETSIZE`.
///
/// In particular, on Apple platforms, this function behaves as if
/// `_DARWIN_UNLIMITED_SELECT` were predefined.
///
/// On illumos, this function is not defined because the `select` function on
/// this platform always has an `FD_SETSIZE` limitation, following POSIX. This
/// platform's documentation recommends using [`poll`] instead.
///
/// [`fd_set_insert`], [`fd_set_remove`], and [`FdSetIter`] are provided for
/// setting, clearing, and iterating with sets.
///
/// [`poll`]: crate::event::poll()
///
/// # Safety
///
/// All fds in all the sets must correspond to open file descriptors.
///
/// # References
///  - [POSIX]
///  - [Linux]
///  - [Apple]
///  - [FreeBSD]
///  - [NetBSD]
///  - [OpenBSD]
///  - [DragonFly BSD]
///  - [Winsock]
///  - [glibc]
///
/// [POSIX]: https://pubs.opengroup.org/onlinepubs/9799919799/functions/select.html
/// [Linux]: https://man7.org/linux/man-pages/man2/select.2.html
/// [Apple]: https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/select.2.html
/// [FreeBSD]: https://man.freebsd.org/cgi/man.cgi?query=select&sektion=2
/// [NetBSD]: https://man.netbsd.org/select.2
/// [OpenBSD]: https://man.openbsd.org/select.2
/// [DragonFly BSD]: https://man.dragonflybsd.org/?command=select&section=2
/// [Winsock]: https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-select
/// [glibc]: https://sourceware.org/glibc/manual/latest/html_node/Waiting-for-I_002fO.html#index-select
pub unsafe fn select(
    nfds: i32,
    readfds: Option<&mut [FdSetElement]>,
    writefds: Option<&mut [FdSetElement]>,
    exceptfds: Option<&mut [FdSetElement]>,
    timeout: Option<&Timespec>,
) -> io::Result<i32> {
    backend::event::syscalls::select(nfds, readfds, writefds, exceptfds, timeout)
}

#[cfg(not(any(windows, target_os = "wasi")))]
const BITS: usize = size_of::<FdSetElement>() * 8;

/// Set `fd` in the set pointed to by `fds`.
///
/// # Panics
///
/// Panics if the backing slice cannot hold a new descriptor or has an invalid
/// array-set count. Reinserting an existing descriptor requires no extra space.
#[doc(alias = "FD_SET")]
#[inline]
pub fn fd_set_insert(fds: &mut [FdSetElement], fd: RawFd) {
    #[cfg(not(any(windows, target_os = "wasi")))]
    {
        let fd = fd as usize;
        fds[fd / BITS].0 |= 1 << (fd % BITS);
    }

    #[cfg(any(windows, target_os = "wasi"))]
    {
        let count = fd_array_count(fds).expect("invalid fd-set count");
        if !fd_array(fds, count).contains(&fd) {
            set_fd_array_count_and_slot(fds, count + 1, count, fd);
        }
    }
}

/// Clear `fd` in the set pointed to by `fds`.
#[doc(alias = "FD_CLR")]
#[inline]
pub fn fd_set_remove(fds: &mut [FdSetElement], fd: RawFd) {
    #[cfg(not(any(windows, target_os = "wasi")))]
    {
        let fd = fd as usize;
        fds[fd / BITS].0 &= !(1 << (fd % BITS));
    }

    #[cfg(any(windows, target_os = "wasi"))]
    {
        let count = fd_array_count(fds).expect("invalid fd-set count");
        let array = fd_array(fds, count);
        if let Some(pos) = array.iter().position(|&entry| entry == fd) {
            let last = array[count - 1];
            set_fd_array_count_and_slot(fds, count - 1, pos, last);
        }
    }
}

/// Compute the minimum `nfds` value needed for the set pointed to by `fds`.
#[inline]
pub fn fd_set_bound(fds: &[FdSetElement]) -> RawFd {
    #[cfg(not(any(windows, target_os = "wasi")))]
    {
        if let Some(position) = fds.iter().rposition(|element| element.0 != 0) {
            let element = fds[position].0;
            (position * BITS + (BITS - element.leading_zeros() as usize)) as RawFd
        } else {
            0
        }
    }

    #[cfg(any(windows, target_os = "wasi"))]
    {
        let count = fd_array_count(fds).expect("invalid fd-set count");
        fd_array(fds, count)
            .iter()
            .copied()
            .fold(0, |bound, fd| bound.max(fd.saturating_add(1)))
    }
}

#[cfg(windows)]
type FdCount = u32;
#[cfg(target_os = "wasi")]
type FdCount = usize;

// Offset of the descriptor array after the native count and any padding.
#[cfg(any(windows, target_os = "wasi"))]
const FD_ARRAY_OFFSET: usize = {
    let count = size_of::<FdCount>();
    let align = align_of::<RawFd>();
    (count + align - 1) / align * align
};

#[cfg(any(windows, target_os = "wasi"))]
fn fd_array_capacity(fds: &[FdSetElement]) -> usize {
    size_of_val(fds).saturating_sub(FD_ARRAY_OFFSET) / size_of::<RawFd>()
}

#[cfg(any(windows, target_os = "wasi"))]
pub(crate) fn fd_array_count(fds: &[FdSetElement]) -> Option<usize> {
    if fds.is_empty() {
        return Some(0);
    }
    if size_of_val(fds) < FD_ARRAY_OFFSET {
        return None;
    }

    // SAFETY: The checked header fits, storage is initialized and aligned,
    // and every bit pattern is valid for the native integer count.
    let count = unsafe { fds.as_ptr().cast::<FdCount>().read() } as usize;
    (count <= fd_array_capacity(fds)).then_some(count)
}

#[cfg(any(windows, target_os = "wasi"))]
fn fd_array(fds: &[FdSetElement], count: usize) -> &[RawFd] {
    if count == 0 {
        return &[];
    }
    assert!(count <= fd_array_capacity(fds), "invalid fd-set count");
    // SAFETY: The storage contains the header and the checked number of
    // entries, with native alignment and initialized integer contents.
    unsafe {
        let start = fds.as_ptr().cast::<u8>().add(FD_ARRAY_OFFSET);
        slice::from_raw_parts(start.cast::<RawFd>(), count)
    }
}

#[cfg(any(windows, target_os = "wasi"))]
fn set_fd_array_count_and_slot(fds: &mut [FdSetElement], count: usize, slot: usize, fd: RawFd) {
    assert!(slot < fd_array_capacity(fds), "fd-set capacity exceeded");
    let count = FdCount::try_from(count).expect("fd-set count overflow");
    // SAFETY: The checked slot and the header lie within the initialized,
    // suitably aligned backing storage and occupy disjoint bytes.
    unsafe {
        let ptr = fds.as_mut_ptr();
        let array = ptr.cast::<u8>().add(FD_ARRAY_OFFSET).cast::<RawFd>();
        array.add(slot).write(fd);
        ptr.cast::<FdCount>().write(count);
    }
}

/// Compute the number of `FdSetElement`s needed to hold a set which can
/// contain up to `set_count` file descriptors with values less than `nfds`.
///
/// # Panics
///
/// On Windows and WASI, panics if the requested capacity cannot be represented.
#[inline]
pub fn fd_set_num_elements(set_count: usize, nfds: RawFd) -> usize {
    #[cfg(any(windows, target_os = "wasi"))]
    {
        let _ = nfds;

        fd_set_num_elements_for_fd_array(set_count)
    }

    #[cfg(not(any(windows, target_os = "wasi")))]
    {
        let _ = set_count;

        fd_set_num_elements_for_bitvector(nfds)
    }
}

/// `fd_set_num_elements` implementation on platforms with fd arrays.
#[cfg(any(windows, target_os = "wasi"))]
#[inline]
pub(crate) fn fd_set_num_elements_for_fd_array(set_count: usize) -> usize {
    assert!(
        FdCount::try_from(set_count).is_ok(),
        "fd-set count overflow"
    );
    let bytes = set_count
        .checked_mul(size_of::<RawFd>())
        .and_then(|bytes| bytes.checked_add(FD_ARRAY_OFFSET))
        .expect("fd-set allocation size overflow");
    // Preserve the previous minimum native-size allocation.
    let bytes = bytes.max(size_of::<FD_SET>());
    div_ceil(bytes, size_of::<FdSetElement>())
}

/// `fd_set_num_elements` implementation on platforms with bitvector
/// implementations.
#[cfg(not(any(windows, target_os = "wasi")))]
#[inline]
pub(crate) fn fd_set_num_elements_for_bitvector(nfds: RawFd) -> usize {
    // Allocate space for a dense bitvector for `nfds` bits.
    let nfds = nfds as usize;
    div_ceil(nfds, BITS)
}

fn div_ceil(lhs: usize, rhs: usize) -> usize {
    let d = lhs / rhs;
    let r = lhs % rhs;
    if r > 0 {
        d + 1
    } else {
        d
    }
}

/// An iterator over the fds in a set.
#[doc(alias = "FD_ISSET")]
#[cfg(not(any(windows, target_os = "wasi")))]
pub struct FdSetIter<'a> {
    current: usize,
    fds: &'a [FdSetElement],
}

/// An iterator over the fds in a set.
#[doc(alias = "FD_ISSET")]
#[cfg(any(windows, target_os = "wasi"))]
pub struct FdSetIter<'a> {
    current: usize,
    fds: &'a [FdSetElement],
}

impl<'a> FdSetIter<'a> {
    /// Construct a `FdSetIter` for the given set.
    pub fn new(fds: &'a [FdSetElement]) -> Self {
        Self { current: 0, fds }
    }
}

#[cfg(not(any(windows, target_os = "wasi")))]
impl<'a> Iterator for FdSetIter<'a> {
    type Item = RawFd;

    fn next(&mut self) -> Option<Self::Item> {
        if self.current == usize::MAX {
            return None;
        }
        let word = self.current / BITS;
        let element = self.fds.get(word)?;
        let shifted = element.0 >> (self.current % BITS);
        let next = if shifted != 0 {
            Some(self.current + shifted.trailing_zeros() as usize)
        } else {
            self.fds[word + 1..]
                .iter()
                .position(|element| element.0 != 0)
                .and_then(|index| {
                    let word = word + 1 + index;
                    word.checked_mul(BITS)?
                        .checked_add(self.fds[word].0.trailing_zeros() as usize)
                })
        };
        match next.and_then(|fd| RawFd::try_from(fd).ok()) {
            Some(fd) => {
                self.current = fd as usize + 1;
                Some(fd)
            }
            None => {
                self.current = usize::MAX;
                None
            }
        }
    }
}

#[cfg(any(windows, target_os = "wasi"))]
impl<'a> Iterator for FdSetIter<'a> {
    type Item = RawFd;

    fn next(&mut self) -> Option<Self::Item> {
        let count = fd_array_count(self.fds).expect("invalid fd-set count");
        let fd = *fd_array(self.fds, count).get(self.current)?;
        self.current += 1;
        Some(fd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{align_of, size_of};

    #[test]
    #[cfg(any(windows, target_os = "wasi"))]
    fn layouts() {
        assert!(align_of::<FdSetElement>() >= align_of::<FD_SET>());
        assert_eq!(memoffset::offset_of!(FD_SET, fd_count), 0);
        assert_eq!(memoffset::offset_of!(FD_SET, fd_array), FD_ARRAY_OFFSET);
        let count = memoffset::span_of!(FD_SET, fd_array).len() / size_of::<RawFd>();
        assert_eq!(
            fd_set_num_elements_for_fd_array(count),
            div_ceil(size_of::<FD_SET>(), size_of::<FdSetElement>())
        );
        assert_eq!(
            fd_set_num_elements_for_fd_array(0),
            div_ceil(size_of::<FD_SET>(), size_of::<FdSetElement>())
        );
    }

    #[test]
    #[cfg(any(windows, target_os = "wasi"))]
    fn array_set_operations() {
        const EMPTY: FdSetElement = FdSetElement(0);
        assert_eq!(fd_set_bound(&[]), 0);
        assert_eq!(FdSetIter::new(&[]).next(), None);
        fd_set_remove(&mut [], 11);

        // Use a compact buffer even if the sizing helper normally allocates
        // at least the native declaration's length.
        let compact = div_ceil(
            FD_ARRAY_OFFSET + size_of::<RawFd>(),
            size_of::<FdSetElement>(),
        );
        let mut buf = [EMPTY; 2];
        let singleton = &mut buf[..compact];
        fd_set_insert(singleton, 11);
        fd_set_insert(singleton, 11);
        assert_eq!(fd_set_bound(singleton), 12);
        fd_set_remove(singleton, 11);
        assert_eq!(FdSetIter::new(singleton).next(), None);

        let mut buf = [EMPTY; 2048];
        let set = &mut buf[..fd_set_num_elements(72, 0)];
        fd_set_insert(set, 11);
        fd_set_insert(set, 22);
        fd_set_insert(set, 33);
        fd_set_remove(set, 22);
        fd_set_remove(set, 99);
        assert!(FdSetIter::new(set).eq([11, 33]));
        fd_set_remove(set, 11);
        assert!(FdSetIter::new(set).eq([33]));
        fd_set_remove(set, 33);

        let capacity = fd_array_capacity(set);
        for fd in 0..capacity {
            fd_set_insert(set, fd as RawFd);
        }
        fd_set_insert(set, 2); // A duplicate is harmless at full capacity.
        fd_set_remove(set, 65);
        assert_eq!(FdSetIter::new(set).count(), capacity - 1);
        assert_eq!(FdSetIter::new(set).nth(65), Some((capacity - 1) as RawFd));
        fd_set_remove(set, (capacity - 2) as RawFd);
        assert_eq!(FdSetIter::new(set).count(), capacity - 2);
    }

    #[test]
    #[cfg(all(windows, feature = "std"))]
    fn winsock_select_uses_array_layout() {
        use std::net::UdpSocket;
        use std::os::windows::io::AsRawSocket;
        use std::vec;

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let fd = socket.as_raw_socket();
        let mut writes = vec![FdSetElement::default(); fd_set_num_elements(1, 0)];
        fd_set_insert(&mut writes, fd);
        let timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: The socket remains open, and the set has validated storage.
        let ready = unsafe { select(0, None, Some(&mut writes), None, Some(&timeout)) };
        assert_eq!(ready, Ok(1));
        assert!(FdSetIter::new(&writes).eq([fd]));
    }

    #[test]
    #[cfg(any(windows, target_os = "wasi"))]
    #[should_panic(expected = "fd-set")]
    fn array_set_impossible_capacity() {
        fd_set_num_elements(usize::MAX, 0);
    }

    #[test]
    #[cfg(any(windows, target_os = "wasi"))]
    #[should_panic(expected = "fd-set capacity exceeded")]
    fn array_set_full() {
        let mut set = [FdSetElement(0); 2];
        for fd in 0..fd_array_capacity(&set) {
            fd_set_insert(&mut set, fd as RawFd);
        }
        fd_set_insert(&mut set, RawFd::MAX);
    }

    #[test]
    #[cfg(any(windows, target_os = "wasi"))]
    fn array_set_truncation_is_detected() {
        let set = &mut [FdSetElement(0); 8];
        for fd in 0..fd_array_capacity(set) {
            fd_set_insert(set, fd as RawFd);
        }
        assert_eq!(fd_array_count(&set[..1]), None);
    }

    #[test]
    #[cfg(not(any(windows, target_os = "wasi")))]
    fn sparse_bitvector_exhaustion() {
        let mut set = [FdSetElement(0); 1024];
        let fd = 1000;
        let size = fd_set_num_elements(1, fd + 1);
        fd_set_insert(&mut set[..size], fd);
        let mut iter = FdSetIter::new(&set);
        assert_eq!(iter.next(), Some(fd));
        assert_eq!(iter.next(), None);
        assert_eq!(iter.current, usize::MAX);
        assert_eq!(iter.next(), None);
        assert_eq!(iter.current, usize::MAX);
    }

    #[test]
    #[cfg(any(bsd, linux_kernel))]
    fn layouts() {
        use crate::backend::c;

        // The `FdSetElement` array should be suitably aligned.
        assert_eq!(align_of::<FdSetElement>(), align_of::<c::fd_set>());

        // The layout of `fd_set` should match our layout of a set of the same
        // size.
        assert_eq!(
            fd_set_num_elements_for_bitvector(c::FD_SETSIZE as RawFd) * size_of::<FdSetElement>(),
            size_of::<c::fd_set>()
        );
    }
}
