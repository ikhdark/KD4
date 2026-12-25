//! Owns discarding a live thread whose session failed to start.

use tracing::warn;

use super::LiveThread;

const DISCARD_FAILED: &str = "failed to discard thread persistence for failed session init";

/// Owns a live thread while session initialization is still fallible.
///
/// If initialization returns early after persistence has been opened, dropping this guard schedules
/// best-effort cleanup on the current Tokio runtime to discard
/// the live writer without forcing lazy in-memory state to become durable. Call [`commit`] once the
/// session owns the live thread for normal operation.
pub struct LiveThreadInitGuard {
    live_thread: Option<LiveThread>,
}

impl LiveThreadInitGuard {
    pub fn new(live_thread: LiveThread) -> Self {
        Self {
            live_thread: Some(live_thread),
        }
    }

    pub fn thread(&self) -> &LiveThread {
        self.live_thread
            .as_ref()
            .unwrap_or_else(|| unreachable!("initialization guard no longer owns a live thread"))
    }

    pub fn commit(&mut self) {
        self.live_thread = None;
    }

    pub async fn discard(&mut self) {
        let Some(live_thread) = self.live_thread.as_ref() else {
            return;
        };
        if let Err(err) = live_thread.discard().await {
            warn!(target: super::LOG_TARGET, "{DISCARD_FAILED}: {err}");
        }
        self.commit();
    }
}

impl Drop for LiveThreadInitGuard {
    fn drop(&mut self) {
        let Some(live_thread) = self.live_thread.take() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!(target: super::LOG_TARGET, "failed to discard thread persistence for failed session init: no Tokio runtime");
            return;
        };
        handle.spawn(async move {
            if let Err(err) = live_thread.discard().await {
                warn!(target: super::LOG_TARGET, "{DISCARD_FAILED}: {err}");
            }
        });
    }
}
