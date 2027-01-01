//! Owns the ordered append receipt for a background command's End event.

use std::sync::Arc;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::cleanup::PendingProcessCleanupOwners;
use crate::session::BackgroundCommandAppendReceipt;
use crate::tools::command_execution::EndPublication;
use crate::unified_exec::MAX_UNIFIED_EXEC_PROCESSES;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::UnifiedExecProcess;
use crate::unified_exec::process_manager::cleanup::PendingProcessOwner;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::unified_exec) enum AppendFailureKind {
    Failed,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::unified_exec) enum TerminalAppendOwner {
    ExitWatcher,
    AbandonedStartup,
    ShutdownCorrection,
}

pub(in crate::unified_exec) struct BackgroundAppendPending {
    process_id: u32,
    incarnation: Uuid,
    owner: TerminalAppendOwner,
    native_termination_confirmed: Option<tokio::sync::oneshot::Sender<()>>,
    settled: CancellationToken,
}

/// Owns the exact watched terminal even after its poll/termination entry is removed.
pub(in crate::unified_exec) struct BackgroundTerminalAppend {
    owners: std::sync::Weak<PendingProcessCleanupOwners>,
    pub(super) process_id: u32,
    incarnation: Uuid,
    owner: TerminalAppendOwner,
    native_termination: tokio::sync::oneshot::Receiver<()>,
    publication: Option<watch::Sender<EndPublication>>,
    settled: CancellationToken,
}

impl BackgroundTerminalAppend {
    pub(in crate::unified_exec::process_manager) fn enroll(
        owners: &Arc<PendingProcessCleanupOwners>,
        process_id: u32,
        incarnation: Uuid,
        publication: watch::Sender<EndPublication>,
    ) -> Result<Self, UnifiedExecError> {
        let mut retained = owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if retained
            .iter()
            .filter(|owner| matches!(owner, PendingProcessOwner::BackgroundAppend(pending)
                if pending.owner == TerminalAppendOwner::ExitWatcher))
            .count()
            >= MAX_UNIFIED_EXEC_PROCESSES
        {
            // Bound even watchers whose process was removed while their
            // live send is blocked. Writer retirement only waits for append.
            return Err(UnifiedExecError::process_failed(
                "background command terminal finalizers are still pending".to_string(),
            ));
        }
        let mut append = Self::register(
            owners,
            &mut retained,
            process_id,
            incarnation,
            TerminalAppendOwner::ExitWatcher,
        );
        append.publication = Some(publication);
        Ok(append)
    }

    pub(in crate::unified_exec::process_manager) fn register(
        owners: &Arc<PendingProcessCleanupOwners>,
        retained: &mut Vec<PendingProcessOwner>,
        process_id: u32,
        incarnation: Uuid,
        owner: TerminalAppendOwner,
    ) -> Self {
        let (confirmed, native_termination) = tokio::sync::oneshot::channel();
        let settled = CancellationToken::new();
        retained.push(PendingProcessOwner::BackgroundAppend(BackgroundAppendPending {
            process_id,
            incarnation,
            owner,
            native_termination_confirmed: (owner == TerminalAppendOwner::ExitWatcher)
                .then_some(confirmed),
            settled: settled.clone(),
        }));
        Self {
            owners: Arc::downgrade(owners),
            process_id,
            incarnation,
            owner,
            native_termination,
            publication: None,
            settled,
        }
    }

    pub(in crate::unified_exec) async fn wait_for_confirmed_termination(&mut self) -> bool {
        (&mut self.native_termination).await.is_ok()
    }

    pub(in crate::unified_exec) fn record(&self, receipt: BackgroundCommandAppendReceipt) {
        let publication = EndPublication::from_append(&receipt);
        let failure = match receipt {
            BackgroundCommandAppendReceipt::Accepted | BackgroundCommandAppendReceipt::NotRequired => None,
            BackgroundCommandAppendReceipt::Failed(error) => Some((AppendFailureKind::Failed, error)),
        };
        self.record_publication(publication);
        self.settle(failure);
    }

    pub(in crate::unified_exec) fn record_unknown(&self, reason: String) {
        self.record_publication(EndPublication::Unknown);
        self.settle(Some((AppendFailureKind::Unknown, reason)));
    }

    fn record_publication(&self, publication: EndPublication) {
        if let Some(sender) = &self.publication {
            sender.send_if_modified(|status| {
                if *status != EndPublication::Pending {
                    return false;
                }
                *status = publication;
                true
            });
        }
    }

    pub(in crate::unified_exec::process_manager) fn settle(&self, failure: Option<(AppendFailureKind, String)>) {
        let Some(owners) = self.owners.upgrade() else {
            return;
        };
        let mut retained = owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.settled.is_cancelled() {
            return;
        }
        if let Some((kind, error)) = failure {
            let process_id = self.process_id;
            let incarnation = self.incarnation;
            let phase = match self.owner {
                TerminalAppendOwner::ExitWatcher => "terminal rollout append",
                TerminalAppendOwner::AbandonedStartup => "startup command rollout custody",
                TerminalAppendOwner::ShutdownCorrection => "shutdown correction append",
            };
            let outcome = match kind {
                AppendFailureKind::Failed => "failed",
                AppendFailureKind::Unknown => "is unknown",
            };
            let message = format!("process {process_id} ({incarnation}) {phase} {outcome}: {error}");
            // Keep one example per owner and failure class for the shutdown
            // result. Log each abandoned startup's exact failure separately.
            let first = !retained.iter().any(|entry| matches!(
                entry,
                PendingProcessOwner::BackgroundAppendFailure { owner, kind: previous, .. }
                    if *owner == self.owner && *previous == kind
            ));
            if first || self.owner == TerminalAppendOwner::AbandonedStartup {
                tracing::warn!(target: "codex_core::unified_exec::process_manager", %message);
            }
            if first {
                retained.push(PendingProcessOwner::BackgroundAppendFailure {
                    owner: self.owner,
                    kind,
                    message,
                });
            }
        }
        self.settled.cancel();
    }
}

impl Drop for BackgroundTerminalAppend {
    fn drop(&mut self) {
        if !self.settled.is_cancelled() {
            let reason = match self.owner {
                TerminalAppendOwner::ExitWatcher => "exit watcher ended without an append receipt",
                TerminalAppendOwner::ShutdownCorrection => "shutdown correction ended without an append receipt",
                TerminalAppendOwner::AbandonedStartup => {
                    "abandoned startup finalizer ended without an append receipt"
                }
            };
            self.record_unknown(reason.to_string());
        }
        let Some(owners) = self.owners.upgrade() else {
            return;
        };
        owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|owner| !matches!(
                owner,
                PendingProcessOwner::BackgroundAppend(pending)
                    if pending.process_id == self.process_id
                        && pending.incarnation == self.incarnation
                        && pending.owner == self.owner
                        && pending.settled.is_cancelled()
            ));
    }
}

pub(in crate::unified_exec::process_manager) fn note_background_termination(
    owners: &PendingProcessCleanupOwners,
    process_id: u32,
    process: &UnifiedExecProcess,
) {
    // A deadline may settle before promotion. Only an enrolled watcher
    // already owns a bound incarnation; do not initialize a provisional one.
    let mut retained = owners
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(confirmed) = retained.iter_mut().find_map(|owner| match owner {
        PendingProcessOwner::BackgroundAppend(pending)
            if pending.process_id == process_id
                && pending.owner == TerminalAppendOwner::ExitWatcher
                && pending.incarnation == process.incarnation() =>
        {
            pending.native_termination_confirmed.take()
        }
        _ => None,
    }) {
        let _ = confirmed.send(());
    }
}

impl UnifiedExecProcessManager {
    pub(in crate::unified_exec) fn track_shutdown_correction(
        &self, process_id: u32, incarnation: Uuid,
    ) -> BackgroundTerminalAppend {
        let owners = &self.pending_cleanup_owners;
        let mut retained = owners.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        BackgroundTerminalAppend::register(
            owners, &mut retained, process_id, incarnation, TerminalAppendOwner::ShutdownCorrection,
        )
    }

    /// Run only after admission, startup cleanup and native termination have
    /// drained. A writer retirement observer may time out independently.
    pub(crate) async fn wait_for_background_terminal_appends(&self) -> Result<(), String> {
        loop {
            let pending = {
                let retained = self.pending_cleanup_owners
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let pending = retained
                    .iter()
                    .filter_map(|owner| match owner {
                        PendingProcessOwner::BackgroundAppend(pending)
                            if !pending.settled.is_cancelled() =>
                        {
                            Some(pending.settled.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                if pending.is_empty() {
                    let failures = retained
                        .iter()
                        .filter_map(|owner| match owner {
                            PendingProcessOwner::BackgroundAppendFailure { message, .. } => {
                                Some(message.as_str())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    return if failures.is_empty() {
                        Ok(())
                    } else {
                        Err(failures.join("; "))
                    };
                }
                pending
            };
            futures::future::join_all(pending.iter().map(CancellationToken::cancelled)).await;
        }
    }
}
