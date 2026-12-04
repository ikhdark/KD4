//! Terminal I/O stream operations.
//!
//! This API supports setting arbitrary I/O speeds where the platform can
//! represent them, including Linux and the BSDs.
//!
//! The [`speed`] module provides predefined baud rates for convenience. The
//! setters on [`Termios`] update the attributes in memory and can reject a rate
//! the platform cannot represent. They do not validate device support. Apply
//! the attributes with [`tcsetattr`], and use [`tcgetattr`] to read them back
//! when the exact applied speeds matter.

#[cfg(not(any(
    target_os = "cygwin",
    target_os = "espidf",
    target_os = "haiku",
    target_os = "wasi",
)))]
mod ioctl;
#[cfg(not(target_os = "wasi"))]
mod tc;
#[cfg(not(windows))]
mod tty;
#[cfg(not(any(target_os = "espidf", target_os = "wasi")))]
mod types;

#[cfg(not(any(
    target_os = "cygwin",
    target_os = "espidf",
    target_os = "haiku",
    target_os = "wasi",
)))]
pub use ioctl::*;
#[cfg(not(target_os = "wasi"))]
pub use tc::*;
#[cfg(not(windows))]
pub use tty::*;
#[cfg(not(any(target_os = "espidf", target_os = "wasi")))]
pub use types::*;
