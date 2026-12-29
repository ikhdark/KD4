//! Read-only observations of the existing process owner.
use super::UnifiedExecProcessManager;
use crate::codex_thread::BackgroundTerminalInfo;
use codex_command_analysis::checks::CommandChecks;
use codex_protocol::tool_failure::ToolOperationHandle;
use serde_json::Value;

mod compaction;
pub(crate) mod managed_build_wait;
mod observation;

pub(crate) use observation::{
    EventExitStatus, EventLifecycle, ObservationStatus, ObservedStream, OutputGapReason,
    ProcessEventKind, ProcessWaitStatus, SubscriptionEnd,
};
pub(crate) use compaction::command_preview;
pub(crate) use compaction::is_process_inventory;
pub(crate) use compaction::recorded_inventory;

const ALREADY_RUNNING: &str = "The same command is already running:";
const STARTED_ANYWAY: &str = "Yours was started as well.";

pub(crate) const MAX_OBSERVATION_ERROR_CHARS: usize = 1024;

pub(crate) fn observation_error(message: &str) -> String {
    message.chars().take(MAX_OBSERVATION_ERROR_CHARS).collect()
}

pub(crate) struct ProcessOutputRecovery {
    pub(crate) reference: Value,
    pub(crate) live_operation: Option<ToolOperationHandle>,
}

impl UnifiedExecProcessManager {
    pub(crate) async fn pending_launch_calls(&self) -> Vec<(String, String)> {
        self.process_store.lock().await.processes.values()
            .map(|entry| (entry.launch_turn_id.clone(), entry.parent_call_id.as_ref().unwrap_or(&entry.call_id).clone())).collect()
    }

    /// The commands whose result nobody has collected, in the order of their launch: the
    /// process, the call that launched it and the checks it makes.
    pub(crate) async fn uncollected_commands(&self) -> Vec<(u32, String, Option<CommandChecks>)> {
        let store = self.process_store.lock().await;
        let mut entries = store.processes.values().collect::<Vec<_>>();
        entries.sort_by_key(|entry| store.process_id_history.offset(entry.process_id));
        entries.into_iter()
            .map(|entry| (entry.process_id, entry.call_id.clone(), entry.process.checks().cloned()))
            .collect()
    }

    /// The identities that control the processes still alive.
    pub(crate) async fn running_handles(&self) -> Vec<Value> {
        let store = self.process_store.lock().await;
        let mut running = store.processes.values()
            .filter(|entry| !entry.process.has_exited())
            .map(|entry| (entry.process_id, entry.process.incarnation(), &entry.call_id))
            .collect::<Vec<_>>();
        running.sort_by_key(|(id, _, _)| *id);
        running.into_iter().map(|(id, incarnation, call_id)| serde_json::json!({
            "session_id": id, "incarnation": incarnation, "call_id": call_id,
        })).collect()
    }

    pub(crate) async fn list_processes(&self) -> Vec<BackgroundTerminalInfo> {
        let store = self.process_store.lock().await;
        let mut entries = store
            .processes
            .values()
            .filter(|entry| !entry.process.has_exited())
            .collect::<Vec<_>>();
        entries.sort_by_key(|entry| entry.process_id);
        entries
            .into_iter()
            .map(|entry| BackgroundTerminalInfo {
                item_id: entry.call_id.clone(),
                process_id: entry.process_id.to_string(),
                command: entry.hook_command.clone(),
                cwd: entry.cwd.clone(),
            })
            .collect()
    }

    // Historical receipt identity only; this is not a live control lookup.
    pub(crate) async fn receipt_incarnation(&self, process_id: u32) -> Option<uuid::Uuid> {
        self.process_store.lock().await.issued_process_incarnation(process_id)
    }

    /// Whether an exec cell's result already told the model how the process ended.
    pub(crate) async fn end_announced(&self, process_id: u32) -> bool {
        self.process_store.lock().await.finished.iter()
            .any(|finished| finished.id == process_id && finished.announced)
    }

    pub(crate) async fn process_incarnation(&self, process_id: u32) -> Option<uuid::Uuid> {
        self.process_identity(process_id).await.map(|(incarnation, _)| incarnation)
    }

    pub(crate) async fn process_identity(&self, process_id: u32) -> Option<(uuid::Uuid, Option<String>)> {
        let store = self.process_store.lock().await;
        if let Some(entry) = store.processes.get(&process_id) {
            return Some((
                entry.process.session_capabilities(entry.tty).incarnation,
                Some(entry.launch_turn_id.clone()),
            ));
        }
        store.finished.iter().any(|finished| finished.id == process_id)
            .then(|| store.issued_process_incarnation(process_id).map(|id| (id, None)))
            .flatten()
    }

    /// Pre-launch observation only: release both owners before any launch,
    /// without polling output, taking an interaction gate, or reserving work.
    pub(crate) async fn duplicate_running_command_notice(
        &self,
        ledger: &crate::tools::command_execution::CommandExecutionLedger,
        key: &crate::tools::command_execution::CommandAttemptKey,
    ) -> Option<String> {
        let candidates = ledger.matching_running_commands(key).await;
        if candidates.is_empty() {
            return None;
        }
        // The ledger lock has been released. Confirm identities and live state
        // with the existing process owner; never nest the two async locks.
        let store = self.process_store.lock().await;
        let mut handles = candidates.into_iter().filter_map(|(id, incarnation)| {
            let entry = store.processes.get(&id)?;
            (entry.process.incarnation() == incarnation
                && !entry.process.has_exited()
                && entry.process.failure_message().is_none()).then(|| serde_json::json!({
                    "session_id": id,
                    "incarnation": incarnation,
                    "call_id": entry.call_id,
                    "initial_call_active": entry.initial_exec_command_active.load(
                        std::sync::atomic::Ordering::Acquire),
                }))
        }).collect::<Vec<_>>();
        drop(store);
        if handles.is_empty() {
            return None;
        }
        handles.sort_by_key(|handle| handle["session_id"].as_u64());
        Some(format!(
            "{ALREADY_RUNNING} {}. {STARTED_ANYWAY}",
            serde_json::json!({"matching_live_commands": handles})
        ))
    }

    /// Observe capture and collection authority together without consuming output.
    pub(crate) async fn process_output_recovery(
        &self, process_id: u32, incarnation: uuid::Uuid,
    ) -> Option<ProcessOutputRecovery> {
        let store = self.process_store.lock().await;
        if let Some(entry) = store.processes.get(&process_id) {
            return (entry.process.incarnation() == incarnation).then(|| ProcessOutputRecovery {
                reference: entry.process.output_reference(),
                live_operation: Some(ToolOperationHandle::process_collection(process_id, incarnation)),
            });
        }
        if store.issued_process_incarnation(process_id) != Some(incarnation) {
            return None;
        }
        store.finished.iter().find(|finished| finished.id == process_id).map(|finished| {
            ProcessOutputRecovery {
                reference: crate::tools::command_output_artifact::RawOutputArtifact::output_reference(finished.response.raw_output_artifact.as_ref()),
                live_operation: None,
            }
        })
    }

    /// A status query must never enter the output collector or completion
    /// recovery path: even a zero-token poll can acknowledge pending bytes.
    /// Identity validation and the snapshot share the existing owner's lock;
    /// no interaction lock, output buffer, or recovery cursor is touched.
    pub(crate) async fn process_status(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Result<(ObservationStatus, Value), String> {
        let store = self.process_store.lock().await;
        let (status, exit_code, error, output_drained, shutdown, shutdown_error) =
            if let Some(entry) = store.processes.get(&process_id) {
                if entry.process.incarnation() != incarnation {
                    return Err("stale process incarnation; no status observed".into());
                }
                let state = entry.process.observed_state();
                (
                    state.observation_status(),
                    state.has_exited.then_some(state.exit_code).flatten(),
                    state.failure_message,
                    Some(entry.process.output_is_closed()),
                    state.shutdown,
                    state.shutdown_error,
                )
            } else {
                if store.issued_process_incarnation(process_id) != Some(incarnation) {
                    return Err("process handle is unavailable or its incarnation is stale; no status observed".into());
                }
                match store.finished.iter().find(|finished| finished.id == process_id) {
                    Some(finished) => {
                        let output = &finished.response;
                        let shutdown = output.session_capabilities.and_then(|caps| caps.shutdown);
                        (
                            ObservationStatus::retained(output.process_exited, shutdown),
                            output.process_exited.then_some(output.exit_code).flatten(),
                            output.error.clone(),
                            output.output_drained(),
                            shutdown,
                            None,
                        )
                    }
                    // An issued ID alone is not evidence that a process exited.
                    None => (ObservationStatus::Unavailable, None, None, None, None, None),
                }
            };
        let result = serde_json::json!({
            "status_only": true,
            "session_id": process_id,
            "incarnation": incarnation,
            "status": status,
            "exit_code": exit_code,
            "output_drained": output_drained,
            "error": error.as_deref().map(observation_error),
            "shutdown": shutdown,
            "shutdown_error": shutdown_error,
        });
        Ok((status, result))
    }

}
