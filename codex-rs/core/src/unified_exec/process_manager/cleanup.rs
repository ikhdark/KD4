use crate::session::BackgroundCommandAppendReceipt;
use crate::unified_exec::MAX_UNIFIED_EXEC_PROCESSES;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::process::UnifiedExecProcess;
use futures::FutureExt;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use super::BackgroundAppendPending;
use super::BackgroundTerminalAppend;
use super::PendingProcessCleanup;
use super::PendingProcessCleanupOwners;
use super::PendingProcessOwner;
use super::TerminalAppendOwner;
use tokio::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

impl BackgroundTerminalAppend {
    pub(super) fn enroll(
        owners: &Arc<PendingProcessCleanupOwners>,
        process_id: u32,
        incarnation: Uuid,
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
        Ok(Self::register(
            owners,
            &mut retained,
            process_id,
            incarnation,
            TerminalAppendOwner::ExitWatcher,
        ))
    }

    pub(super) fn register(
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
            settled,
        }
    }

    pub(in crate::unified_exec) async fn wait_for_confirmed_termination(&mut self) -> bool {
        (&mut self.native_termination).await.is_ok()
    }

    pub(in crate::unified_exec) fn record(&self, receipt: BackgroundCommandAppendReceipt) {
        let failure = match receipt {
            BackgroundCommandAppendReceipt::Accepted | BackgroundCommandAppendReceipt::NotRequired => None,
            BackgroundCommandAppendReceipt::Failed(error) => Some((true, error)),
        };
        self.settle(failure);
    }

    pub(in crate::unified_exec) fn record_unknown(&self, reason: String) {
        self.settle(Some((false, reason)));
    }

    pub(super) fn settle(&self, failure: Option<(bool, String)>) {
        let Some(owners) = self.owners.upgrade() else {
            return;
        };
        let mut retained = owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.settled.is_cancelled() {
            return;
        }
        if let Some((was_observed, error)) = failure {
            let process_id = self.process_id;
            let incarnation = self.incarnation;
            let phase = match self.owner {
                TerminalAppendOwner::ExitWatcher => "terminal rollout append",
                TerminalAppendOwner::AbandonedStartup => "startup command rollout custody",
                TerminalAppendOwner::ShutdownCorrection => "shutdown correction append",
            };
            let outcome = if was_observed { "failed" } else { "is unknown" };
            let message = format!("process {process_id} ({incarnation}) {phase} {outcome}: {error}");
            // Keep one example per owner and failure class for the shutdown
            // result. Log each abandoned startup's exact failure separately.
            let first = !retained.iter().any(|entry| matches!(
                entry,
                PendingProcessOwner::BackgroundAppendFailure { owner, was_observed: previous, .. }
                    if *owner == self.owner && *previous == was_observed
            ));
            if first || self.owner == TerminalAppendOwner::AbandonedStartup {
                tracing::warn!(target: "codex_core::unified_exec::process_manager", %message);
            }
            if first {
                retained.push(PendingProcessOwner::BackgroundAppendFailure {
                    owner: self.owner,
                    was_observed,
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

pub(super) fn note_background_termination(
    owners: &PendingProcessCleanupOwners,
    process_id: u32,
    process: &UnifiedExecProcess,
) {
    let incarnation = process.incarnation();
    let mut retained = owners
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(confirmed) = retained.iter_mut().find_map(|owner| match owner {
        PendingProcessOwner::BackgroundAppend(pending)
            if pending.process_id == process_id
                && pending.incarnation == incarnation
                && pending.owner == TerminalAppendOwner::ExitWatcher =>
        {
            pending.native_termination_confirmed.take()
        }
        _ => None,
    }) {
        let _ = confirmed.send(());
    }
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

pub(super) fn enqueue_pending_process_cleanup(cleanup: Arc<PendingProcessCleanup>) {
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

pub(super) async fn run_pending_process_cleanup(cleanup: Arc<PendingProcessCleanup>) {
    if let Some(mut claim) = PendingCleanupClaim::acquire(cleanup) {
        while let Some((retry, retry_at)) = claim.attempt().await {
            claim = retry.after(retry_at).await;
        }
    }
}

pub(super) async fn cleanup_pending_process_registration(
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
        process.confirm_cleanup().await?;
        note_background_termination(&self.pending_cleanup_owners, process_id, process);
        Ok(())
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
                .map_err(|error| format!("unpublished process accounting owner failed: {error}")),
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
                if let Some(session) = entry.session.upgrade() {
                    session
                        .services
                        .command_execution
                        .finish_running_process_with_execution_id(
                            entry.process_id,
                            entry.command_execution_id,
                            &entry.parent_tool_execution_id,
                            entry.process.exit_code(),
                        )
                        .await;
                }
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
        self.terminate_process_inner(process_id, None).await
    }

    /// Keep the output consumer alive so write_stdin can deliver the final bytes
    /// and retire the process through its ordinary completion path.
    pub(crate) async fn terminate_process_for_poll(&self, process_id: u32, incarnation: Uuid) -> bool {
        self.terminate_process_inner(process_id, Some(incarnation)).await
    }

    async fn terminate_process_inner(&self, process_id: u32, poll_incarnation: Option<Uuid>) -> bool {
        let process = {
            let store = self.process_store.lock().await;
            let Some(entry) = store.processes.get(&process_id) else {
                return false;
            };
            if let Some(incarnation) = poll_incarnation {
                if entry.process.incarnation() != incarnation {
                    return false;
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
        if self.terminate_stored_process(process_id, &process).await.is_err() {
            return false;
        }
        if poll_incarnation.is_some() {
            return true;
        }

        let entry = {
            let mut store = self.process_store.lock().await;
            let Some(entry) = store.processes.get(&process_id) else {
                return true;
            };
            if !Arc::ptr_eq(&entry.process, &process) {
                return true;
            }
            if entry.initial_exec_command_active.load(Ordering::Acquire) {
                return true;
            }
            let Some(entry) = store.remove(process_id) else {
                return false;
            };
            entry
        };

        if let Some(session) = entry.session.upgrade() {
            session
                .services
                .command_execution
                .finish_running_process_with_execution_id(
                    entry.process_id,
                    entry.command_execution_id,
                    &entry.parent_tool_execution_id,
                    entry.process.exit_code(),
                )
                .await;
        }
        true
    }
}
