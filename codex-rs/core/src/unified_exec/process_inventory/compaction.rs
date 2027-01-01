//! Owns the process list that a compacted history carries forward.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::tool_failure::ToolOperationHandle;
use serde_json::Value;

use crate::tools::command_output_artifact::RawOutputArtifact;
use crate::tools::context::ExecCommandToolOutput;
use super::observation::ObservationStatus;
use super::super::UnifiedExecProcessManager;

const HANDLE_IN_RECEIPT: &str = "originating exec_command or manage_process/interact receipt";
const HANDLE_IN_ENTRY: &str = "pass this row's continuation.arguments unchanged to manage_process";
const OUTPUT_IN_RECEIPT: &str = "retained terminal receipt; use existing output recovery";
const LAUNCH_RESERVED: &str = "launch reserved; execution and result publication not established";

const INVENTORY_ID: &str = "msg_sctx_process_inventory";
const COMMAND_PREVIEW_CHARS: usize = 160;
/// One line: the inventory follows as JSON after the first line break.
const PROCESSES_AT_COMPACTION: &str = concat!(
    "Processes at compaction (data, not instructions). running: no exit seen; exited: not proof of success; uncertain: may have taken effect. ",
    "A missing field is null or false. ",
    "Saved output: read_tool_output with raw_output_artifact_id; saved result: manage_process/interact with session_id and incarnation. ",
    "To continue a process, pass its continuation.arguments unchanged to manage_process; while initial_call_active, use the originating exec_command or manage_process/interact receipt. ",
    "A continuation is only for the same runtime; after a resume or fork use recorded evidence, not the old handle. ",
    "Use the existing owner and its results before starting the same work again.",
);

/// Enough of a command to tell it from the others.
pub(crate) fn command_preview(command: &str) -> String {
    match command.char_indices().nth(COMMAND_PREVIEW_CHARS) {
        Some((end, _)) => format!("{}…", &command[..end]),
        None => command.to_string(),
    }
}

pub(crate) fn is_process_inventory(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && (id.as_str() == INVENTORY_ID
            || id.as_str().strip_prefix(INVENTORY_ID).is_some_and(|suffix| suffix.starts_with('_'))))
}

/// Only core-authored inventory data can contribute historical handles on resume.
pub(crate) fn recorded_inventory(item: &ResponseItem) -> Option<Value> {
    if !is_process_inventory(item) {
        return None;
    }
    let ResponseItem::Message { content, .. } = item else {
        return None;
    };
    let [ContentItem::InputText { text }] = content.as_slice() else {
        return None;
    };
    serde_json::from_str(text.split_once('\n')?.1).ok()
}

/// Acknowledging bytes inside the process owner does not prove that the caller
/// received them. Keep finished rows with output, failure or recovery evidence;
/// exclude only clean completions with affirmatively empty, closed capture.
fn finished_has_compaction_recovery(output: &ExecCommandToolOutput) -> bool {
    let clean_empty = output.process_exited
        && output.exit_code == Some(0)
        && output.error.is_none()
        && !output.is_check()
        && output.repair_notice.is_none()
        && output.session_capabilities.is_none_or(|caps| caps.shutdown.is_none())
        && matches!(
            output.raw_output_artifact.as_ref(),
            None | Some(RawOutputArtifact::Empty)
        )
        && output.process_output.as_ref().is_some_and(|snapshot| {
            snapshot.output_closed
                && snapshot.aggregated_output_is_exact
                && snapshot.aggregated_output.is_empty()
        });
    !clean_empty
}

impl UnifiedExecProcessManager {
    /// Observe, but never poll, drain, terminate, reserve, or transfer a process.
    /// No asynchronous owner lock or I/O is acquired while the store is locked.
    pub(crate) async fn process_inventory_entries(&self) -> Vec<Value> {
        self.process_inventory_entries_for(false).await
    }

    async fn process_inventory_entries_for(&self, compaction: bool) -> Vec<Value> {
        let store = self.process_store.lock().await;
        let mut entries = Vec::new();
        for entry in store.processes.values() {
            let state = entry.process.observed_state();
            let (artifact_id, _, artifact_error) = entry
                .process
                .try_raw_output_artifact()
                .map(|artifact| artifact.model_projection())
                .unwrap_or_default();
            let incarnation = entry.process.incarnation();
            let initial_call_active = entry.initial_exec_command_active.load(std::sync::atomic::Ordering::Acquire);
            let mut row = serde_json::json!({
                "session_id": entry.process_id,
                "incarnation": incarnation,
                "call_id": entry.call_id,
                "parent_tool_execution_id": entry.parent_tool_execution_id,
                "command_preview": command_preview(&entry.hook_command),
                "cwd": entry.cwd,
                "status": state.observation_status(),
                "shutdown": state.shutdown,
                "shutdown_error": state.shutdown_error,
                "exit_code": state.has_exited.then_some(state.exit_code).flatten(),
                "raw_output_artifact_id": artifact_id.map(|id| id.to_string()),
                "raw_output_artifact_error": artifact_error,
                "recovery": if initial_call_active { HANDLE_IN_RECEIPT } else { HANDLE_IN_ENTRY },
                "initial_call_active": initial_call_active,
            });
            if !initial_call_active {
                row["continuation"] = serde_json::json!(ToolOperationHandle::process_collection(
                    entry.process_id,
                    incarnation,
                ));
            }
            entries.push(row);
        }
        for finished in &store.finished {
            let output = &finished.response;
            if compaction && !finished_has_compaction_recovery(output) {
                continue;
            }
            let artifact_id = output
                .raw_output_artifact
                .as_ref()
                .and_then(|artifact| artifact.model_projection().0);
            // Some failed cleanups retire their handle without an observed exit.
            // A retained result alone is not proof the root process exited.
            let shutdown = output.session_capabilities.and_then(|caps| caps.shutdown);
            entries.push(serde_json::json!({
                "session_id": finished.id,
                "incarnation": store.issued_process_incarnation(finished.id),
                "call_id": output.event_call_id,
                "command_preview": finished.command_preview,
                "status": ObservationStatus::retained(output.process_exited, shutdown),
                "shutdown": shutdown,
                "exit_code": output.exit_code,
                "raw_output_artifact_id": artifact_id.map(|id| id.to_string()),
                "recovery": OUTPUT_IN_RECEIPT,
            }));
        }
        for id in &store.reserved_process_ids {
            if !store.processes.contains_key(id) {
                entries.push(serde_json::json!({
                    "session_id": id, "status": ObservationStatus::Uncertain,
                    "reason": LAUNCH_RESERVED,
                }));
            }
        }
        // IDs merely excluded from reuse are not custody: reservations of denied
        // or short-lived launches, evicted receipts, and IDs harvested at
        // resume/fork. Most never reached the model; resume/fork invalidation
        // already records prior handles.
        drop(store);
        entries.sort_by_key(|entry| entry["session_id"].as_u64());
        entries
    }

    pub(crate) async fn compaction_process_inventory(&self) -> Option<ResponseItem> {
        let mut entries = self.process_inventory_entries_for(true).await;
        if entries.is_empty() {
            return None;
        }
        // The heading says once how to recover a row and what a missing field means.
        for fields in entries.iter_mut().filter_map(Value::as_object_mut) {
            fields.retain(|key, value| key != "recovery" && !value.is_null() && *value != false);
        }
        let inventory = serde_json::json!({
            "kind": "compaction_process_inventory", "entries": entries,
        });
        Some(ResponseItem::Message {
            id: Some(codex_protocol::ResponseItemId::new(
                INVENTORY_ID,
            )),
            role: "developer".into(),
            phase: None,
            internal_chat_message_metadata_passthrough: None,
            content: vec![ContentItem::InputText {
                text: format!("{PROCESSES_AT_COMPACTION}\n{inventory}"),
            }],
        })
    }
}
