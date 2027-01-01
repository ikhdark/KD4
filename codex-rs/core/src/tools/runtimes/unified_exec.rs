//! Launching an approved command.

mod approval;
mod build_memory;
mod launch_receipt;

/*
Runtime: unified exec

Handles approval for unified exec requests, delegating to the process manager
to spawn PTYs once the command is prepared.
*/
use crate::session::turn_context::TurnEnvironment;
use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::runtimes::ShellCommandPreparation;
use crate::tools::runtimes::prepare_shell_command;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;
use crate::tools::sandboxing::ToolRuntime;
use crate::unified_exec::PendingSpawnRegistration;
use crate::unified_exec::LaunchedProcess;
use crate::unified_exec::UnifiedExecProcessManager;
use codex_utils_path_uri::PathUri;
use std::collections::BTreeSet;
use std::collections::HashMap;
use build_memory::claim_build;
use launch_receipt::describe_launch;

/// Request payload used by the unified-exec runtime after approvals have been
/// resolved for the current turn.
#[derive(Clone, Debug)]
pub struct UnifiedExecRequest {
    pub command: Vec<String>,
    pub cargo_build: Option<codex_command_analysis::launch::CargoBuild>,
    /// Semantically equivalent, inspectable command used for approvals and
    /// approval caching when `command` contains an encoded runtime payload.
    pub command_for_approval: Vec<String>,
    pub shell_wrapper_is_owned: bool,
    /// Its last search decides the exit code, so the launch has to report that code exactly.
    pub ends_with_search: bool,

    pub normalization_cwd: std::path::PathBuf,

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
    pub justification: Option<String>,
    pub exec_approval_requirement: ExecApprovalRequirement,
}

/// Runtime adapter that keeps policy on the unified-exec side while delegating
/// process startup to the manager.
pub struct UnifiedExecRuntime<'a> {
    manager: &'a UnifiedExecProcessManager,
    pending_spawns: PendingSpawnRegistration,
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

impl<'a> ToolRuntime<UnifiedExecRequest, LaunchedProcess> for UnifiedExecRuntime<'a> {
    async fn run(
        &mut self,
        req: &UnifiedExecRequest,
        ctx: &ToolCtx,
    ) -> Result<LaunchedProcess, ToolError> {
        let pending_spawns = self.pending_spawns.clone();
        let setup_timing = ctx
            .turn
            .turn_timing_state
            .begin_local_phase(crate::turn_timing::TurnLocalPhase::ExecutorReadinessWait);
        let setup_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("command_setup");

        let mut env = req.env.clone();
        let command = if req.shell_wrapper_is_owned {
            prepare_shell_command(ShellCommandPreparation {
                command: &req.command,
                command_for_approval: &req.command_for_approval,
                env: &env,
                approved_powershell_direct_argv: req.approved_powershell_direct_argv.as_ref(),
                proof_cwd: &req.normalization_cwd,
                ends_with_search: req.ends_with_search,
            })
            .await
        } else {
            req.command.clone()
        };

        let command = super::recheck_readonly_command_before_launch(
            &req.command_for_approval,
            req.shell_wrapper_is_owned,
            &req.normalization_cwd,
            &env,
            &req.exec_approval_requirement,
            ctx,
        ).await?.unwrap_or(command);

        codex_command_analysis::command_preflight::check_managed_cargo_admission(
            &req.command_for_approval,
            &req.normalization_cwd,
            &env,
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

        if command.is_empty() {
            return Err(ToolError::Rejected("missing command line for PTY".to_string()));
        }
        let build_claim = req.cargo_build.map(|build| claim_build(build, &mut env));
        drop(setup_phase);
        drop(setup_timing);
        let environment_receipt = describe_launch(req, &env, &command);
        let launched = codex_utils_pty::process_observation::ProcessObservationContext::scope_environment(
            environment_receipt,
            self.manager.open_session_with_exec_env(
                req.process_id,
                command,
                &req.cwd,
                env,
                req.tty,
                req.pipe_stdin,
                Some(req.raw_output_artifact.clone()),
                &pending_spawns,
                (!req.shell_wrapper_is_owned)
                    .then_some((ctx.turn.as_ref(), req.command_for_approval.as_slice())),
            ),
        )
        .await?;
        if let Some(claim) = build_claim {
            claim.follow(&launched.0);
        }
        if let Some(programs) = launched.0.programs() {
            crate::tools::runs::watch(&ctx.session, &ctx.call_id, programs).await;
        }
        Ok(launched)
    }
}
