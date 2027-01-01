//! Owns processes created during provisional startup until they are committed or cleaned up.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;

use super::process::UnifiedExecProcess;

/// Retains processes created during provisional startup until it is either
/// committed to the process store/ledger or cancelled and cleaned up.
#[derive(Clone, Default)]
pub(crate) struct PendingSpawnRegistration {
    processes: Arc<StdMutex<Vec<Arc<UnifiedExecProcess>>>>,
    owner_runtime: Option<tokio::runtime::Handle>,
    pub(super) runtime_timeout_ms: Option<std::num::NonZeroU32>,
    /// Set by the launch owner before its first native spawn. Unset means
    /// this request created no process;
    /// set says nothing about how the launch ended.
    launch_attempted: Arc<std::sync::atomic::AtomicBool>,
}

impl PendingSpawnRegistration {
    pub(super) fn with_owner_runtime(owner: tokio::runtime::Handle) -> Self {
        Self {
            processes: Arc::default(),
            owner_runtime: Some(owner),
            runtime_timeout_ms: None,
            launch_attempted: Arc::default(),
        }
    }

    pub(crate) fn mark_launch_attempted(&self) {
        self.launch_attempted
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn launch_attempted(&self) -> bool {
        self.launch_attempted
            .load(std::sync::atomic::Ordering::Acquire)
    }


    pub(crate) fn register(&self, process: Arc<UnifiedExecProcess>) {
        if let Some(owner) = self.owner_runtime.as_ref() {
            process.set_owner_runtime(owner.clone());
        }
        self.processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(process);
    }

    pub(crate) fn snapshot(&self) -> Vec<Arc<UnifiedExecProcess>> {
        self.processes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) async fn clear(&self) {
        let processes = {
            let mut registered = self
                .processes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *registered)
        };
        if processes.is_empty() {
            return;
        }
        // The final process owner can run native destructors. Keep those
        // destructors and their nested locks off the asynchronous caller.
        // The worker owns the vector even if the awaiting caller is cancelled.
        if let Err(error) = tokio::task::spawn_blocking(move || {
            drop(processes);
        })
        .await
        {
            // Registration is already committed or cleaned up. A retirement
            // worker failure must not turn a published process into a failed
            // startup result. The worker owns disposal of its captured values.
            tracing::warn!(target: super::LOG_TARGET, %error, "pending process retirement worker failed");
        }
    }
}
