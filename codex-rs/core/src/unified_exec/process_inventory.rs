//! Process inventory, including reserved and running named servers.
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

/// The helper supplies only its name and the revisions it inspected. Derive
/// launch identity from the actual arguments, not a caller's comparison key.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeptServerRequest {
    name: String,
    inputs: indexmap::IndexMap<String, String>,
}

pub(super) struct KeptServer {
    pub(super) process_id: u32,
    incarnation: uuid::Uuid,
    launch: [u8; 32],
    inputs: indexmap::IndexMap<String, String>,
    launching: tokio::sync::watch::Receiver<()>,
}

pub(crate) enum KeptServerAdmission {
    Launch(tokio::sync::watch::Sender<()>),
    Existing(Value),
}

const INVALID_SERVER: &str = "Invalid keep_server name, command or startup input revisions.";
const SERVER_PENDING: &str =
    "The previous keep_server launch or cleanup is unresolved. No new server was started.";
const SERVER_CHANGED: &str =
    "The concurrent keep_server launch ended or was replaced. Check its result before retrying.";
const SERVER_CANCELLED: &str =
    "Cancelled waiting for the earlier keep_server launch. No new server was started.";

pub(crate) const MAX_OBSERVATION_ERROR_CHARS: usize = 1024;

pub(crate) fn observation_error(message: &str) -> String {
    message.chars().take(MAX_OBSERVATION_ERROR_CHARS).collect()
}

pub(crate) struct ProcessOutputRecovery {
    pub(crate) reference: Value,
    pub(crate) live_operation: Option<ToolOperationHandle>,
}

impl UnifiedExecProcessManager {
    /// Reserve a name against the same ID that owns startup cleanup, before
    /// spawn. Only retirement, confirmed cleanup or an observed exit can free
    /// it. Dropping the launch guard ends the wait, never the reservation.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "The store is released before the wait and locked again after it"
    )]
    pub(crate) async fn reserve_kept_server(
        &self,
        process_id: u32,
        request: KeptServerRequest,
        arguments: &str,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<KeptServerAdmission, String> {
        use sha2::Digest;

        let KeptServerRequest { name, inputs } = request;
        if !(1..=64).contains(&name.len())
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            || inputs.len() > 32
            || inputs.keys().map(String::len).sum::<usize>() > 64 * 1024
            || inputs.iter().any(|(path, hash)| path.is_empty() || hash.len() != 64
                || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(INVALID_SERVER.into());
        }
        let mut command: Value = serde_json::from_str(arguments).map_err(|_| INVALID_SERVER)?;
        command.as_object_mut().ok_or(INVALID_SERVER)?.remove("kept_server");
        let launch: [u8; 32] = sha2::Sha256::digest(
            codex_config::schema::canonicalize(&command).to_string(),
        ).into();

        let mut store = self.process_store.lock().await;
        if let Some(owner) = store.kept_servers.get(&name)
            && owner.launching.has_changed().is_ok()
        {
            let joined = owner.process_id;
            let mut launching = owner.launching.clone();
            drop(store);
            tokio::select! {
                _ = cancellation.cancelled() => return Err(SERVER_CANCELLED.into()),
                _ = launching.changed() => {}
            }
            store = self.process_store.lock().await;
            if store.kept_servers.get(&name).is_none_or(|current| current.process_id != joined) {
                return Err(SERVER_CHANGED.into());
            }
        }
        if let Some(owner) = store.kept_servers.get(&name) {
            let entry = store.processes.get(&owner.process_id)
                .filter(|entry| entry.process.incarnation() == owner.incarnation)
                .ok_or(SERVER_PENDING)?;
            let status = entry.process.observed_state().observation_status();
            if status != ObservationStatus::Exited || !entry.process.output_is_closed() {
                let changed_inputs = inputs.keys().chain(owner.inputs.keys())
                    .filter(|path| inputs.get(*path) != owner.inputs.get(*path))
                    .collect::<indexmap::IndexSet<_>>();
                return Ok(KeptServerAdmission::Existing(serde_json::json!({
                    "kept_server": {
                        "server": { "session_id": owner.process_id, "incarnation": owner.incarnation },
                        "status": status,
                        "arguments_changed": launch != owner.launch,
                        "changed_inputs": changed_inputs,
                    },
                })));
            }
        }
        let incarnation = store.process_id_history.incarnation(process_id);
        let (guard, launching) = tokio::sync::watch::channel(());
        store.kept_servers.insert(name, KeptServer {
            process_id, incarnation, launch, inputs, launching,
        });
        Ok(KeptServerAdmission::Launch(guard))
    }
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

    /// Whether one of these processes has not ended yet.
    pub(crate) async fn any_running(&self, ids: &[u32]) -> bool {
        let store = self.process_store.lock().await;
        ids.iter().any(|id| store.processes.get(id).is_some_and(|entry| !entry.process.has_exited()))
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
