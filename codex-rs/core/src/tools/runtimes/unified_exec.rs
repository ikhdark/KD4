/*
Runtime: unified exec

Handles approval + sandbox orchestration for unified exec requests, delegating to
the process manager to spawn PTYs once an ExecRequest is prepared.
*/
use crate::command_canonicalization::approval_command_for_cache;
use crate::exec::ExecCapturePolicy;
use crate::exec::ExecExpiration;
use crate::sandboxing::ExecOptions;
use crate::sandboxing::SandboxPermissions;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::runtimes::ShellCommandPreparation;
use crate::tools::runtimes::build_sandbox_command;
use crate::tools::runtimes::prepare_shell_command;
use crate::tools::sandboxing::Approvable;
use crate::tools::sandboxing::ApprovalCtx;
use crate::tools::sandboxing::ApprovalResolution;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::PermissionRequestPayload;
use crate::tools::sandboxing::SandboxAttempt;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::tools::sandboxing::ToolRuntime;
use crate::tools::sandboxing::with_cached_approval;
use crate::unified_exec::ObservedSpawnLifecycle;
use crate::unified_exec::PendingSpawnRegistration;
use crate::unified_exec::LaunchedProcess;
use crate::unified_exec::UnifiedExecProcessManager;
use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use codex_utils_path_uri::PathUri;
use futures::future::BoxFuture;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;

/// Request payload used by the unified-exec runtime after approvals and
/// sandbox preferences have been resolved for the current turn.
#[derive(Clone, Debug)]
pub struct UnifiedExecRequest {
    pub command: Vec<String>,
    /// Semantically equivalent, inspectable command used for approvals and
    /// approval caching when `command` contains an encoded runtime payload.
    pub command_for_approval: Vec<String>,
    pub shell_wrapper_is_owned: bool,

    pub normalization_cwd: Option<std::path::PathBuf>,

    pub approved_powershell_direct_argv: Option<Vec<String>>,
    pub raw_output_artifact: RawOutputArtifact,
    pub hook_command: String,
    pub process_id: u32,
    pub cwd: PathUri,
    pub turn_environment: TurnEnvironment,
    pub env: HashMap<String, String>,
    pub explicit_env_overrides: HashMap<String, String>,
    /// Command names are a subset of the requested policy + command overlay.
    pub command_env_names: BTreeSet<String>,
    pub tty: bool,
    pub pipe_stdin: bool,
    pub sandbox_permissions: SandboxPermissions,
    pub additional_permissions: Option<AdditionalPermissionProfile>,
    pub additional_permissions_uri: Option<UriAdditionalPermissionProfile>,
    pub justification: Option<String>,
    pub exec_approval_requirement: ExecApprovalRequirement,
}

impl UnifiedExecRequest {
    fn canonical_additional_permissions(&self) -> Option<UriAdditionalPermissionProfile> {
        self.additional_permissions_uri
            .clone()
            .or_else(|| self.additional_permissions.clone().map(Into::into))
    }
}

fn unified_exec_approval_reason(
    reason: Option<String>,
    permissions: Option<&UriAdditionalPermissionProfile>,
) -> Option<String> {
    let Some(permissions) = permissions else {
        return reason;
    };
    #[expect(
        clippy::expect_used,
        reason = "URI permission profiles contain only JSON-serializable scalars, paths serialized as strings, and sequences; never silently omit approval grants"
    )]
    let profile =
        serde_json::to_string(permissions).expect("URI permission profiles are JSON serializable");
    Some(format!(
        "{}Additional permissions (canonical URI profile): {profile}",
        reason
            .map(|reason| format!("{reason}\n"))
            .unwrap_or_default()
    ))
}

/// Cache key for approval decisions that can be reused across equivalent
/// unified-exec launches.
#[derive(serde::Serialize, Clone, Debug, Eq, PartialEq, Hash)]
pub struct UnifiedExecApprovalKey {
    pub environment_id: String,
    pub approval_scope_id: String,
    pub command: crate::command_canonicalization::ApprovalCommand,
    pub environment_overrides: std::collections::BTreeMap<String, String>,
    // A command can restore an otherwise filtered policy entry with the same
    // name and value. The merged requested map alone cannot identify that grant.
    pub command_env_names: BTreeSet<String>,
    pub cwd: PathUri,
    pub tty: bool,
    pub pipe_stdin: bool,
    pub sandbox_permissions: SandboxPermissions,
    pub additional_permissions: Option<UriAdditionalPermissionProfile>,
}

/// Runtime adapter that keeps policy and sandbox orchestration on the
/// unified-exec side while delegating process startup to the manager.
pub struct UnifiedExecRuntime<'a> {
    manager: &'a UnifiedExecProcessManager,
    pending_spawns: PendingSpawnRegistration,
}

fn unified_exec_options() -> ExecOptions {
    ExecOptions {
        expiration: ExecExpiration::DefaultTimeout,
        capture_policy: ExecCapturePolicy::default(),
    }
}

impl<'a> UnifiedExecRuntime<'a> {
    pub(crate) fn new_with_pending_spawns(
        manager: &'a UnifiedExecProcessManager,
        pending_spawns: PendingSpawnRegistration,
    ) -> Self {
        Self {
            manager,
            pending_spawns,
        }
    }
}

impl Approvable<UnifiedExecRequest> for UnifiedExecRuntime<'_> {
    type ApprovalKey = UnifiedExecApprovalKey;

    fn approval_keys(&self, req: &UnifiedExecRequest) -> Vec<Self::ApprovalKey> {
        vec![UnifiedExecApprovalKey {
            environment_id: req.turn_environment.environment_id.clone(),
            approval_scope_id: req
                .turn_environment
                .environment
                .approval_scope_id()
                .to_string(),
            command: approval_command_for_cache(&req.command_for_approval),
            environment_overrides: req.explicit_env_overrides.clone().into_iter().collect(),
            command_env_names: req.command_env_names.clone(),
            cwd: req.cwd.clone(),
            tty: req.tty,
            pipe_stdin: req.pipe_stdin,
            sandbox_permissions: req.sandbox_permissions,
            additional_permissions: req.canonical_additional_permissions(),
        }]
    }

    fn start_approval_async<'b>(
        &'b mut self,
        req: &'b UnifiedExecRequest,
        ctx: ApprovalCtx<'b>,
    ) -> BoxFuture<'b, ApprovalResolution> {
        let keys = self.approval_keys(req);
        let session = ctx.session;
        let turn = ctx.turn;
        let call_id = ctx.call_id.to_string();
        let command = req.command_for_approval.clone();
        let environment_id = Some(req.turn_environment.environment_id.clone());
        let reason = ctx
            .retry_reason
            .clone()
            .or_else(|| req.justification.clone());
        let permissions = req.canonical_additional_permissions();
        // Legacy structured approvals are host-native. The existing reason is
        // preserved by all clients and must show every URI grant, including foreign paths.
        let reason = unified_exec_approval_reason(reason, permissions.as_ref());
        let reason = if req.command_env_names.is_empty() {
            reason
        } else {
            Some(format!(
                "{}Command-scoped environment overrides: {}",
                reason
                    .map(|reason| format!("{reason}\n"))
                    .unwrap_or_default(),
                serde_json::json!(&req.command_env_names)
            ))
        };
        Box::pin(async move {
            with_cached_approval(&session.services, "unified_exec", keys, || async move {
                let available_decisions = permissions
                    .as_ref()
                    .map(|_| vec![ReviewDecision::Approved, ReviewDecision::Abort]);
                session
                    .request_command_approval(
                        turn,
                        call_id,
                        /*approval_id*/ None,
                        environment_id,
                        command,
                        req.cwd.clone(),
                        reason,
                        ctx.network_approval_context.clone(),
                        req.exec_approval_requirement
                            .proposed_execpolicy_amendment()
                            .cloned(),
                        req.additional_permissions.clone(),
                        available_decisions,
                    )
                    .await
            })
            .await
        })
    }

    fn exec_approval_requirement(
        &self,
        req: &UnifiedExecRequest,
    ) -> Option<ExecApprovalRequirement> {
        Some(req.exec_approval_requirement.clone())
    }

    fn permission_request_payload(
        &self,
        req: &UnifiedExecRequest,
    ) -> Option<PermissionRequestPayload> {
        let mut payload = PermissionRequestPayload::bash(
            req.hook_command.clone(),
            req.justification.clone(),
        );
        if !req.command_env_names.is_empty() {
            payload.tool_input["command_env_names"] = serde_json::json!(&req.command_env_names);
        }
        Some(payload)
    }

    fn permission_request_cwd(&self, req: &UnifiedExecRequest) -> Option<PathUri> {
        Some(req.cwd.clone())
    }
}

impl<'a> ToolRuntime<UnifiedExecRequest, LaunchedProcess> for UnifiedExecRuntime<'a> {
    async fn run(
        &mut self,
        req: &UnifiedExecRequest,
        attempt: &SandboxAttempt<'_>,
        ctx: &ToolCtx,
    ) -> Result<LaunchedProcess, ToolError> {
        let pending_spawns = self.pending_spawns.clone();
        let setup_timing = ctx
            .turn
            .turn_timing_state
            .begin_local_phase(crate::turn_timing::TurnLocalPhase::ExecutorReadinessWait);
        let setup_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("command_setup");
        let native_cwd = req.cwd.to_abs_path().ok();

        let env = req.env.clone();
        let command = if req.shell_wrapper_is_owned {
            prepare_shell_command(ShellCommandPreparation {
                command: &req.command,
                command_for_approval: &req.command_for_approval,
                env: &env,
                approved_powershell_direct_argv: req.approved_powershell_direct_argv.as_ref(),
                proof_cwd: req.normalization_cwd.as_deref(),
            })
            .await
        } else {
            req.command.clone()
        };

        let command = super::recheck_readonly_command_before_launch(
            &req.command_for_approval,
            req.shell_wrapper_is_owned,
            req.normalization_cwd.as_deref(),
            &env,
            req.sandbox_permissions,
            &req.exec_approval_requirement,
            ctx,
        ).await?.unwrap_or(command);

        if let Some(cwd) = native_cwd.as_ref() {
            codex_command_analysis::command_preflight::check_managed_cargo_admission(
                &req.command_for_approval,
                cwd.as_path(),
                &env,
                ctx.turn.file_system_sandbox_policy().has_full_disk_read_access(),
            )
            .await
            .map_err(|error| match error {
                codex_command_analysis::command_preflight::CargoAdmissionError::Refused(message) => {
                    ToolError::Codex(codex_protocol::error::CodexErr::Io(std::io::Error::other(
                        crate::unified_exec::UnifiedExecError::LaunchInputRefused {
                            message,
                            kind: "managed_cargo_lane",
                        },
                    )))
                }
                codex_command_analysis::command_preflight::CargoAdmissionError::Worker(message) => {
                    ToolError::Rejected(message)
                }
            })?;
        }

        let shell_startup_command = command.clone();
        let command = build_sandbox_command(&command, req.cwd.clone(), &env).map_err(|error| {
            match error {
                ToolError::Rejected(_) => {
                    ToolError::Rejected("missing command line for PTY".to_string())
                }
                other => other,
            }
        })?;
        let options = unified_exec_options();
        drop(setup_phase);
        drop(setup_timing);
        let validation_resource = crate::validation_task::acquire_execution_resources(
            ctx, &req.command_for_approval,
            native_cwd.as_ref().map(codex_utils_absolute_path::AbsolutePathBuf::as_path),
            Some((shell_startup_command.as_slice(), &env)),
        ).await.map_err(ToolError::Rejected)?;
        crate::validation_task::begin_policy_attempt(ctx).await.map_err(|error| {
            use crate::validation_task::ValidationAdmissionError;
            match error {
                ValidationAdmissionError::InactiveRoot | ValidationAdmissionError::DifferentRoot => {
                    let refusal = crate::unified_exec::UnifiedExecError::StaleValidationRoot(error);
                    ToolError::Codex(codex_protocol::error::CodexErr::Io(std::io::Error::other(refusal)))
                }
                ValidationAdmissionError::Other(message) => ToolError::Rejected(message),
            }
        })?;
        let spawned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut environment_receipt = codex_utils_pty::environment_receipt::LaunchEnvironment::new(
            req.turn_environment.environment_id.clone(),
            req.cwd.to_string(),
            if req.shell_wrapper_is_owned && req.command.first().is_some_and(|program| {
                std::path::Path::new(program) == std::path::Path::new(&command.program)
            }) { "shell_launcher" } else { "direct_executable" }.into(),
            "prepared_launch_environment".into(),
            req.explicit_env_overrides.keys().map(|name| {
                let value = codex_utils_pty::environment_receipt::prepared_environment_value(&env, name)
                    .map(str::to_owned);
                (name.clone(), value)
            }),
        )
        .with_shell_command(&shell_startup_command, req.shell_wrapper_is_owned);
        // Reuse the argv-role and environment path owners. No filesystem probes,
        // second traversal, symlink canonicalization or shell-text inference.
        environment_receipt.search_roots =
            codex_command_analysis::command_search::rg_search_path_operands(std::slice::from_ref(
                &req.command_for_approval,
            ))
            .map(|mut paths| {
                if paths.is_empty() {
                    paths.push(".".into());
                }
                paths
                    .into_iter()
                    .map(|requested| {
                        let resolved = if requested == "-" {
                            Err("stdin is not a filesystem root".to_string())
                        } else {
                            req.cwd
                                .join(&requested)
                                .map(|path| path.inferred_native_path_string())
                                .map_err(|error| error.to_string())
                        };
                        let (resolved, error) = match resolved {
                            Ok(path) => (Some(path), None),
                            Err(error) => (None, Some(error)),
                        };
                        codex_utils_pty::environment_receipt::SearchRoot {
                            requested,
                            resolved,
                            error,
                        }
                    })
                    .collect()
            });
        let result =
            codex_utils_pty::process_observation::ProcessObservationContext::scope_environment(
                environment_receipt,
                self.manager.open_session_with_exec_env(
                    req.process_id,
                    command,
                    options,
                    attempt,
                    req.tty,
                    req.pipe_stdin,
                    Box::new(ObservedSpawnLifecycle::new(
                        Arc::clone(&spawned),
                        validation_resource,
                    )),
                    Some(req.raw_output_artifact.clone()),
                    &pending_spawns,
                    (!req.shell_wrapper_is_owned)
                        .then_some((ctx.turn.as_ref(), req.command_for_approval.as_slice())),
                ),
            )
            .await;
        // The direct launcher reports creation through `after_spawn`.
        if result.is_err()
            && !spawned.load(std::sync::atomic::Ordering::Acquire)
        {
            crate::validation_task::policy_attempt_not_started(ctx).await;
        }
        result
    }
}


