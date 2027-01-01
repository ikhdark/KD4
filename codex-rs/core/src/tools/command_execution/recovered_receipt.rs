//! Owns rendering retained native process facts and their independent End-publication evidence.

use codex_code_mode::command_outcome::CommandExit;
use codex_code_mode::command_outcome::CommandOutcome;
use codex_code_mode::command_outcome::ExecutionState;

use crate::tools::command_output_artifact::RawOutputArtifact;
use super::CommandExecutionLedger;
use super::CommandTerminalFacts;

const TERMINAL_DETAILS_NOT_RETAINED: &str =
    "Terminal outcome details were not retained; do not infer successful execution from the exit code or replay the command.";
const RETAINED_RECEIPT_NOTICE: &str =
    "Retained receipt, not a live handle; do not restart the command. Without process_exited its end is not established. output is not filled in here: read output_reference.";

impl CommandExecutionLedger {
    pub(crate) async fn completed_process_result(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Option<serde_json::Value> {
        self.retained_result(process_id, incarnation, /*with_streams*/ false).await
    }

    pub(crate) async fn completed_process_result_with_streams(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Option<serde_json::Value> {
        self.retained_result(process_id, incarnation, /*with_streams*/ true).await
    }

    async fn retained_result(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
        with_streams: bool,
    ) -> Option<serde_json::Value> {
        let state = self.state.lock().await;
        if state.process.running.get(&process_id).is_some_and(|command| command.incarnation == incarnation) {
            return None;
        }
        let (execution_id, parent, exit_code, exit_observed, artifact, facts, end_publication, search_scope) = if let Some(pending) = state
            .process
            .pending_by_execution_id
            .values()
            .find(|pending| pending.process_id == process_id && pending.command.incarnation == incarnation)
        {
            (
                pending.command.execution_id,
                &pending.command.parent_tool_execution_id,
                pending.command.completed_exit_code,
                pending.command.exit_observed,
                &pending.command.artifact,
                pending.command.terminal_facts.as_ref(),
                &pending.command.end_publication,
                pending.command.search_scope.clone(),
            )
        } else {
            let receipt = state
                .process
                .completion_receipt_order
                .iter()
                .rev()
                .filter_map(|id| state.process.completion_receipts.get(id).map(|receipt| (*id, receipt)))
                .find(|(_, receipt)| receipt.process_id == process_id && receipt.incarnation == incarnation)?;
            let (execution_id, receipt) = receipt;
            (
                execution_id,
                &receipt.parent_tool_execution_id,
                receipt.exit_code,
                receipt.exit_observed,
                &receipt.artifact,
                receipt.terminal_facts.as_ref(),
                &receipt.end_publication,
                receipt.search_scope.clone(),
            )
        };
        let (command, late_failure) = facts.map(CommandTerminalFacts::current)
            .map(|(command, failure)| (Some(command), failure)).unwrap_or_default();
        let process_exited = exit_observed || facts.is_some_and(|facts| facts.command.exited);
        let (artifact_id, bytes, error) = artifact.model_projection();
        let output_reference = RawOutputArtifact::output_reference(Some(artifact));
        let retention_limit = artifact.retention_limit();
        let mut result = serde_json::json!({
            "output_reference": output_reference,
            "polled_session_id": process_id, "incarnation": incarnation,
            "completion_provenance": {
                "source": "command_execution_ledger",
                "execution_id": execution_id.0,
                "parent_tool_execution_id": parent,
                "end_publication": end_publication.status(),
            },
            "execution_state": ExecutionState::observed(process_exited, false),
            "process_exited": process_exited,
            "output_drained": facts.and_then(|facts| facts.command.drained),
            "exit_code": exit_code,
            "output": "", "output_complete": false, "output_reduced": true,
            "raw_output_artifact_retention_limit_hit": retention_limit.is_some(),
            "raw_output_artifact_retention_limit_reason": retention_limit,
            "completion_recovered": true,
            "success": command.and_then(CommandOutcome::success),
            "shutdown": command.and_then(|facts| facts.shutdown),
            "search_no_match": command.is_some_and(|facts| facts.exit == CommandExit::SearchMiss
                && facts.success() == Some(true)),
            "outcome": command.and_then(|facts| facts.result),
            "error": facts.and_then(|facts| facts.failure_cause.as_deref()).or(late_failure.as_deref()).or_else(|| {
                facts.is_none().then_some(TERMINAL_DETAILS_NOT_RETAINED)
            }),
            "terminal_facts_available": facts.is_some(),
            "retained_artifact_complete": process_exited && output_reference["capture_complete"] == true,
            "notice": RETAINED_RECEIPT_NOTICE,
        });
        if let Some(signal) = facts.and_then(|facts| facts.sampling_signal.as_ref()) {
            let mut signal = signal.clone();
            if let Some(facts) = command.filter(|facts| facts.shutdown.is_some() || facts.failure) {
                signal["collected_command_passed"] = serde_json::json!(facts.validation_passed());
                let outcome = crate::session::turn_execution::SamplingToolOutcomeKind::from_control_success(
                    facts.control_succeeded(),
                );
                signal["outcome"] = outcome.as_str().into();
            }
            result["_sampling_request_signal"] = signal;
        }
        if let Some(id) = artifact_id {
            result["raw_output_artifact_id"] = id.to_string().into();
        }
        if let Some(bytes) = bytes {
            result["raw_output_artifact_bytes"] = bytes.into();
        }
        if let Some(error) = error {
            result["raw_output_artifact_error"] = error.into();
        }
        if let (Some(id), Some(bytes)) = (artifact_id, bytes) {
            let selector = serde_json::json!({"kind":"bytes", "start":0, "end":bytes.min(4096)});
            result["recovery"] = crate::tools::command_output_artifact::recovery_recipe(id.to_string(), [&selector]);
            result["recovery_selector"] = selector;
        }
        let streams = if with_streams && process_exited
            && facts.is_some_and(|facts| facts.command.drained == Some(true))
        {
            state.process.terminal_streams.get(&execution_id).cloned()
        } else {
            None
        };
        // Copy into the response after releasing the command ledger lock.
        drop(state);
        if let Some(streams) = streams {
            let [stdout, stderr] = &streams.pipes;
            result["stdout"] = serde_json::json!(stdout);
            result["stderr"] = serde_json::json!(stderr);
            result["stream_ranges"] = serde_json::json!([0..stdout.len(), 0..stderr.len()]);
            result["stream_chunks_complete"] = true.into();
            result["streams_complete"] = true.into();
            // The reader may already hold a first part of the display.
            if let Some(transcript) = streams.transcript() {
                result["retained_output"] = transcript.into();
                result["retained_output_complete"] = true.into();
            }
            if exit_code == Some(2) && result["success"] == false && result["error"].is_null()
                && result.get("tool_failure").is_none()
                && let Some(scope) = search_scope
                && let Some(diagnostic) = scope.diagnostic(stdout, stderr)
            {
                result["mixed_search"] = diagnostic;
            }
        }
        Some(result)
    }
}
