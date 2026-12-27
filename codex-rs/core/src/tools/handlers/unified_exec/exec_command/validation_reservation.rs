//! Owns reserving validation budget for a command before launch.

use codex_command_analysis::command_preflight::FullSuitePermit;
use codex_verification::ledger::Ledger;

use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolOutput;
use crate::unified_exec::UnifiedExecContext;

use super::attempt_identity::AttemptContext;
use super::launch_analysis::LaunchAnalysis;
use super::request::LaunchSite;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum CargoAdmissionDecision {
    Refused,
    NoReservation,
    InterruptionRetry,
    Reserved,
}

/// A refusal is the finished reply. The permit is released when it is dropped.
pub(super) async fn reserve_validation(
    context: &UnifiedExecContext,
    site: &LaunchSite,
    analysis: &LaunchAnalysis,
    attempt_context: &AttemptContext<'_>,
    workspace_identity: Option<&str>,
) -> Result<Option<FullSuitePermit>, Box<dyn ToolOutput>> {
    let UnifiedExecContext { session, turn, call_id, .. } = context;
    let turn_environment = &site.turn_environment;
    let validation_launch = analysis.validation_launch;
    let command = &analysis.resolved_command.command;
    let fs = turn_environment.environment.get_filesystem();
    let reservation = crate::validation_task::reserve_policy(
        session, turn, call_id, analysis.policy_classification,
        validation_launch,
        analysis.policy_selection.clone(),
        &serde_json::json!([turn_environment.owner_id(), site.cwd.to_string(), attempt_context.environment_hash,
            attempt_context.sandbox, attempt_context.runtime, attempt_context.input]).to_string(),
        workspace_identity,
        &turn_environment.environment_id,
        &site.cwd,
        command,
        !analysis.args.tty && !analysis.args.pipe_stdin,
        names_current_program(context, site, command),
        &analysis.effective_environment,
        site.allow_native_analysis,
        fs.as_ref(),
    ).await;
    if let Some(operation) = codex_command_analysis::command_preflight::cargo_operation(command) {
        let decision = match &reservation {
            Err(_) => CargoAdmissionDecision::Refused,
            Ok(None) => CargoAdmissionDecision::NoReservation,
            Ok(Some(permit)) if permit.interruption_retry() => CargoAdmissionDecision::InterruptionRetry,
            Ok(Some(_)) => CargoAdmissionDecision::Reserved,
        };
        session.record_diagnostic("cargo_admission", serde_json::json!({
            "version": 1, "turn_id": turn.sub_id, "call_id": call_id,
            "operation": operation, "validation": validation_launch, "decision": decision,
        })).await;
    }
    reservation
}

fn names_current_program(context: &UnifiedExecContext, site: &LaunchSite, command: &[String]) -> bool {
    let ToolCallSource::CodeMode { cell_id, .. } = &context.source else { return false; };
    context.turn.extension_data.get::<Ledger>().is_some_and(|ledger| {
        ledger.names_current_program(cell_id, command, &site.cwd.inferred_native_path_string())
    })
}
