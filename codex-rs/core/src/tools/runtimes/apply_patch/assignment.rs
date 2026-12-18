//! Typed assignment authority and endpoint checks for explicit and automatic patch edits.

use super::ApplyPatchRequest;
use super::ApplyPatchRuntime;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use codex_agent_task_store::AgentTaskAuthorization;
use codex_agent_task_store::AttemptState;
use codex_agent_task_store::SourceWriteOperation;
use codex_agent_task_store::StoreError;
use codex_apply_patch::ApplyPatchFileChange;
use codex_utils_path_uri::PathUri;
use std::path::Path;
use std::sync::Arc;

struct AssignmentEndpointCheck {
    path: PathUri,
    operation: SourceWriteOperation,
    move_path: Option<PathUri>,
}

enum AssignmentEndpointError {
    Refused { endpoint: String, reason: String },
    Rejected(String),
}

impl ApplyPatchRuntime {
    /// Record a no-effects capability refusal for terminal assessment.
    fn capability_denied(&mut self, ctx: &ToolCtx, reason: String) -> ToolError {
        self.refused(ctx, None, reason)
    }

    /// One refused endpoint of an assignment that may otherwise patch: the same
    /// refusal, recorded with its path so the terminal gap names what was refused.
    fn endpoint_denied(&mut self, ctx: &ToolCtx, endpoint: &str, reason: String) -> ToolError {
        self.refused(ctx, Some(endpoint), reason)
    }

    fn refused(&mut self, ctx: &ToolCtx, endpoint: Option<&str>, reason: String) -> ToolError {
        use crate::agent::task_capabilities::{CapabilityDenied, CapabilityRefusals, TypedToolClass};
        let refusals = ctx.turn.extension_data.get_or_init(CapabilityRefusals::default);
        match endpoint {
            Some(endpoint) => refusals.record_target("apply_patch", TypedToolClass::StructuredEdit, endpoint),
            None => refusals.record("apply_patch", TypedToolClass::StructuredEdit),
        }
        let failure = CapabilityDenied::new("apply_patch", reason).tool_failure();
        let message = failure.message.clone();
        self.failure = Some(failure);
        ToolError::Rejected(message)
    }

    /// Check assignment-wide write authority before verification or approval.
    pub(crate) async fn assignment_refusal(ctx: &ToolCtx)
        -> Option<codex_protocol::tool_failure::ToolFailure>
    {
        let mut runtime = Self::new();
        runtime.write_authority(ctx).await.err()?;
        runtime.failure
    }

    /// Whether this turn's assignment may patch source at all. `Ok(None)` is a turn
    /// no typed assignment governs; a bound turn returns the authorization its
    /// per-endpoint checks need.
    async fn write_authority(&mut self, ctx: &ToolCtx)
        -> Result<Option<AgentTaskAuthorization>, ToolError>
    {
        let coordinator = ctx.session.services.agent_control.task_coordinator();
        let Some(binding) = coordinator.binding_for_turn(&ctx.turn) else {
            if ctx.turn.session_source.is_non_root_agent() {
                return Err(self.capability_denied(ctx,
                    "unbound subagents are read-only; admit an explicit typed writable assignment".into()));
            }
            return Ok(None);
        };
        let authorization = coordinator.get_agent_task_authorization(binding.assignment_id).await
            .map_err(|error| ToolError::Rejected(format!("apply_patch: typed assignment unavailable: {error}")))?;
        if authorization.current_attempt.attempt_id != binding.attempt_id
            || authorization.current_attempt.state != AttemptState::Active
        {
            return Err(ToolError::Rejected("apply_patch: bound assignment attempt is no longer active".into()));
        }
        let assignment = &authorization.assignment;
        let amendment = authorization.current_attempt.amendment.as_ref();
        if let Err(error) = codex_agent_task_store::require_write_contract(assignment, amendment) {
            return Err(self.capability_denied(ctx, error.to_string()));
        }
        // Read-only attempts intentionally carry no source baseline; report the
        // authority gap rather than a missing baseline.
        if assignment.write_scope.is_empty() {
            return Err(self.capability_denied(ctx,
                "read-only assignments cannot write source".into()));
        }
        if let Err(error) = codex_agent_task_store::dispatch_manifest(assignment, amendment) {
            return Err(self.capability_denied(ctx, error.to_string()));
        }
        Ok(Some(authorization))
    }

    /// Optional generated edits must not cause a valid explicit patch to be
    /// refused for crossing a typed assignment boundary. Do not add them in
    /// that case; runtime assignment validation still checks the final action.
    pub(crate) async fn automatic_updates_authorized(
        ctx: &ToolCtx,
        paths: Vec<PathUri>,
    ) -> bool {
        let mut runtime = Self::new();
        match runtime.write_authority(ctx).await {
            Ok(None) => true,
            Ok(Some(authorization)) => {
                let endpoints = paths.into_iter().map(|path| AssignmentEndpointCheck {
                    path,
                    operation: SourceWriteOperation::Update,
                    move_path: None,
                }).collect();
                tokio::task::spawn_blocking(move || {
                    Self::check_assignment_endpoints(&authorization, endpoints).is_ok()
                }).await.unwrap_or(false)
            }
            Err(_) => false,
        }
    }

    pub(super) async fn validate_assignment(&mut self, ctx: &ToolCtx, req: &ApplyPatchRequest) -> Result<(), ToolError> {
        let Some(authorization) = self.write_authority(ctx).await? else {
            return Ok(());
        };
        // Keep the verified action's iteration order without copying patch contents.
        let endpoints = req
            .action
            .changes()
            .iter()
            .map(|(path, change)| {
                let (operation, move_path) = match change {
                    ApplyPatchFileChange::Add { .. } => (SourceWriteOperation::Create, None),
                    ApplyPatchFileChange::Delete { .. } => (SourceWriteOperation::Delete, None),
                    ApplyPatchFileChange::Update { move_path, .. } => {
                        (SourceWriteOperation::Update, move_path.clone())
                    }
                };
                AssignmentEndpointCheck { path: path.clone(), operation, move_path }
            })
            .collect::<Vec<_>>();
        let permit = Arc::clone(&req.workspace_lease);
        let attempt_id = authorization.current_attempt.attempt_id;
        let result = tokio::task::spawn_blocking(move || {
            // The patch owner awaits these read-only checks before mutation.
            // Keep the same admission alive even if its waiter is dropped.
            let _permit = permit;
            Self::check_assignment_endpoints(&authorization, endpoints)
        })
        .await
        .map_err(|error| ToolError::Rejected(format!("apply_patch: endpoint validation task failed: {error}")))?;
        match result {
            Ok(paths) => {
                self.admitted_writes = Some((attempt_id, paths));
                Ok(())
            }
            Err(AssignmentEndpointError::Refused { endpoint, reason }) => {
                Err(self.endpoint_denied(ctx, &endpoint, reason))
            }
            Err(AssignmentEndpointError::Rejected(reason)) => Err(ToolError::Rejected(reason)),
        }
    }

    fn check_assignment_endpoints(
        authorization: &AgentTaskAuthorization,
        endpoints: Vec<AssignmentEndpointCheck>,
    ) -> Result<Vec<String>, AssignmentEndpointError> {
        use SourceWriteOperation as Op;

        let assignment = &authorization.assignment;
        let amendment = authorization.current_attempt.amendment.as_ref();
        let root = Path::new(&authorization.repo_root);
        let normalize = |absolute: &Path| {
            // Scope violations are capability refusals; filesystem errors are not.
            codex_agent_task_store::normalize_absolute_source_path(root, absolute).map_err(|error| {
                match error {
                    error @ StoreError::InvalidScope(_) => AssignmentEndpointError::Refused {
                        endpoint: absolute.display().to_string(),
                        reason: error.to_string(),
                    },
                    error => AssignmentEndpointError::Rejected(format!("apply_patch: {error}")),
                }
            })
        };
        let authorize = |path: &str, operation| {
            codex_agent_task_store::authorize_source_write(root, assignment, amendment, path, operation)
                .map_err(|error| AssignmentEndpointError::Refused {
                    endpoint: path.to_owned(),
                    reason: error.to_string(),
                })
        };

        let mut admitted = Vec::new();
        for AssignmentEndpointCheck { path, operation, move_path } in endpoints {
            let absolute = path.to_abs_path()
                .map_err(|error| AssignmentEndpointError::Rejected(error.to_string()))?;
            let relative = normalize(&absolute)?;
            authorize(&relative, operation)?;
            if let Some(destination) = move_path {
                let absolute = destination.to_abs_path()
                    .map_err(|error| AssignmentEndpointError::Rejected(error.to_string()))?;
                let destination = normalize(&absolute)?;
                let destination_operation = if absolute.exists() { Op::Update } else { Op::Create };
                for (path, operation) in [(&relative, Op::Move), (&relative, Op::Delete),
                    (&destination, Op::Move), (&destination, destination_operation)]
                {
                    authorize(path, operation)?;
                }
                admitted.push(destination);
            }
            admitted.push(relative);
        }
        Ok(admitted)
    }
}
