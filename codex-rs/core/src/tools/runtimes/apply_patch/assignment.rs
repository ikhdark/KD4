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
    verified: Option<PathUri>,
    additional: &'static [SourceWriteOperation],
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
        let authorization = if let Some(binding) = coordinator.binding_for_turn(&ctx.turn) {
            let authorization = coordinator.get_agent_task_authorization(binding.assignment_id).await
                .map_err(|error| ToolError::Rejected(format!("apply_patch: typed assignment unavailable: {error}")))?;
            if authorization.current_attempt.attempt_id != binding.attempt_id
                || authorization.current_attempt.state != AttemptState::Active
            {
                return Err(ToolError::Rejected("apply_patch: bound assignment attempt is no longer active".into()));
            }
            Some(authorization)
        } else if ctx.turn.session_source.is_non_root_agent() {
            None
        } else {
            return Ok(None);
        };
        crate::agent::task_capabilities::require_patch_authority(authorization.as_ref())
            .map_err(|reason| self.capability_denied(ctx, reason))?;
        Ok(authorization)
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
                    verified: None,
                    additional: &[],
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
        // Never infer move semantics from a live lookup during authorization.
        let destinations = req.action.changes().values().filter_map(|change| match change {
            ApplyPatchFileChange::Update { move_path, .. } => move_path.as_ref(),
            _ => None,
        }).collect::<std::collections::HashSet<_>>();
        let endpoints = req.action.mutation_endpoints().map(|(path, verified)| {
            use SourceWriteOperation as Op;
            let (operation, additional): (_, &'static [SourceWriteOperation]) = match req.action.changes().get(path) {
                Some(ApplyPatchFileChange::Add { .. }) => (Op::Create, &[]),
                Some(ApplyPatchFileChange::Delete { .. }) => (Op::Delete, &[]),
                Some(ApplyPatchFileChange::Update { move_path: Some(_), .. }) => (Op::Delete, &[Op::Move, Op::Update]),
                None if destinations.contains(path) => {
                    let write = if req.action.destination_preimage(path).is_some() { Op::Update } else { Op::Create };
                    (write, &[Op::Move])
                }
                _ => (Op::Update, &[]),
            };
            AssignmentEndpointCheck { path: path.clone(), operation, verified: Some(verified.clone()), additional }
        }).collect::<Vec<_>>();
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
    ) -> Result<std::collections::HashMap<PathUri, String>, AssignmentEndpointError> {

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

        let mut admitted = std::collections::HashMap::new();
        let canonical_root = std::fs::canonicalize(root)
            .map_err(|error| AssignmentEndpointError::Rejected(error.to_string()))?;
        for AssignmentEndpointCheck { path, operation, verified, additional } in endpoints {
            let absolute = path.to_abs_path()
                .map_err(|error| AssignmentEndpointError::Rejected(error.to_string()))?;
            let relative = normalize(&absolute)?;
            if let Some(expected) = verified {
                let live = PathUri::from_host_native_path(canonical_root.join(&relative))
                    .map_err(|error| AssignmentEndpointError::Rejected(error.to_string()))?;
                if live != expected {
                    return Err(AssignmentEndpointError::Refused {
                        endpoint: relative, reason: "patch endpoint changed since verification".into(),
                    });
                }
            }
            authorize(&relative, operation)?;
            for &extra in additional { authorize(&relative, extra)?; }
            admitted.insert(path, relative);
        }
        Ok(admitted)
    }
}
