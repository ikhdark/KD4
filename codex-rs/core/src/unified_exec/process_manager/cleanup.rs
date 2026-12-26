//! Terminating retained processes on shutdown, abort or request.

use crate::unified_exec::ProcessEntry;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::UnifiedExecProcess;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use super::AppendFailureKind;
use super::BackgroundAppendPending;
use super::PendingProcessCleanup;
use super::TerminalAppendOwner;
use uuid::Uuid;
use crate::unified_exec::process_manager::startup_cleanup::enqueue_pending_process_cleanup;
use crate::unified_exec::process_manager::startup_cleanup::run_pending_process_cleanup;
use crate::unified_exec::process_manager::terminal_append::note_background_termination;

pub(crate) const UNPUBLISHED_ACCOUNTING_FAILED: &str =
    "unpublished process accounting owner failed";

impl ProcessEntry {
    async fn finish_cleanup_accounting(&self) {
        if let Some(session) = self.session.upgrade() {
            session
                .services
                .command_execution
                .finish_running_process_with_execution_id(
                    self.process_id,
                    self.command_execution_id,
                    &self.parent_tool_execution_id,
                    self.process.exit_code(),
                )
                .await;
        }
    }
}

/// A confirmed termination also releases the exit watcher that waits for it.
/// The caller chooses how to confirm.
pub(super) async fn settle_termination(
    owners: &PendingProcessCleanupOwners,
    process_id: u32,
    process: &UnifiedExecProcess,
    confirmation: impl Future<Output = Result<(), UnifiedExecError>>,
) -> Result<(), UnifiedExecError> {
    confirmation.await?;
    note_background_termination(owners, process_id, process);
    Ok(())
}

impl UnifiedExecProcessManager {
    pub(crate) async fn terminate_all_processes(&self) -> Result<(), String> {
        let processes: Vec<(u32, Arc<UnifiedExecProcess>)> = {
            let processes = self.process_store.lock().await;
            // In-flight admissions retain their reservations until their own
            // cancellation/transfer boundary; termination only owns stored entries.
            processes
                .processes
                .iter()
                .map(|(process_id, entry)| {
                    entry.process.request_cleanup();
                    (*process_id, Arc::clone(&entry.process))
                })
                .collect()
        };

        let termination_results = futures::future::join_all(processes.into_iter().map(
            |(process_id, process)| async move {
                let result = self.terminate_stored_process(process_id, &process).await;
                (process_id, process, result)
            },
        ))
        .await;

        let mut failures = Vec::new();
        for (process_id, process, result) in termination_results {
            if let Err(err) = result {
                failures.push(format!("process {process_id} termination is unconfirmed: {err}"));
                tracing::warn!(target: "codex_core::unified_exec::process_manager",
                    process_id,
                    %err,
                    "retaining unified exec process after unconfirmed shutdown termination"
                );
                continue;
            }
            let entry = {
                let mut store = self.process_store.lock().await;
                let is_same_process = store
                    .processes
                    .get(&process_id)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.process, &process));
                is_same_process.then(|| store.remove(process_id)).flatten()
            };
            drop(entry);
        }
        let pending = self
            .pending_cleanup_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|owner| match owner {
                PendingProcessOwner::Startup(cleanup) => Some(Arc::clone(cleanup)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if !pending.is_empty() {
            failures.push("cancelled startup cleanup remains owned and pending".to_string());
        }
        for cleanup in pending {
            // Reconciliation retries until confirmation. Shutdown observes its
            // existing owner; it must not join that unbounded recovery loop.
            if !cleanup.reconciliation_started.load(Ordering::Acquire) {
                if let Some(session) = cleanup.session.upgrade() {
                    session.terminal_tasks.spawn(run_pending_process_cleanup(cleanup));
                } else {
                    enqueue_pending_process_cleanup(cleanup);
                }
            }
        }
        if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) }
    }

    async fn terminate_stored_process(
        &self,
        process_id: u32,
        process: &UnifiedExecProcess,
    ) -> Result<(), UnifiedExecError> {
        settle_termination(
            &self.pending_cleanup_owners, process_id, process, process.confirm_cleanup(),
        )
        .await
    }

    /// Terminates retained processes whose originating tool calls never published a durable
    /// result. This is the abort-only ownership path: a retained process whose `exec_command`
    /// result was already persisted is deliberately not selected and remains background-owned.
    ///
    /// All selected processes must confirm termination before any owner record is removed. A
    /// failed confirmation therefore leaves the complete ownership set available for a later
    /// retry and prevents the caller from publishing a terminal receipt prematurely.
    pub(crate) async fn terminate_unpublished_processes_for_call_ids(
        &self,
        call_ids: &[String],
    ) -> Result<usize, String> {
        match self.begin_unpublished_process_retirement(call_ids).await? {
            Some((_, accounting)) => accounting
                .await
                .map_err(|error| format!("{UNPUBLISHED_ACCOUNTING_FAILED}: {error}")),
            None => Ok(0),
        }
    }

    /// The caller may bound native confirmation and the accounting observation
    /// independently. Once all targets confirm, dropping the returned handle
    /// detaches observation, not the owner of exact command accounting.
    pub(crate) async fn begin_unpublished_process_retirement(
        &self,
        call_ids: &[String],
    ) -> Result<Option<(usize, tokio::task::JoinHandle<usize>)>, String> {
        if call_ids.is_empty() {
            return Ok(None);
        }

        let (mut targets, terminal_tasks) = {
            let store = self.process_store.lock().await;
            let mut terminal_tasks = None;
            let targets = store
                .processes
                .iter()
                .filter(|(_, entry)| call_ids.iter().any(|call_id| call_id == &entry.call_id))
                .map(|(process_id, entry)| {
                    if terminal_tasks.is_none() {
                        terminal_tasks = entry
                            .session
                            .upgrade()
                            .map(|session| session.terminal_tasks.clone());
                    }
                    entry.process.request_cleanup();
                    (
                        *process_id,
                        entry.call_id.clone(),
                        Arc::clone(&entry.process),
                    )
                })
                .collect::<Vec<_>>();
            (targets, terminal_tasks)
        };
        if targets.is_empty() {
            return Ok(None);
        }
        targets.sort_by_key(|(process_id, _, _)| *process_id);

        let results = futures::future::join_all(targets.iter().map(
            |(process_id, call_id, process)| async move {
                self.terminate_stored_process(*process_id, process).await.map_err(|error| format!(
                    "process {process_id} for unpublished call {call_id} did not confirm termination: {error}"
                ))
            },
        )).await;
        if let Some(error) = results.into_iter().find_map(Result::err) {
            return Err(error);
        }

        // Transfer custody before the next await (including store reacquisition).
        let confirmed = targets.len();
        let process_store = Arc::clone(&self.process_store);
        let finish_accounting = async move {
            let entries = {
                let store = process_store.lock().await;
                targets
                    .iter()
                    .filter_map(|(process_id, call_id, process)| {
                        store
                            .processes
                            .get(process_id)
                            .filter(|entry| {
                                entry.call_id == *call_id && Arc::ptr_eq(&entry.process, process)
                            })
                            .cloned()
                    })
                    .collect::<Vec<_>>()
            };

            // Do not release the process ID or hide the entry from another
            // abort drain before the exact command's ledger has been settled.
            for entry in &entries {
                entry.finish_cleanup_accounting().await;
            }

            let removed_entries = {
                let mut store = process_store.lock().await;
                entries
                    .iter()
                    .filter_map(|entry| {
                        let is_same_owner =
                            store.processes.get(&entry.process_id).is_some_and(|current| {
                                current.call_id == entry.call_id
                                    && Arc::ptr_eq(&current.process, &entry.process)
                            });
                        is_same_owner
                            .then(|| store.remove(entry.process_id))
                            .flatten()
                    })
                    .collect::<Vec<_>>()
            };
            for entry in &removed_entries {
                entry
                    .initial_exec_command_active
                    .store(false, Ordering::Release);
            }
            removed_entries.len()
        };
        let accounting = match terminal_tasks {
            Some(tasks) => tasks.spawn(finish_accounting),
            None => tokio::spawn(finish_accounting),
        };
        Ok(Some((confirmed, accounting)))
    }

    pub(crate) async fn terminate_process(&self, process_id: u32) -> bool {
        self.terminate_process_inner(process_id, None).await.is_ok()
    }

    /// Keep the output consumer alive so write_stdin can deliver the final bytes
    /// and retire the process through its ordinary completion path.
    pub(crate) async fn terminate_process_for_poll(
        &self,
        process_id: u32,
        incarnation: Uuid,
    ) -> Result<(), ProcessTerminationError> {
        self.terminate_process_inner(process_id, Some(incarnation)).await
    }

    async fn terminate_process_inner(
        &self,
        process_id: u32,
        poll_incarnation: Option<Uuid>,
    ) -> Result<(), ProcessTerminationError> {
        let process = {
            let store = self.process_store.lock().await;
            let Some(entry) = store.processes.get(&process_id) else {
                return Err(ProcessTerminationError::Unavailable);
            };
            if let Some(incarnation) = poll_incarnation {
                if entry.process.incarnation() != incarnation {
                    return Err(ProcessTerminationError::Unavailable);
                }
                if entry.validation_launch {
                    entry.process.request_validation_cancellation();
                } else {
                    entry.process.request_cancellation();
                }
            } else {
                entry.process.request_cleanup();
            }
            Arc::clone(&entry.process)
        };

        // Root exit does not imply output custody has finished. The same
        // termination owner also aborts remaining readers/finalization.
        self.terminate_stored_process(process_id, &process)
            .await
            .map_err(|error| ProcessTerminationError::Unconfirmed(error.to_string()))?;
        if poll_incarnation.is_some() {
            return Ok(());
        }

        let entry = {
            let store = self.process_store.lock().await;
            let Some(entry) = store.processes.get(&process_id) else {
                return Ok(());
            };
            if !Arc::ptr_eq(&entry.process, &process) {
                return Ok(());
            }
            if entry.initial_exec_command_active.load(Ordering::Acquire) {
                return Ok(());
            }
            entry.clone()
        };

        // As in the retirement above, an abort must find the process until its
        // command is settled.
        entry.finish_cleanup_accounting().await;
        let removed = {
            let mut store = self.process_store.lock().await;
            store
                .processes
                .get(&process_id)
                .is_some_and(|current| Arc::ptr_eq(&current.process, &process))
                .then(|| store.remove(process_id))
                .flatten()
        };
        drop(removed);
        Ok(())
    }
}

pub(crate) enum ProcessTerminationError {
    Unavailable,
    Unconfirmed(String),
}

pub(in crate::unified_exec) type PendingProcessCleanupOwners = std::sync::Mutex<Vec<PendingProcessOwner>>;

pub(in crate::unified_exec) enum PendingProcessOwner {
    Startup(Arc<PendingProcessCleanup>),
    BackgroundAppend(BackgroundAppendPending),
    BackgroundAppendFailure {
        owner: TerminalAppendOwner,
        kind: AppendFailureKind,
        message: String,
    },
}
