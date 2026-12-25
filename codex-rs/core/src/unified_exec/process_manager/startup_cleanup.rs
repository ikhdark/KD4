//! Owns retrying termination of processes whose startup was abandoned.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::time::Duration;
use tokio::time::Instant;

use crate::unified_exec::ProcessStore;
use crate::unified_exec::process::UnifiedExecProcess;
use super::cleanup::PendingProcessCleanupOwners;
use crate::unified_exec::process_manager::cleanup::PendingProcessOwner;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::FuturesUnordered;

#[derive(Clone)]
pub(in crate::unified_exec) struct PendingProcessCleanup {
    pub(super) process_store: std::sync::Weak<tokio::sync::Mutex<ProcessStore>>,
    pub(super) session: std::sync::Weak<crate::session::session::Session>,
    pub(super) cleanup_owners: std::sync::Weak<PendingProcessCleanupOwners>,
    pub(super) reconciliation_started: Arc<AtomicBool>,
    pub(super) attempt_key: crate::tools::command_execution::CommandAttemptKey,
    pub(super) process_id: u32,
    pub(super) processes: Vec<PendingProcessToTerminate>,
    pub(super) primary_process: Option<Arc<UnifiedExecProcess>>,
}

#[derive(Clone)]
pub(super) struct PendingProcessToTerminate {
    pub(super) process: Arc<UnifiedExecProcess>,
    pub(super) requires_confirmed_termination: bool,
}

fn pending_process_cleanup_sender()
-> Option<tokio::sync::mpsc::UnboundedSender<Arc<PendingProcessCleanup>>> {
    static SENDER: std::sync::Mutex<
        Option<tokio::sync::mpsc::UnboundedSender<Arc<PendingProcessCleanup>>>,
    > = std::sync::Mutex::new(None);
    let mut cached = SENDER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(sender) = cached.as_ref().filter(|sender| !sender.is_closed()) {
        return Some(sender.clone());
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(target: "codex_core::unified_exec::process_manager", %error, "failed to build unified exec cleanup runtime");
            return None;
        }
    };
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<Arc<PendingProcessCleanup>>();
    match std::thread::Builder::new()
        .name("codex-unified-exec-cleanup".to_string())
        .spawn(move || runtime.block_on(drain_pending_process_cleanups(receiver)))
    {
        Ok(_handle) => {
            *cached = Some(sender.clone());
            Some(sender)
        }
        Err(error) => {
            tracing::error!(target: "codex_core::unified_exec::process_manager", %error, "failed to spawn unified exec cleanup worker");
            None
        }
    }
}

pub(in crate::unified_exec::process_manager) fn enqueue_pending_process_cleanup(cleanup: Arc<PendingProcessCleanup>) {
    // A failed bootstrap must retain the work, not just allow the next caller
    // to retry creating a worker. Only this lock drains the retry backlog.
    static BACKLOG: std::sync::Mutex<Vec<Arc<PendingProcessCleanup>>> =
        std::sync::Mutex::new(Vec::new());
    let mut backlog = BACKLOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    backlog.push(cleanup);
    if let Some(sender) = pending_process_cleanup_sender() {
        while let Some(cleanup) = backlog.pop() {
            if let Err(error) = sender.send(cleanup) {
                backlog.push(error.0);
                break;
            }
        }
    }
}

async fn drain_pending_process_cleanups(
    mut receiver: tokio::sync::mpsc::UnboundedReceiver<Arc<PendingProcessCleanup>>,
) {
    const MAX_ACTIVE_ATTEMPTS: usize = 8;
    let mut attempts = FuturesUnordered::new();
    let mut retries = FuturesUnordered::new();
    let mut closed = false;
    loop {
        let can_admit = attempts.len() < MAX_ACTIVE_ATTEMPTS;
        tokio::select! {
            cleanup = receiver.recv(), if !closed && can_admit => match cleanup {
                Some(cleanup) => {
                    if let Some(claim) = PendingCleanupClaim::acquire(cleanup) {
                        attempts.push(claim.attempt());
                    }
                }
                None => closed = true,
            },
            Some(claim) = retries.next(), if can_admit && !retries.is_empty() => {
                let claim: PendingCleanupClaim = claim;
                attempts.push(claim.attempt());
            }
            Some(retry) = attempts.next(), if !attempts.is_empty() => {
                if let Some((claim, retry_at)) = retry {
                    // Delayed retries keep custody but do not occupy an active
                    // slot. Unrelated startup cleanups can run in the meantime.
                    retries.push(claim.after(retry_at));
                }
            }
            else => break,
        }
    }
}

struct PendingCleanupClaim {
    cleanup: Arc<PendingProcessCleanup>,
    backoff: Duration,
    settled: bool,
}

impl PendingCleanupClaim {
    fn acquire(cleanup: Arc<PendingProcessCleanup>) -> Option<Self> {
        // Shutdown and the original runner can discover the same retained
        // payload. A settled claim stays closed to stale scheduled work.
        if cleanup.reconciliation_started.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self {
            cleanup,
            backoff: Duration::from_millis(100),
            settled: false,
        })
    }

    async fn attempt(mut self) -> Option<(Self, Instant)> {
        let result = std::panic::AssertUnwindSafe(cleanup_pending_process_registration(&self.cleanup))
            .catch_unwind()
            .await;
        let error = match result {
            Ok(Ok(())) => {
                if let Some(owners) = self.cleanup.cleanup_owners.upgrade() {
                    owners
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retain(|owner| !matches!(
                            owner,
                            PendingProcessOwner::Startup(pending) if Arc::ptr_eq(pending, &self.cleanup)
                        ));
                }
                self.settled = true;
                return None;
            }
            Ok(Err(error)) => error,
            Err(_) => "process cleanup attempt panicked".into(),
        };
        tracing::error!(target: "codex_core::unified_exec::process_manager", %error, process_id = self.cleanup.process_id,
            retry_after_ms = self.backoff.as_millis(),
            "retaining cancelled unified exec startup for cleanup reconciliation");
        let retry_at = Instant::now() + self.backoff;
        self.backoff = self.backoff.saturating_mul(2).min(Duration::from_secs(5));
        Some((self, retry_at))
    }

    async fn after(self, retry_at: Instant) -> Self {
        tokio::time::sleep_until(retry_at).await;
        self
    }
}

impl Drop for PendingCleanupClaim {
    fn drop(&mut self) {
        if !self.settled {
            self.cleanup.reconciliation_started.store(false, Ordering::Release);
        }
    }
}

pub(in crate::unified_exec::process_manager) async fn run_pending_process_cleanup(cleanup: Arc<PendingProcessCleanup>) {
    if let Some(mut claim) = PendingCleanupClaim::acquire(cleanup) {
        while let Some((retry, retry_at)) = claim.attempt().await {
            claim = retry.after(retry_at).await;
        }
    }
}

pub(in crate::unified_exec::process_manager) async fn cleanup_pending_process_registration(
    cleanup: &PendingProcessCleanup,
) -> Result<(), String> {
    let results = futures::future::join_all(
        cleanup
            .processes
            .iter()
            .filter(|pending| pending.requires_confirmed_termination)
            .map(|pending| pending.process.terminate_confirmed()),
    )
    .await;
    if let Some(error) = results.into_iter().find_map(Result::err) {
        return Err(format!("process termination was not confirmed: {error}"));
    }

    let (removed_entry, process_id_conflict) = if let Some(store) = cleanup.process_store.upgrade()
    {
        let mut store = store.lock().await;
        match (
            store.processes.get(&cleanup.process_id),
            cleanup.primary_process.as_ref(),
        ) {
            (Some(entry), Some(primary_process))
                if Arc::ptr_eq(&entry.process, primary_process) =>
            {
                (store.remove(cleanup.process_id), false)
            }
            (Some(_), _) => (None, true),
            (None, _) => {
                // Startup custody, rather than the caller future, owns this
                // reservation until every spawned process is confirmed gone.
                store.release_reservation(cleanup.process_id);
                (None, false)
            }
        }
    } else {
        (None, false)
    };
    let session = cleanup.session.upgrade();
    drop(removed_entry);

    let Some(session) = session else {
        return Ok(());
    };
    let running = session
        .services
        .command_execution
        .running_process(cleanup.process_id)
        .await;
    if !process_id_conflict
        && let Some(running) = running.as_ref()
        && running.key == cleanup.attempt_key
    {
        let exit_code = cleanup
            .primary_process
            .as_ref()
            .and_then(|process| process.exit_code());
        session
            .services
            .command_execution
            .finish_running_process_with_execution_id(
                cleanup.process_id,
                running.execution_id,
                &running.parent_tool_execution_id,
                exit_code,
            )
            .await;
    }
    Ok(())
}
