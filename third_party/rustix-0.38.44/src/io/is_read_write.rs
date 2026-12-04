//! The [`is_read_write`] function.
//!
//! [`is_read_write`]: https://docs.rs/rustix/*/rustix/io/fn.is_read_write.html

use crate::{backend, io};
use backend::fd::AsFd;

/// Returns a pair of booleans indicating whether the file descriptor is
/// readable and/or writable, respectively.
///
/// Unlike [`is_file_read_write`], this probes streams for read- and write-side
/// shutdown. For message-oriented sockets it reports descriptor access modes,
/// not shutdown state, and does not send or receive messages. The stream probe
/// can raise SIGPIPE on platforms without per-send suppression (Apple and Vita).
///
/// WASI currently returns [`io::Errno::NOSYS`].
///
/// [`is_file_read_write`]: crate::fs::is_file_read_write
#[inline]
#[cfg_attr(docsrs, doc(cfg(all(feature = "fs", feature = "net"))))]
pub fn is_read_write<Fd: AsFd>(fd: Fd) -> io::Result<(bool, bool)> {
    backend::io::syscalls::is_read_write(fd.as_fd())
}
