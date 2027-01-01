//! Owns the one-way decision between launching a hook and cancelling it before launch.

use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

use tokio::time::Instant as TokioInstant;

use super::process_custody::HookProcess;

pub(super) const HOOK_LAUNCH_PENDING: u8 = 0;

const HOOK_LAUNCH_ENTERED: u8 = 1;

const HOOK_LAUNCH_CANCELLED: u8 = 2;

pub(super) struct HookLaunchFence {
    pub(super) state: Arc<AtomicU8>,
}

impl HookLaunchFence {
    pub(super) fn new() -> Self {
        Self { state: Arc::new(AtomicU8::new(HOOK_LAUNCH_PENDING)) }
    }
}

impl Drop for HookLaunchFence {
    fn drop(&mut self) {
        if self.state.compare_exchange(
            HOOK_LAUNCH_PENDING,
            HOOK_LAUNCH_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) == Err(HOOK_LAUNCH_ENTERED)
        {
            super::super::mark_effects_possible();
        }
    }
}

pub(super) enum HookLaunchError {
    Deadline,
    Spawn(io::Error),
    Containment(io::Error, Box<HookProcess>),
}

pub(super) fn begin_hook_launch(state: &AtomicU8, deadline: TokioInstant) -> Result<(), HookLaunchError> {
    if TokioInstant::now() >= deadline
        || state
            .compare_exchange(
                HOOK_LAUNCH_PENDING,
                HOOK_LAUNCH_ENTERED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
    {
        return Err(HookLaunchError::Deadline);
    }
    Ok(())
}
