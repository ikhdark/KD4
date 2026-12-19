use std::pin::Pin;
use std::time::Instant;

use crate::rt::{Sleep, Timer};

/// Absolute request cutoff for an upload running independently of the response.
/// Use the caller's runtime clock without requiring a timer on unrelated clients.
#[derive(Clone, Copy, Debug)]
pub struct UploadDeadline {
    at: Instant,
    now: fn() -> Instant,
    sleep_until: fn(Instant) -> Pin<Box<dyn Sleep>>,
}

impl UploadDeadline {
    /// Use a stateless timer backed by the current runtime.
    pub fn new<T: Timer + Default>(at: Instant) -> Self {
        Self {
            at,
            now: || T::default().now(),
            sleep_until: |at| T::default().sleep_until(at),
        }
    }

    pub(crate) fn elapsed(&self) -> bool {
        (self.now)() >= self.at
    }

    pub(crate) fn arm(self) -> UploadTimer {
        UploadTimer {
            deadline: self,
            sleep: (self.sleep_until)(self.at),
        }
    }
}

pub(crate) struct UploadTimer {
    deadline: UploadDeadline,
    sleep: Pin<Box<dyn Sleep>>,
}

impl UploadTimer {
    pub(crate) fn expired(&mut self, cx: &mut std::task::Context<'_>) -> bool {
        self.deadline.elapsed() || self.sleep.as_mut().poll(cx).is_ready()
    }
}
