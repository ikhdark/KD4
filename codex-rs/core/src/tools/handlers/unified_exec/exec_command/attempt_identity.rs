//! Owns the identity by which one command attempt is compared with another.

use std::collections::HashMap;

use codex_protocol::protocol::AskForApproval;
use sha2::Digest;
use sha2::Sha256;

use crate::session::turn_context::TurnContext;
use crate::tools::command_execution::CommandAttemptKey;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::handlers::unified_exec::arguments::ExecCommandArgs;
use crate::unified_exec::UnifiedExecContext;
use crate::unified_exec::process_inventory::managed_build_wait::ManagedBuildWaitKey;

use super::launch_analysis::LaunchAnalysis;
use super::request::LaunchSite;

fn hash_environment(env: &HashMap<String, String>) -> String {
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

/// What besides the command text makes two attempts different.
pub(super) struct AttemptContext {
    pub(super) approval_policy: AskForApproval,
    pub(super) runtime: String,
    pub(super) input: String,
    pub(super) environment_hash: String,
}

pub(super) fn attempt_context(turn: &TurnContext, analysis: &LaunchAnalysis) -> AttemptContext {
    let shell_wrapper_is_owned = analysis.shell_wrapper_is_owned;
    let use_login_shell = analysis.resolved_command.use_login_shell;
    let ExecCommandArgs { tty, pipe_stdin, stall_timeout_ms, ref prefix_rule, .. } = analysis.args;
    let mut runtime_context = format!(
        "owned_pwsh={shell_wrapper_is_owned};login={use_login_shell};tty={tty};pipe_stdin={pipe_stdin};stall_timeout_ms={stall_timeout_ms:?}",
    );
    if let Some(timeout) = analysis.args.runtime_timeout_ms {
        runtime_context.push_str(&format!(";runtime_timeout_ms={timeout}"));
    }
    let input_context = format!("prefix={prefix_rule:?}");
    let environment_hash = hash_environment(&analysis.effective_environment);
    AttemptContext { approval_policy: turn.approval_policy.value(), runtime: runtime_context, input: input_context, environment_hash }
}

pub(super) struct AttemptIdentity {
    pub(super) key: CommandAttemptKey,
    pub(super) managed_build_wait_key: Option<ManagedBuildWaitKey>,
}

/// Observes the workspace the command will see, then names the attempt.
pub(super) async fn identify_attempt(
    context: &UnifiedExecContext,
    site: &LaunchSite,
    tracker: &SharedTurnDiffTracker,
    analysis: &LaunchAnalysis,
    attempt_context: &AttemptContext,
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
    let workspace_identity = session
        .services
        .command_execution
        .current_workspace_identity_hash(site.native_cwd.as_path())
        .await;
    drop(identity_phase);
    let key_phase = crate::tools::tool_dispatch_trace::begin_tool_phase("exec_attempt_key");
    let attempt_key = CommandAttemptKey::new(
        site.cwd.to_string(),
        &analysis.resolved_command.command,
    )
    .with_environment_fingerprint(&attempt_context.environment_hash)
    .with_permission_context(&attempt_context.approval_policy)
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
    AttemptIdentity { key: attempt_key, managed_build_wait_key }
}
