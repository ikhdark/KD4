//! POSIX shared memory
//!
//! # Example
//!
//! This example uses the `mm` feature.
//!
//! ```
//! # #[cfg(feature = "mm")]
//! # fn main() -> rustix::io::Result<()> {
//! use rustix::fs::{ftruncate, Mode};
//! use rustix::mm::{mmap, munmap, MapFlags, ProtFlags};
//! use rustix::shm;
//! use std::mem::size_of;
//! use std::ptr::null_mut;
//!
//! // A type describing the data to be shared.
//! #[repr(C)]
//! struct MyBufferType {
//!     counter: u32,
//! }
//!
//! // Create the shared memory object.
//! let shm_path = format!("/rustix-shm-example-{}", std::process::id());
//! let fd = shm::open(
//!     shm_path.as_str(),
//!     shm::OFlags::CREATE | shm::OFlags::EXCL | shm::OFlags::RDWR,
//!     Mode::RUSR | Mode::WUSR,
//! )?;
//!
//! // No other process needs to open this example object by name. Remove the
//! // name now so later errors cannot leave it behind; the fd keeps the object
//! // alive. If peers need to open it by name, coordinate unlinking with them.
//! shm::unlink(shm_path.as_str())?;
//!
//! let size = size_of::<MyBufferType>();
//! ftruncate(&fd, size as u64)?;
//!
//! // Map the shared memory object into our address space.
//! //
//! // SAFETY: We're creating a new mapping that's independent of any existing
//! // memory allocations. There are interesting things to say about *using*
//! // `ptr`, but that's for another safety comment.
//! let ptr = unsafe {
//!     mmap(
//!         null_mut(),
//!         size,
//!         ProtFlags::READ | ProtFlags::WRITE,
//!         MapFlags::SHARED,
//!         &fd,
//!         0,
//!     )?
//! };
//!
//! // SAFETY: This mapping is writable and large enough for MyBufferType.
//! // No other code accesses the mapping or has a descriptor to the object.
//! unsafe { ptr.cast::<MyBufferType>().write(MyBufferType { counter: 0 }) };
//!
//! // SAFETY: The mapping is still live, and nothing will use it after this.
//! unsafe { munmap(ptr, size) }
//! # }
//! # #[cfg(not(feature = "mm"))]
//! # fn main() {}
//! ```

#![allow(unused_qualifications)]

use crate::fd::OwnedFd;
use crate::{backend, io, path};

use super::shm;
pub use crate::backend::fs::types::Mode;
pub use crate::backend::shm::types::ShmOFlags as OFlags;
#[deprecated(note = "Use `shm::OFlags`.")]
#[doc(hidden)]
pub use crate::backend::shm::types::ShmOFlags;
#[deprecated(note = "Use `shm::open`.")]
#[doc(hidden)]
pub use open as shm_open;
#[deprecated(note = "Use `shm::unlink`.")]
#[doc(hidden)]
pub use unlink as shm_unlink;

/// `shm_open(name, oflags, mode)`—Opens a shared memory object.
///
/// For portability, `name` should begin with a slash, contain no other
/// slashes, and be no longer than an implementation-defined limit (255 on
/// Linux).
///
/// Exactly one of [`shm::OFlags::RDONLY`] and [`shm::OFlags::RDWR`] should be
/// passed. The file descriptor will be opened with `FD_CLOEXEC` set.
///
/// # References
///  - [POSIX]
///  - [Linux]
///
/// [POSIX]: https://pubs.opengroup.org/onlinepubs/9799919799/functions/shm_open.html
/// [Linux]: https://man7.org/linux/man-pages/man3/shm_open.3.html
#[doc(alias = "shm_open")]
#[inline]
pub fn open<P: path::Arg>(name: P, flags: shm::OFlags, mode: Mode) -> io::Result<OwnedFd> {
    name.into_with_c_str(|name| backend::shm::syscalls::shm_open(name, flags, mode))
}

/// `shm_unlink(name)`—Unlinks a shared memory object.
///
/// # References
///  - [POSIX]
///  - [Linux]
///
/// [POSIX]: https://pubs.opengroup.org/onlinepubs/9799919799/functions/shm_unlink.html
/// [Linux]: https://man7.org/linux/man-pages/man3/shm_unlink.3.html
#[doc(alias = "shm_unlink")]
#[inline]
pub fn unlink<P: path::Arg>(name: P) -> io::Result<()> {
    name.into_with_c_str(backend::shm::syscalls::shm_unlink)
}
