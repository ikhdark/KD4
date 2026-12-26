use super::*;
use crate::unified_exec::MAX_UNIFIED_EXEC_PROCESSES;
use crate::tools::command_execution::EndPublicationReceipt;
use crate::tools::context::BoundSearch;
use crate::unified_exec::async_watcher::spawn_exit_watcher;
use crate::unified_exec::PendingSpawnRegistration;
use crate::unified_exec::ProcessStore;
use crate::unified_exec::process::UnifiedExecProcess;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use super::cleanup::PendingProcessCleanupOwners;
use super::startup_delivery::PendingStartupCompletion;
use tokio::time::Instant;

impl PendingProcessRegistration {
    pub(in crate::unified_exec) fn new(
        process_store: Arc<tokio::sync::Mutex<ProcessStore>>,
        context: &UnifiedExecContext,
        attempt_key: crate::tools::command_execution::CommandAttemptKey,
        process_id: u32,
    ) -> Self {
        Self {
            process_store,
            session: Arc::clone(&context.session),
            attempt_key,
            process_id,
            pending_spawns: PendingSpawnRegistration::with_owner_runtime(
                tokio::runtime::Handle::current(),
            ),
            cleanup_owners: Arc::clone(
                &context
                    .session
                    .services
                    .unified_exec_manager
                    .pending_cleanup_owners,
            ),
            primary_process: None,
            initial_interaction: None,
            initial_exec_command_active: None,
            pending_startup_completion: None,
            runtime: tokio::runtime::Handle::current(),
            observation_deadline: None,
            committed: false,
        }
    }

    pub(in crate::unified_exec) fn pending_spawns(&self) -> PendingSpawnRegistration {
        self.pending_spawns.clone()
    }

    pub(super) fn hold_initial_interaction(&mut self, guard: tokio::sync::OwnedMutexGuard<()>) {
        debug_assert!(self.initial_interaction.is_none());
        self.initial_interaction = Some(guard);
    }

    pub(in crate::unified_exec) fn attach_process(
        &mut self,
        process: Arc<UnifiedExecProcess>,
        ) {
        assert!(
            !self.committed,
            "cannot attach a process after registration is committed"
        );
        assert!(
            self.primary_process.is_none(),
            "cannot attach more than one primary process to a registration"
        );
        self.primary_process = Some(process);
    }

    pub(in crate::unified_exec) fn set_initial_exec_command_active(&mut self, active: Arc<AtomicBool>) {
        assert!(
            !self.committed,
            "cannot attach command activity after registration is committed"
        );
        assert!(
            self.initial_exec_command_active.is_none(),
            "cannot attach command activity more than once"
        );
        self.initial_exec_command_active = Some(active);
    }

    fn cleanup_payload(&self) -> PendingProcessCleanup {
        let mut processes = self.pending_spawns.snapshot();
        if let Some(primary_process) = self.primary_process.as_ref()
            && !processes
                .iter()
                .any(|process| Arc::ptr_eq(process, primary_process))
        {
            processes.push(Arc::clone(primary_process));
        }
        let processes = processes
            .into_iter()
            .map(|process| PendingProcessToTerminate {
                // A dead root can leave inherited output pipes open before the
                // streaming watcher takes custody. Confirmed termination also
                // releases those readers; root exit alone cannot release admission.
                requires_confirmed_termination: !process.has_exited()
                    || !process.output_is_closed(),
                process,
            })
            .collect();
        PendingProcessCleanup {
            process_store: Arc::downgrade(&self.process_store),
            session: Arc::downgrade(&self.session),
            cleanup_owners: Arc::downgrade(&self.cleanup_owners),
            reconciliation_started: Arc::new(AtomicBool::new(false)),
            attempt_key: self.attempt_key.clone(),
            process_id: self.process_id,
            processes,
            primary_process: self.primary_process.clone(),
        }
    }

    pub(super) fn retain_cleanup(&self, confirm_primary_termination: bool) -> Arc<PendingProcessCleanup> {
        let mut cleanup = self.cleanup_payload();
        if confirm_primary_termination
            && let Some(primary) = cleanup.primary_process.as_ref()
        {
            for pending in &mut cleanup.processes {
                if Arc::ptr_eq(primary, &pending.process) {
                    pending.requires_confirmed_termination = true;
                }
            }
        }
        let cleanup = Arc::new(cleanup);
        // Retain custody before scheduling; session shutdown can find this exact
        // payload even if the runtime no longer runs its original task.
        self.cleanup_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(PendingProcessOwner::Startup(Arc::clone(&cleanup)));
        cleanup
    }

    pub(super) fn register_startup_append(
        &self,
        owners: &mut Vec<PendingProcessOwner>,
        process: &UnifiedExecProcess,
    ) -> BackgroundTerminalAppend {
        // Admission already happened. Its exact debt must survive even if
        // the separate, bounded promoted-watcher population is full.
        BackgroundTerminalAppend::register(
            &self.cleanup_owners,
            owners,
            self.process_id,
            process.incarnation(),
            TerminalAppendOwner::AbandonedStartup,
        )
    }

    pub(super) async fn cleanup(&mut self) -> Result<(), String> {
        assert!(!self.committed, "cannot clean up a committed registration");
        if let Some(active) = self.initial_exec_command_active.as_ref() {
            active.store(false, Ordering::Release);
        }
        cleanup_pending_process_registration(&self.cleanup_payload()).await?;
        self.committed = true;
        self.pending_spawns.clear().await;
        Ok(())
    }

    async fn commit(&mut self) {
        assert!(
            !self.committed,
            "cannot commit a registration more than once"
        );
        assert!(
            self.primary_process.is_some(),
            "cannot commit before the primary process is attached"
        );
        self.committed = true;
        self.pending_spawns.clear().await;
    }
}

impl Drop for PendingProcessRegistration {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Some(active) = self.initial_exec_command_active.as_ref() {
            active.store(false, Ordering::Release);
        }
        let startup = self.pending_startup_completion.take();
        let cleanup = Arc::new(self.cleanup_payload());
        let abandoned = {
            // Publish both debts together, before either owner can be
            // reconciled by shutdown or schedule an asynchronous operation.
            let mut owners = self
                .cleanup_owners
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            owners.push(PendingProcessOwner::Startup(Arc::clone(&cleanup)));
            startup.map(|startup| {
                let process = cleanup
                    .primary_process
                    .as_ref()
                    .unwrap_or_else(|| unreachable!("command Begin follows attached process"));
                let append = self.register_startup_append(&mut owners, process);
                (startup, Arc::clone(process), append)
            })
        };
        if let Some((startup, process, append)) = abandoned {
            // Writer retirement waits for the append receipt, not the live
            // channels or the completion of this detached task.
            self.runtime.spawn(startup.finish_abandoned(
                Arc::clone(&self.session),
                process,
                append,
            ));
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            self.session
                .terminal_tasks
                .spawn(run_pending_process_cleanup(cleanup));
        } else {
            enqueue_pending_process_cleanup(cleanup);
        }
    }
}

impl UnifiedExecProcessManager {
    pub(crate) async fn reserve_process_id(&self) -> Result<ProcessIdReservation, UnifiedExecError> {
        let process_id = {
            let mut store = self.process_store.lock().await;
            let process_id = store.process_id_history.allocate().ok_or_else(|| {
                UnifiedExecError::process_failed(
                    "unified exec process ID space exhausted; command was not started".to_string(),
                )
            })?;
            store.reserved_process_ids.insert(process_id);
            process_id
        };
        let (transfer_sender, transfer_receiver) = tokio::sync::oneshot::channel();
        let process_store = Arc::clone(&self.process_store);
        tokio::spawn(async move {
            if transfer_receiver.await.is_err() {
                let mut store = process_store.lock().await;
                store.release_reservation(process_id);
            }
        });
        Ok(ProcessIdReservation::new(process_id, transfer_sender))
    }

    pub(crate) async fn exclude_process_ids(&self, ids: impl IntoIterator<Item = u32>) {
        let mut store = self.process_store.lock().await;
        for id in ids {
            store.process_id_history.exclude_restored(id);
        }
    }

    pub(super) async fn reserve_process_capacity(
        &self,
        reservation: &mut ProcessIdReservation,
    ) -> Result<(), UnifiedExecError> {
        if reservation.capacity_reserved {
            return Ok(());
        }
        {
            let mut store = self.process_store.lock().await;
            if store.occupied_slots() >= MAX_UNIFIED_EXEC_PROCESSES {
                return Err(UnifiedExecError::ProcessCapacity {
                    limit: MAX_UNIFIED_EXEC_PROCESSES,
                });
            }
            // Hold admission across approvals, launch, and the initial response.
            // The existing reservation owns cancellation cleanup until transfer.
            store
                .reserved_process_slots
                .insert(reservation.process_id());
            reservation.capacity_reserved = true;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn store_process(
        &self,
        process: Arc<UnifiedExecProcess>,
        context: &UnifiedExecContext,
        command: &[String],
        search_scope: Option<Arc<BoundSearch>>,
        hook_command: String,
        hook_cwd: Option<PathUri>,
        cwd: PathUri,
        started_at: Instant,
        process_id: u32,
        process_id_reservation: &mut ProcessIdReservation,
        tty: bool,
        attempt_key: crate::tools::command_execution::CommandAttemptKey,
        managed_build_wait_key: Option<super::super::ManagedBuildWaitKey>,
        raw_output_artifact: crate::tools::command_output_artifact::RawOutputArtifact,
        initial_exec_command_active: Arc<AtomicBool>,
        registration: &mut PendingProcessRegistration,
        classified_search: bool,
        validation_launch: bool,
        validation_started_at: Option<Instant>,
        validation_owner: &mut crate::validation_task::ExecValidationOwner,
    ) -> Result<(), UnifiedExecError> {
        let command_execution_id = context
            .session
            .services
            .command_execution
            .allocate_execution_id();
        let tool_dispatch_timing = active_tool_dispatch_timing();
        let parent_tool_execution_id = tool_dispatch_timing
            .as_ref()
            .map(|timing| timing.execution_id().clone())
            .unwrap_or_default();
        let entry = ProcessEntry {
            search_scope,
            process: Arc::clone(&process),
            command_execution_id,
            parent_tool_execution_id: parent_tool_execution_id.clone(),
            call_id: context.call_id.clone(),
            parent_call_id: match &context.source {
                crate::tools::context::ToolCallSource::Direct => None,
                crate::tools::context::ToolCallSource::CodeMode { parent_call_id, .. } => parent_call_id.clone(),
            },
            launch_turn_id: context.turn.sub_id.clone(),
            process_id,
            cwd: cwd.clone(),
            initial_exec_command_active,
            search_exit_one_is_no_match: classified_search,
            hook_command,
            hook_cwd,
            tty,
            validation_launch,
            managed_build_wait: managed_build_wait_key.map(|key| (key, false)),
            session: Arc::downgrade(&context.session),
            last_used: started_at,
        };
        {
            let store = self.process_store.lock().await;
            // Bind the exact output/replay identity before ledger promotion, but
            // keep the reservation provisional until the watcher can own its End.
            process.bind_managed_incarnation(store.process_id_history.incarnation(process_id));
        }

        let (publish_end, end_publication) = EndPublicationReceipt::pending();
        if let Err(error) = context
            .session
            .services
            .command_execution
            .track_running_process_with_execution_id(
                command_execution_id,
                parent_tool_execution_id.clone(),
                process_id,
                attempt_key,
                raw_output_artifact.clone(),
                process.session_capabilities(tty).incarnation,
                entry.search_scope.clone(),
                end_publication,
            )
            .await
        {
            // The accepted Begin and provisional process belong to the tracked
            // startup owner when ledger promotion cannot finish.
            return Err(UnifiedExecError::process_failed(error));
        }

        {
            let mut store = self.process_store.lock().await;
            let append = BackgroundTerminalAppend::enroll(
                &self.pending_cleanup_owners,
                process_id,
                process.incarnation(),
                publish_end,
            )?;
            // There is no await between enrolling the exact End and making the
            // live entry visible to pollers, pruning, or any cleanup route.
            registration.pending_startup_completion = None;
            spawn_exit_watcher(
                Arc::clone(&process),
                Arc::clone(&context.session),
                Arc::clone(&context.turn),
                context.call_id.clone(),
                command.to_vec(),
                cwd,
                process_id,
                command_execution_id,
                parent_tool_execution_id,
                started_at,
                context.source.clone(),
                context.tracker.clone(),
                tool_dispatch_timing,
                tty,
                classified_search,
                validation_started_at,
                validation_owner.transfer_to_watcher(),
                append,
            );
            let reserved = store.reserved_process_slots.remove(&process_id);
            debug_assert!(reserved, "process capacity must be reserved before launch");
            store.processes.insert(process_id, entry);
            process_id_reservation.transfer_to_store();
        }
        registration.commit().await;
        Ok(())
    }
}

pub(super) struct InitialExecCommandGuard {
    pub(super) active: Arc<AtomicBool>,
}

impl Drop for InitialExecCommandGuard {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

pub(in crate::unified_exec) struct PendingProcessRegistration {
    process_store: Arc<tokio::sync::Mutex<ProcessStore>>,
    session: Arc<crate::session::session::Session>,
    attempt_key: crate::tools::command_execution::CommandAttemptKey,
    process_id: u32,
    pending_spawns: PendingSpawnRegistration,
    pub(super) cleanup_owners: Arc<PendingProcessCleanupOwners>,
    pub(super) primary_process: Option<Arc<UnifiedExecProcess>>,
    initial_interaction: Option<tokio::sync::OwnedMutexGuard<()>>,
    initial_exec_command_active: Option<Arc<AtomicBool>>,
    pub(super) pending_startup_completion: Option<PendingStartupCompletion>,
    runtime: tokio::runtime::Handle,
    pub(super) observation_deadline: Option<Instant>,
    pub(super) committed: bool,
}
