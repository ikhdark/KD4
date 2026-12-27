//! Owns whether this process may open outbound connections at all.

use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

static OFFLINE: AtomicBool = AtomicBool::new(false);

/// Refuse every later route resolution in this process, loopback included.
/// It cannot be undone: an offline run must not regain the network.
pub fn deny_network_for_process() {
    OFFLINE.store(true, Ordering::Release);
}

pub(crate) fn check_network_allowed() -> io::Result<()> {
    if OFFLINE.load(Ordering::Acquire) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "this process runs offline; no connection was opened",
        ));
    }
    Ok(())
}
