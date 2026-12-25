//! Owns the identity by which one command attempt is compared with another.

use std::collections::HashMap;

use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;
use sha2::Digest;
use sha2::Sha256;

use codex_protocol::models::SandboxPermissions;
use crate::session::turn_context::TurnContext;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::handlers::unified_exec::arguments::ExecCommandArgs;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::process_inventory::managed_build_wait::ManagedBuildWaitKey;

use super::launch_analysis::LaunchAnalysis;
use super::permissions::LaunchPermissions;
use super::request::LaunchSite;

pub(super) fn validation_environment_hash(env: &HashMap<String, String>) -> String {
    let mut entries = env.iter().collect::<Vec<_>>();
    entries.sort_by_key(|(name, _)| *name);
    let mut digest = Sha256::new();
    for (name, value) in entries {
        digest.update(name.as_bytes());
        digest.update([0]);
        digest.update(value.as_bytes());
        digest.update([0xff]);
    }
    hex::encode(digest.finalize())
}

type SandboxContext<'a> = (
    SandboxPermissions,
    SandboxPermissions,
    &'a Option<UriAdditionalPermissionProfile>,
    bool,
    AskForApproval,
    WindowsSandboxLevel,
);

/// What besides the command text makes two attempts different.
pub(super) struct AttemptContext<'a> {
    pub(super) sandbox: SandboxContext<'a>,
    pub(super) runtime: String,
    pub(super) input: String,
    pub(super) environment_hash: String,
}

pub(super) fn attempt_context<'a>(
    turn: &TurnContext,
    analysis: &LaunchAnalysis,
    permissions: &'a LaunchPermissions,
) -> AttemptContext<'a> {
    let command_permissions = crate::tools::sandboxing::command_permission_profile(turn);
    let shell_wrapper_is_owned = analysis.shell_wrapper_is_owned;
    let use_login_shell = analysis.resolved_command.use_login_shell;
    let ExecCommandArgs { tty, pipe_stdin, stall_timeout_ms, ref prefix_rule, .. } = analysis.args;
    let sandbox_context = (
        permissions.requested,
        permissions.effective.sandbox_permissions,
        &permissions.additional_permissions_uri,
        permissions.effective.permissions_preapproved,
        turn.approval_policy.value(),
        WindowsSandboxLevel::Disabled,
    );
    let runtime_context = format!(
        "owned_pwsh={shell_wrapper_is_owned};login={use_login_shell};tty={tty};pipe_stdin={pipe_stdin};stall_timeout_ms={stall_timeout_ms:?};network={:?}",
        command_permissions.network_sandbox_policy(),
    );
    let input_context = format!("prefix={prefix_rule:?}");
    let environment_hash = validation_environment_hash(&analysis.effective_environment);
    AttemptContext { sandbox: sandbox_context, runtime: runtime_context, input: input_context, environment_hash }
}

pub(super) struct AttemptIdentity {
    pub(super) key: CommandAttemptKey,
    pub(super) workspace_identity: Option<String>,
    pub(super) managed_build_wait_key: Option<ManagedBuildWaitKey>,
}

/// Observes the workspace the command will see, then names the attempt.
pub(super) async fn identify_attempt(
    context: &UnifiedExecContext,
    site: &LaunchSite,
    tracker: &SharedTurnDiffTracker,
    analysis: &LaunchAnalysis,
    attempt_context: &AttemptContext<'_>,
) -> AttemptIdentity {
    let UnifiedExecContext { session, turn, .. } = context;
    let turn_environment = &site.turn_environment;
    let baseline_phase =
        crate::tools::tool_dispatch_trace::begin_tool_phase("exec_workspace_baseline_wait");
    crate::tools::parallel::wait_for_workspace_baseline().await;
    drop(baseline_phase);
    let tracker_phase =
        crate::tools::tool_dispatch_trace::begin_tool_phase("exec_mutation_tracker_wait");
    let observed_mutation_revision = tracker.lock().await.current_mutation_revision();
    drop(tracker_phase);
    let revision_phase =
        crate::tools::tool_dispatch_trace::begin_tool_phase("exec_repository_revision");
    let repository_epoch = session
        .services
        .command_execution
        .observe_repository_revision(&turn.sub_id, observed_mutation_revision)
        .await;
    drop(revision_phase);
    let identity_phase =
        crate::tools::tool_dispatch_trace::begin_tool_phase("exec_workspace_identity");
    let workspace_identity = if site.allow_native_analysis {
        session
            .services
            .command_execution
            .current_workspace_identity_hash(site.native_cwd.as_path())
            .await
    } else {
        None
    };
    drop(identity_phase);
    let key_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("exec_attempt_key");
    let attempt_key = CommandAttemptKey::new(
        crate::tools::EXEC_COMMAND_TOOL_NAME,
        &turn_environment.environment_id,
        site.cwd.to_string(),
        &analysis.resolved_command.command,
    )
    .with_environment_fingerprint(&attempt_context.environment_hash)
    .with_timeout_ms(None)
    .with_sandbox_context(&attempt_context.sandbox)
    .with_permission_context(&attempt_context.sandbox)
    .with_input_context(&attempt_context.input)
    .with_runtime_context(&attempt_context.runtime)
    .with_repository_epoch(repository_epoch)
    .with_workspace_identity(workspace_identity.as_deref())
    .with_search_no_match_eligibility(analysis.search_no_match_eligible);
    drop(key_phase);
    let managed_build_wait_key = analysis.managed_build.then(|| ManagedBuildWaitKey {
        request_id: turn.sub_id.clone(),
        environment_owner: turn_environment.owner_id(),
        fingerprint: attempt_key.fingerprint(),
    });
    AttemptIdentity { key: attempt_key, workspace_identity, managed_build_wait_key }
}
