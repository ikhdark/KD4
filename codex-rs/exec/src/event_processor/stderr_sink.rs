//! Owns writing progress to stderr after the reader may have gone away.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// Preserve the first stderr failure and never retry an unusable sink. In
/// human mode this does not revoke an independently accepted stdout or file.
#[derive(Default)]
pub(crate) struct FallibleStderr {
    error: Option<std::io::Error>,
    failed: bool,
    cancelled: Option<Arc<AtomicBool>>,
}

impl FallibleStderr {
    pub(crate) fn set_cancellation(&mut self, cancelled: Arc<AtomicBool>) {
        self.cancelled = Some(cancelled);
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.as_ref().is_some_and(|stop| stop.load(Ordering::Acquire))
    }

    pub(crate) fn write(&mut self, args: std::fmt::Arguments<'_>) {
        use std::io::Write;
        if !self.failed && !self.cancelled()
            && let Err(error) = std::io::stderr().write_fmt(args)
        {
            self.failed = true;
            self.error = Some(std::io::Error::new(error.kind(), format!("stderr: {error}")));
        }
    }

    pub(crate) fn take_error(&mut self) -> Option<std::io::Error> {
        self.error.take()
    }
}
