//! Owns the signal that tells a handler its workspace baseline is captured.

use tokio_util::sync::CancellationToken;

tokio::task_local! {
    pub(super) static WORKSPACE_BASELINE_READY: CancellationToken;
}

pub(crate) async fn wait_for_workspace_baseline() {
    if let Ok(ready) = WORKSPACE_BASELINE_READY.try_with(Clone::clone) {
        ready.cancelled().await;
    }
}
