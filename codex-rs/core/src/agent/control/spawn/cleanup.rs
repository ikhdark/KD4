//! Owns rolling back a created child until its launch is handed over.

use std::sync::Arc;

use codex_protocol::ThreadId;
use codex_protocol::error::Result as CodexResult;
use tracing::warn;

use crate::session::PendingDelegation;
use super::TypedSpawnFailure;
use super::super::*;
use super::super::AgentControl;

// Before publication, capacity belongs to the created child even when its caller
// is cancelled. Foreground rollback and loop termination can finish before the
// accepted session owners drain.
pub(super) struct PendingSpawnCapacity {
    pub(super) reservation: Option<crate::agent::registry::SpawnReservation>,
    pub(super) residency_slot: Option<super::super::residency::V2ResidencySlot>,
}

// Bound process-wide custody, including admitted spawns that have not yet
// exposed a child, queued rollback, and cleanup still waiting for retirement.
const MAX_ADMITTED_SPAWN_CLEANUPS: usize = 64;
const CLEANUP_CAPACITY_ADVICE: &str = "wait for an existing cleanup to retire";

static SPAWN_CLEANUP_ADMISSION: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_ADMITTED_SPAWN_CLEANUPS);

static SPAWN_CLEANUP_ROLLBACKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);

static SPAWN_CLEANUP_RUNTIME: std::sync::Mutex<Option<tokio::runtime::Handle>> =
    std::sync::Mutex::new(None);

pub(super) struct PendingSpawnCleanupAdmission {
    runtime: tokio::runtime::Handle,
    permit: tokio::sync::SemaphorePermit<'static>,
}

impl PendingSpawnCleanupAdmission {
    pub(super) fn try_reserve() -> CodexResult<Self> {
        let permit = SPAWN_CLEANUP_ADMISSION.try_acquire().map_err(|_| {
            CodexErr::InvalidRequest(format!(
                "agent cleanup capacity is full ({MAX_ADMITTED_SPAWN_CLEANUPS} admitted); {CLEANUP_CAPACITY_ADVICE}"
            ))
        })?;
        let mut runtime = SPAWN_CLEANUP_RUNTIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = match runtime.as_ref() {
            Some(handle) => handle.clone(),
            None => {
                let handle = start_pending_spawn_cleanup_runtime()?;
                *runtime = Some(handle.clone());
                handle
            }
        };
        Ok(Self { runtime, permit })
    }
}

fn start_pending_spawn_cleanup_runtime() -> CodexResult<tokio::runtime::Handle> {
    let (ready_sender, ready_receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("codex-spawn-cleanup".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready_sender.send(Err(error));
                    return;
                }
            };
            if ready_sender.send(Ok(runtime.handle().clone())).is_ok() {
                // Process-owned, not tied to the runtime that admitted the child.
                // Keep driving drains and closing-guard tasks even when idle.
                runtime.block_on(std::future::pending::<()>());
            }
        })
        .map_err(|error| CodexErr::Fatal(format!("failed to start agent spawn cleanup: {error}")))?;
    ready_receiver
        .recv()
        .map_err(|error| CodexErr::Fatal(format!("spawn cleanup startup was interrupted: {error}")))?
        .map_err(|error| CodexErr::Fatal(format!("failed to create spawn cleanup runtime: {error}")))
}

pub(super) struct PendingSpawnCleanup {
    control: AgentControl,
    child_thread: Arc<crate::CodexThread>,
    child_thread_id: ThreadId,
    admission: Option<PendingSpawnCleanupAdmission>,
    pub(super) capacity: PendingSpawnCapacity,
    pub(super) pre_submission: Option<PendingDelegation>,
}

struct PendingSpawnCleanupJob {
    control: AgentControl,
    child_thread: Arc<crate::CodexThread>,
    child_thread_id: ThreadId,
    runtime: tokio::runtime::Handle,
    rollback_pending: bool,
    release_logical_identity: bool,
    pre_submission: Option<PendingDelegation>,
    _capacity: PendingSpawnCapacity,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

pub(super) enum PendingSpawnCleanupAction {
    Rollback {
        error: Box<CodexErr>,
        result: Option<tokio::sync::oneshot::Sender<TypedSpawnFailure>>,
    },
    ConfirmDetach,
}

// The process-owned runtime carries the admitted charge through positive
// retirement. Even an unwound observer hands the exact job back to that owner.
struct PendingSpawnCleanupCustody(Option<PendingSpawnCleanupJob>);

impl Drop for PendingSpawnCleanupCustody {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            let runtime = job.runtime.clone();
            let action = if job.rollback_pending {
                PendingSpawnCleanupAction::Rollback { error: Box::new(CodexErr::TurnAborted), result: None }
            } else {
                PendingSpawnCleanupAction::ConfirmDetach
            };
            runtime.spawn(Box::pin(Self(Some(job)).run(action)));
        }
    }
}

impl PendingSpawnCleanupCustody {
    async fn run(mut self, action: PendingSpawnCleanupAction) {
        let Some(job) = self.0.as_mut() else {
            return;
        };
        if let PendingSpawnCleanupAction::Rollback { error, result } = action {
            let Ok(rollback) = SPAWN_CLEANUP_ROLLBACKS.acquire().await else {
                return;
            };
            let cleanup = match job.control.upgrade() {
                Ok(state) => job.control
                    .rollback_current_agent_tree(&state, job.child_thread_id, &job.child_thread)
                    .await,
                Err(error) => Err(error),
            };
            job.rollback_pending = false;
            drop(rollback);
            // The caller may have been cancelled after binding. A successful
            // rollback proves refusal only while the job owns pre-enqueue custody.
            let failure = match cleanup {
                Ok(()) => {
                    if let Some(coverage) = job.pre_submission.take()
                        && let Err(error) = coverage.refused().await
                    {
                        warn!(target: super::LOG_TARGET, %error, "could not settle rolled-back spawn coverage");
                    }
                    TypedSpawnFailure::NotSubmitted(*error)
                }
                Err(cleanup) => TypedSpawnFailure::Unconfirmed(CodexErr::Fatal(format!(
                    "initial submission to spawned agent {} failed ({error}); cleanup was incomplete: {cleanup}",
                    job.child_thread_id,
                ))),
            };
            drop(job.pre_submission.take());
            if let Some(result) = result {
                let _ = result.send(failure);
            } else if let TypedSpawnFailure::Unconfirmed(error) = failure {
                warn!(target: super::LOG_TARGET, child_thread_id = %job.child_thread_id, %error, "cancelled agent spawn cleanup was incomplete");
            }
        }
        let mut delay = std::time::Duration::from_secs(1);
        loop {
            let retirement = async {
                let receipt = job.child_thread.retire_stopped_generation().await?;
                AgentControl::confirm_stopped_v2_residency(&job.child_thread)?;
                if job.release_logical_identity && let Ok(state) = job.control.upgrade() {
                    state.remove_stopped_thread_if_same(
                        job.child_thread_id,
                        &job.child_thread,
                        &receipt,
                        || job.control.state.release_spawned_thread(job.child_thread_id),
                    ).await?;
                }
                CodexResult::Ok(())
            }.await;
            match retirement {
                Ok(()) => break,
                Err(error) => {
                    warn!(target: super::LOG_TARGET, child_thread_id = %job.child_thread_id, %error,
                        "pending agent spawn retirement remains unconfirmed; custody retained for retry");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(std::time::Duration::from_secs(30));
                }
            }
        }
        drop(self.0.take());
    }
}

impl PendingSpawnCleanup {
    pub(super) fn new(
        control: AgentControl,
        child_thread: Arc<crate::CodexThread>,
        child_thread_id: ThreadId,
        reservation: Option<crate::agent::registry::SpawnReservation>,
        residency_slot: super::super::residency::V2ResidencySlot,
        admission: PendingSpawnCleanupAdmission,
    ) -> Self {
        Self {
            pre_submission: None,
            control,
            child_thread,
            child_thread_id,
            admission: Some(admission),
            capacity: PendingSpawnCapacity {
                reservation,
                residency_slot: Some(residency_slot),
            },
        }
    }

    pub(super) async fn rollback(mut self, error: CodexErr) -> TypedSpawnFailure {
        let (result, completion) = tokio::sync::oneshot::channel();
        self.dispatch(PendingSpawnCleanupAction::Rollback {
            error: Box::new(error),
            result: Some(result),
        });
        completion.await.unwrap_or_else(|error| {
            TypedSpawnFailure::Unconfirmed(CodexErr::Fatal(format!(
                "spawn rollback for {} did not report its result: {error}",
                self.child_thread_id,
            )))
        })
    }

    pub(super) fn dispatch(&mut self, action: PendingSpawnCleanupAction) {
        let Some(PendingSpawnCleanupAdmission { runtime, permit }) = self.admission.take() else {
            return;
        };
        let rollback_pending = matches!(action, PendingSpawnCleanupAction::Rollback { .. });
        let custody = PendingSpawnCleanupCustody(Some(PendingSpawnCleanupJob {
            control: self.control.clone(),
            child_thread: Arc::clone(&self.child_thread),
            child_thread_id: self.child_thread_id,
            runtime: runtime.clone(),
            rollback_pending,
            release_logical_identity: rollback_pending,
            pre_submission: self.pre_submission.take(),
            _capacity: PendingSpawnCapacity {
                reservation: self.capacity.reservation.take(),
                residency_slot: self.capacity.residency_slot.take(),
            },
            _permit: permit,
        }));
        // Spawn uses the process-owned runtime and does not depend on the
        // caller's runtime during Drop. Every submitted future is precharged.
        runtime.spawn(Box::pin(custody.run(action)));
    }

    pub(super) fn disarm(&mut self) {
        self.admission = None;
    }
}

impl Drop for PendingSpawnCleanup {
    fn drop(&mut self) {
        self.dispatch(PendingSpawnCleanupAction::Rollback {
            error: Box::new(CodexErr::TurnAborted),
            result: None,
        });
    }
}
