//! Check what an attempt changed while others may patch, and admit the state that lies there then.

use std::path::PathBuf;

use codex_agent_task_store::{AgentTask, LocalAgentTaskStore, ReceiptDraft, StoreError, worker_scratch};
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::scoped_workspace_gate::{OperationPhase, WorkspaceGateCall, WorkspaceLease};
use crate::session::Session;
use crate::session::candidate::{WorkerCheck, worker_handoff};
use crate::session::step_context::StepContext;
use crate::tools::context::SharedTurnDiffTracker;
use crate::workspace_operation_gate::{OperationClaim, acquire_patch_operation_with_timeout};

use super::super::{refusal, task_store_error};
use super::SUBMIT_AGENT_RECEIPT_TOOL;
use super::receipt_store_error;

/// A writing attempt that hands in.
pub(super) struct Handoff<'a> {
    pub(super) session: &'a Session,
    pub(super) step: &'a StepContext,
    pub(super) tracker: &'a SharedTurnDiffTracker,
    pub(super) store: &'a LocalAgentTaskStore,
    pub(super) task: &'a AgentTask,
    pub(super) draft: &'a ReceiptDraft,
    pub(super) call_id: &'a str,
    pub(super) cancellation: &'a CancellationToken,
}

fn cancelled() -> FunctionCallError {
    FunctionCallError::RespondToModel("receipt cancelled before handoff capture".into())
}

impl Handoff<'_> {
    /// The lease protects the dispatch-to-handoff comparison, so keep it until the receipt is sealed.
    /// The check can take long, and every patch of the attempt's files waits for the lease, so it never
    /// holds one. What changed meanwhile is named in the receipt and not checked again.
    pub(super) async fn admit(&self) -> Result<(WorkspaceLease, WorkerCheck), FunctionCallError> {
        // Under the lease no patch is half written, or written but not yet on record.
        let lease = self.lease().await?;
        self.preflight().await?;
        let names = self.changed().await?;
        if names.is_empty() {
            return Ok((lease, WorkerCheck::default()));
        }
        drop(lease);
        let check = worker_handoff(self.session, &self.step.turn, self.tracker, self.task, &names);
        let mut check = self.cancellation.run_until_cancelled(check).await.ok_or_else(cancelled)?;
        let lease = self.lease().await?;
        // A patch of this attempt or of another writer can have finished since.
        check.settle(&self.step.turn, &self.changed().await?).await;
        Ok((lease, check))
    }

    /// A receipt that the seal would refuse need not wait for the check first.
    async fn preflight(&self) -> Result<(), FunctionCallError> {
        let (assignment, attempt) = (self.task.assignment.assignment_id, self.task.current_attempt.attempt_id);
        match self.store.check_agent_receipt(attempt, self.draft.clone()).await {
            Ok(()) => Ok(()),
            Err(
                error @ (StoreError::CriterionResultsInvalid(_)
                | StoreError::InvalidAssignment(_)
                | StoreError::InvalidScope(_)
                | StoreError::ValidationCallOwnership { .. }
                | StoreError::DependencyBlocked { .. }
                | StoreError::AttemptSealed(_)
                | StoreError::AttemptNotActive(_)
                | StoreError::ReceiptAlreadySealed(_)),
            ) => Err(receipt_store_error(error, assignment, attempt)),
            // The record could not be read now. That refuses nothing, and the seal reads it again.
            Err(error) => {
                tracing::debug!(%error, "receipt was not checked before its handoff");
                Ok(())
            }
        }
    }

    /// Cancellation or a timeout withdraws this wait only; no other writer is interrupted.
    async fn lease(&self) -> Result<WorkspaceLease, FunctionCallError> {
        let primary = crate::tools::handlers::wait_for_observed_tool_environment(
            &self.step.environments, self.cancellation,
        ).await?.ok_or_else(|| FunctionCallError::RequiredOperationBlocked("receipt: local source environment unavailable".into()))?;
        let call = WorkspaceGateCall { tool_name: SUBMIT_AGENT_RECEIPT_TOOL.into(), call_id: self.call_id.into() };
        let (root, held) = self.held_still().await?;
        let claim = OperationClaim::Subtrees { root: &root, paths: &held };
        let admission = acquire_patch_operation_with_timeout(primary.native_cwd(), claim, call, None);
        let lease = tokio::select! {
            biased;
            _ = self.cancellation.cancelled() => return Err(cancelled()),
            // Nothing was written, and a busy workspace does not establish that this
            // turn cannot proceed. The worker decides whether and when to submit again.
            result = admission => result.map_err(|refused| FunctionCallError::structured(refused.into_failure(|reason| {
                refusal(SUBMIT_AGENT_RECEIPT_TOOL, format_args!("no receipt was sealed. {reason}"))
            })))?,
        };
        lease.set_phase(OperationPhase::HandoffCapture);
        Ok(lease)
    }

    /// All that this attempt may patch, which is also all that the seal compares with the dispatch. Patches
    /// elsewhere in the workspace do not wait for it, and one that generates edits in here has to claim them
    /// first. The seal also reads the files that the receipt cites as inspected. They can lie outside and are
    /// not held, because a later change to one only makes its cited read outdated.
    async fn held_still(&self) -> Result<(PathBuf, Vec<PathBuf>), FunctionCallError> {
        let assignment = &self.task.assignment;
        let owner = self.session.services.agent_control.task_coordinator()
            .get_agent_task_authorization(assignment.assignment_id).await
            .map_err(|error| task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error))?;
        let held = assignment.write_scope.iter().map(|scope| PathBuf::from(&scope.path))
            .chain([PathBuf::from(worker_scratch(assignment.assignment_id))])
            .collect();
        Ok((PathBuf::from(&owner.repo_root), held))
    }

    /// The store validates declarations at the seal. Don't open worker-supplied paths before then:
    /// prefer the host ledger, and confine any fallback to this assignment.
    async fn changed(&self) -> Result<Vec<String>, FunctionCallError> {
        let assignment = &self.task.assignment;
        let store_error = |error| task_store_error(SUBMIT_AGENT_RECEIPT_TOOL, error);
        let (mut changed, complete) = self.store
            .attempt_patch_paths(assignment, self.task.current_attempt.attempt_id).await.map_err(store_error)?;
        if complete || self.draft.declared_changes.is_empty() {
            return Ok(changed);
        }
        let coordinator = self.session.services.agent_control.task_coordinator();
        let owner = coordinator.get_agent_task_authorization(assignment.assignment_id).await.map_err(store_error)?;
        let names = self.draft.declared_changes.iter().map(|change| change.path.clone()).collect::<Vec<_>>();
        let fallback = tokio::task::spawn_blocking(move || {
            let root = std::path::Path::new(&owner.repo_root);
            names.into_iter()
                .filter_map(|name| codex_agent_task_store::normalize_repo_path(root, &name).ok())
                .filter(|name| owner.assignment.write_scope.iter().any(|scope| scope.covers_path(name)))
                .collect::<Vec<_>>()
        }).await.unwrap_or_default();
        changed.extend(fallback);
        changed.sort();
        changed.dedup();
        Ok(changed)
    }
}
