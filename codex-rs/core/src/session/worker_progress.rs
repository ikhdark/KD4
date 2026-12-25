//! Owns the host's record that a bound worker is still progressing.

use tracing::warn;

use crate::session::Session;
use crate::session::turn_context::TurnContext;

const NO_TOOL_OUTPUT_TEXT: &str = "No recorded tool output text is available for this checkpoint.";
const HOST_CHECKPOINT_MEANING: &str =
    "Host-synthesized from the newest recorded tool outputs; not worker analysis, not accepted evidence, not a receipt.";

impl Session {
    pub(super) async fn checkpoint_worker_progress(&self, turn_context: &TurnContext, update_context: bool) {
        let coordinator = self.services.agent_control.task_coordinator();
        if let Some(binding) = coordinator.binding_for_turn(turn_context) {
            match coordinator
                .heartbeat_typed_actor_binding(&binding, /*progress*/ true)
                .await
            {
                Ok(true) => {}
                Ok(false) => warn!(
                    target: "codex_core::session",
                    attempt_id = %binding.attempt_id,
                    "typed actor heartbeat was rejected after model progress"
                ),
                Err(error) => warn!(
                    target: "codex_core::session",
                    attempt_id = %binding.attempt_id,
                    %error,
                    "typed actor heartbeat failed after model progress"
                ),
            }
            // CLAUDE-S02: publish a PROVISIONAL partial result every
            // `PERIODIC_PARTIAL_GENERATIONS`-th generation of a bound worker attempt, so a worker cut
            // off by a provider error leaves the parent retrievable progress. Its sources are
            // host-observed recorded tool outputs (call id + SHA-256 of the recorded output text), not
            // worker claims. It never accepts, seals or completes work.
            // Only the successful sampling path updates context. Failed attempts
            // and compaction can record usage, but do not advance this cadence.
            if update_context && let Some(store) = coordinator.store() {
                const PERIODIC_PARTIAL_GENERATIONS: u64 = 25;
                const HOST_PERIODIC_PARTIAL_PREFIX: &str = "Host periodic partial";
                let period = PERIODIC_PARTIAL_GENERATIONS;
                // The count lives in the session state (one slot for the current attempt), not in
                // a process-wide map, so nothing outlives the session.
                let count = self
                    .state
                    .lock()
                    .await
                    .count_attempt_generation(binding.attempt_id);
                if count % period == 0 {
                    use sha2::Digest as _;
                    let history = self.clone_history().await;
                    let mut sources = Vec::new();
                    let mut evidence = String::new();
                    for item in history.raw_items().iter().rev() {
                        let (call_id, output) = match item {
                            codex_protocol::models::ResponseItem::FunctionCallOutput {
                                call_id,
                                output,
                                ..
                            }
                            | codex_protocol::models::ResponseItem::CustomToolCallOutput {
                                call_id,
                                output,
                                ..
                            } => (call_id, output),
                            _ => continue,
                        };
                        let Some(text) = output.body.to_text() else {
                            continue;
                        };
                        sources.push(codex_agent_task_store::PartialResultSource {
                            identity: format!("tool_output:{call_id}"),
                            sha256: hex::encode(sha2::Sha256::digest(text.as_bytes())),
                        });
                        evidence.push_str(&format!(
                            "tool_output:{call_id}: {}\n",
                            codex_utils_string::truncate_middle_chars(&text, 400)
                        ));
                        if sources.len() == 8 {
                            break;
                        }
                    }
                    if sources.is_empty() {
                        evidence.push_str(NO_TOOL_OUTPUT_TEXT);
                    }
                    let draft = codex_agent_task_store::PartialResultDraft {
                        summary: format!(
                            "{HOST_PERIODIC_PARTIAL_PREFIX} at generation {count} (period {period})"
                        ),
                        evidence,
                        sources,
                        limitations: vec![
                            HOST_CHECKPOINT_MEANING.to_string(),
                        ],
                        findings: Vec::new(),
                    };
                    // Host rows are numbered apart from a worker's own versions and are written
                    // only while the worker has published none (`Ok(None)` = it has, nothing
                    // written), so a worker keeps the `expected_version` it holds.
                    let published = store
                        .publish_host_partial_result(
                            binding.root_session_id.clone(),
                            binding.attempt_id,
                            draft,
                        )
                        .await;
                    if let Err(error) = published {
                        warn!(target: "codex_core::session", attempt_id = %binding.attempt_id, %error, "periodic partial publication failed");
                    }
                }
            }
        }
    }
}
