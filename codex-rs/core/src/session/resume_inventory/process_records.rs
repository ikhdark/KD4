use super::*;
use codex_code_mode::command_outcome::ExecutionState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use crate::tools::command_execution::EndPublication;
use crate::unified_exec::process_inventory::ObservationStatus;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;

const HISTORICAL_EXIT_MEANING: &str =
    "Historical exit/output-drain evidence does not establish complete retained capture or current artifact availability.";
const REUSED_TERMINAL_EVIDENCE: &str =
    "Durable terminal evidence reused; no live handle was queried. Recover output through the original artifact owner; exit does not prove complete capture or delivery.";

#[derive(Clone, Copy)]
pub(super) enum DurableOrigin {
    ProcessCheckpoint,
    Command,
}

impl DurableOrigin {
    pub(super) fn kind(self) -> &'static str {
        match self {
            Self::ProcessCheckpoint => "durable_process_checkpoint",
            Self::Command => "durable_command",
        }
    }

    fn receipt_source(self) -> &'static str {
        match self {
            Self::ProcessCheckpoint => self.kind(),
            Self::Command => "durable_command_lifecycle",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum OwnerVerification {
    Matched,
    StaleIncarnationRejected,
    RecordedIncarnationUnavailable,
    OwnerUnavailable,
}

#[derive(Clone, Copy)]
pub(super) enum OperationOutcome {
    DurableTerminalReceipt,
    OwnerObservedExit,
    VerifiedLive,
    Unresolved,
}

impl OperationOutcome {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::DurableTerminalReceipt => "durable_terminal_receipt",
            Self::OwnerObservedExit => "owner_observed_exit",
            Self::VerifiedLive => "verified_live",
            Self::Unresolved => "unresolved",
        }
    }
}

fn is_requested_process(
    handles: &ProcessHandles,
    id: Option<u32>,
    incarnation: Option<&str>,
) -> bool {
    id.zip(incarnation.and_then(|value| uuid::Uuid::parse_str(value).ok()))
        .is_some_and(|key| handles.contains(&key))
}

fn checkpoint_records(
    item: &ResponseItem,
    index: usize,
    records: &mut BTreeMap<String, Value>,
    terminal_handles: Option<&ProcessHandles>,
    corrections: &mut super::shutdown_corrections::ShutdownCorrections,
) {
    let Some(inventory) = crate::unified_exec::process_inventory::recorded_inventory(item) else {
        return;
    };
    for entry in inventory["entries"].as_array().into_iter().flatten() {
        let Some(id) = entry["session_id"].as_u64() else {
            continue;
        };
        let exited = entry["status"] == ObservationStatus::Exited.as_str();
        if !exited {
            corrections.observe_state(
                terminal_handles, u32::try_from(id).ok(), entry["incarnation"].as_str(),
                entry["shutdown"].as_str().and_then(codex_protocol::items::ExecShutdownStatus::from_wire),
                None,
            );
        }
        if let Some(handles) = terminal_handles
            && (!exited
                || !is_requested_process(
                    handles, u32::try_from(id).ok(), entry["incarnation"].as_str(),
                ))
        {
            continue;
        }
        let incarnation = entry["incarnation"].as_str().unwrap_or("unknown");
        let key = format!("checkpoint:{id}:{incarnation}");
        if !exited
            && records.get(&key).is_some_and(|record| record["terminal_receipt"].is_object())
        {
            continue;
        }
        let record = json!({
            "kind": DurableOrigin::ProcessCheckpoint.kind(), "rollout_item_index": index,
            "session_id": id, "incarnation": entry["incarnation"], "call_id": entry["call_id"],
            "recorded_status": entry["status"],
            "terminal_receipt": exited.then(|| json!({
                "source": DurableOrigin::ProcessCheckpoint.receipt_source(), "exit_code": entry["exit_code"],
                "execution_state": ExecutionState::Exited, "process_exited": true,
                "end_publication": EndPublication::Unobserved,
                "shutdown": entry["shutdown"],
                "raw_output_artifact_id": entry["raw_output_artifact_id"], "output_drained": null,
            })),
            "raw_output_artifact_id": entry["raw_output_artifact_id"],
        });
        corrections.observe_terminal(&record);
        records.insert(key, record);
    }
}

pub(super) fn observe_command_record(
    index: usize,
    item: &RolloutItem,
    records: &mut BTreeMap<String, Value>,
    terminal_handles: Option<&ProcessHandles>,
    corrections: &mut super::shutdown_corrections::ShutdownCorrections,
) {
        corrections.observe(item, terminal_handles);
        match item {
            RolloutItem::ResponseItem(item) => checkpoint_records(item, index, records, terminal_handles, corrections),
            RolloutItem::Compacted(item) => {
                for item in &item.replacement_history {
                    checkpoint_records(item, index, records, terminal_handles, corrections);
                }
            }
            _ => {}
        }
        let (item, end_publication) = match item {
            RolloutItem::EventMsg(EventMsg::ItemStarted(event)) => (&event.item, EndPublication::Unobserved),
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => (&event.item, EndPublication::Recorded),
            _ => return,
        };
        let TurnItem::CommandExecution(command) = item else {
            return;
        };
        let metadata = command.output_metadata.as_ref();
        if let Some(metadata) = metadata.filter(|metadata| !metadata.process_exited) {
            corrections.observe_state(
                terminal_handles, command.process_id.as_deref().and_then(|id| id.parse().ok()),
                metadata.incarnation.as_deref(), metadata.shutdown, metadata.failure_cause.as_deref(),
            );
        }
        if let Some(handles) = terminal_handles
            && (metadata.is_none_or(|metadata| !metadata.process_exited)
                || !is_requested_process(
                    handles,
                    command.process_id.as_deref().and_then(|id| id.parse().ok()),
                    metadata.and_then(|metadata| metadata.incarnation.as_deref()),
                ))
        {
            // Non-terminal rows cannot replace a terminal row of the same
            // command key. They are still collected by the full inventory.
            return;
        }
        let key = format!("command:{}:{}:{}", command.id,
            command.process_id.as_deref().unwrap_or("unknown"),
            metadata.and_then(|metadata| metadata.incarnation.as_deref()).unwrap_or("unknown"));
        if command.execution_id.is_some()
            && metadata.and_then(|metadata| metadata.incarnation.as_deref()).is_some()
        {
            let unknown_key = format!("command:{}:{}:unknown", command.id,
                command.process_id.as_deref().unwrap_or("unknown"));
            if records.get(&unknown_key).is_some_and(|record: &Value| {
                record["execution_id"] == json!(command.execution_id)
                    && !record["terminal_receipt"].is_object()
            }) {
                records.remove(&unknown_key);
            }
        }
        let previous = records.get(&key).and_then(|record: &Value| record.get("terminal_receipt"))
            .filter(|receipt| receipt.is_object()).cloned();
        if previous.is_some() && metadata.is_none_or(|metadata| !metadata.process_exited) {
            return;
        }
        let record = json!({
            "kind": DurableOrigin::Command.kind(), "call_id": command.id,
            "rollout_item_index": index, "execution_id": command.execution_id,
            "parent_call_id": command.parent_call_id, "parent_cell_id": command.parent_cell_id,
            "environment": command.environment,
            "session_id": command.process_id.as_deref().and_then(|id| id.parse::<u32>().ok()),
            "incarnation": metadata.and_then(|metadata| metadata.incarnation.as_deref()),
            "recorded_status": command.status,
            "terminal_receipt": metadata.filter(|metadata| metadata.process_exited).map(|metadata|
                json!({"source": DurableOrigin::Command.receipt_source(), "exit_code": command.exit_code,
                    "execution_state": ExecutionState::Exited, "process_exited": true,
                    "end_publication": end_publication,
                    "output_drained": metadata.output_drained,
                    "shutdown": metadata.shutdown,
                    "search_no_match": metadata.search_no_match,
                    "outcome":metadata.outcome,
                    "sandbox_denied": metadata.sandbox_denied,
                    "failure_cause": metadata.failure_cause,
                    "raw_output_artifact_id": metadata.raw_output_artifact_id})).or(previous),
            "raw_output_artifact_id": metadata.and_then(|metadata| metadata.raw_output_artifact_id.as_deref()),
        });
        corrections.observe_terminal(&record);
        records.insert(key, record);
}

pub(super) fn reconcile(record: &mut Value, owners: &[Value]) {
    let owner = record["session_id"].as_u64().and_then(|id| {
        owners
            .iter()
            .find(|owner| owner["session_id"].as_u64() == Some(id))
    });
    let expected = record["incarnation"]
        .as_str()
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    let observed = owner
        .and_then(|owner| owner["incarnation"].as_str())
        .and_then(|id| uuid::Uuid::parse_str(id).ok());
    let verification = match (expected, observed) {
        (Some(expected), Some(observed)) if expected == observed => OwnerVerification::Matched,
        (Some(_), Some(_)) => OwnerVerification::StaleIncarnationRejected,
        (None, _) => OwnerVerification::RecordedIncarnationUnavailable,
        (Some(_), None) => OwnerVerification::OwnerUnavailable,
    };
    record["owner_verification"] = json!(verification);
    record["current_status"] = if verification == OwnerVerification::Matched {
        owner
            .map(|owner| owner["status"].clone())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let outcome = if record["terminal_receipt"].is_object() {
        OperationOutcome::DurableTerminalReceipt
    } else {
        match record["current_status"].as_str().and_then(ObservationStatus::from_wire) {
            Some(ObservationStatus::Exited) => OperationOutcome::OwnerObservedExit,
            Some(ObservationStatus::Running) => OperationOutcome::VerifiedLive,
            Some(ObservationStatus::Uncertain | ObservationStatus::Unavailable) | None => {
                OperationOutcome::Unresolved
            }
        }
    };
    record["outcome"] = outcome.as_str().into();
}

pub(super) fn durable_process_key(record: &Value) -> Option<(u32, uuid::Uuid)> {
    if !record["terminal_receipt"].is_object() {
        return None;
    }
    process_key(record)
}

pub(super) fn process_key(record: &Value) -> Option<(u32, uuid::Uuid)> {
    Some((
        u32::try_from(record["session_id"].as_u64()?).ok()?,
        uuid::Uuid::parse_str(record["incarnation"].as_str()?).ok()?,
    ))
}

fn durable_process_order(record: &Value) -> (bool, Option<u64>) {
    (
        record["terminal_receipt"]["source"] == DurableOrigin::Command.receipt_source(),
        record["rollout_item_index"].as_u64(),
    )
}

/// Prefer command lifecycle evidence over a less detailed checkpoint for
/// the same incarnation. Recency is rollout order, not execution order.
pub(super) fn recent_terminals(operations: &Value) -> Vec<Value> {
    let mut by_handle = BTreeMap::new();
    for (index, record) in operations.as_array().into_iter().flatten().enumerate() {
        let Some(key) = durable_process_key(record) else { continue };
        let entry = by_handle.entry(key).or_insert((index, record));
        if durable_process_order(record) > durable_process_order(entry.1) {
            *entry = (index, record);
        }
    }
    let mut records = by_handle.into_values().collect::<Vec<_>>();
    records.sort_unstable_by_key(|(index, record)| {
        std::cmp::Reverse((record["rollout_item_index"].as_u64(), *index))
    });
    records.into_iter().take(4).map(|(index, record)| {
        let receipt = &record["terminal_receipt"];
        json!({
            "pointer": format!("/operations/{index}"),
            "rollout_item_index": record["rollout_item_index"],
            "session_id": record["session_id"], "incarnation": record["incarnation"],
            "call_id": record["call_id"], "source": receipt["source"],
            "end_publication": receipt["end_publication"],
            "exit_code": receipt["exit_code"], "output_drained": receipt["output_drained"],
            "shutdown": receipt["shutdown"],
            "outcome": receipt["outcome"], "raw_output_artifact_id": receipt["raw_output_artifact_id"],
        })
    }).collect()
}

impl DurableProcessRecords {
    pub(crate) fn lookup(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Result<Option<Value>, String> {
        let receipt = Session::durable_process_result(&self.terminal_records, process_id, incarnation);
        match (&self.incomplete_history, receipt) {
            (Some(cause), None) => Err(cause.clone()),
            (_, receipt) => Ok(receipt),
        }
    }
}

impl Session {
    /// Retained native or historical facts only; this never reconstructs control rights.
    /// `Ok(None)` means the evidence was readable and holds no receipt for this
    /// handle; `Err` means there was no matching receipt and the durable
    /// evidence could not be read completely.
    pub(crate) async fn retained_process_result(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Result<Option<Value>, String> {
        self.retained_process_result_with_streams(process_id, incarnation, false).await
    }

    pub(crate) async fn retained_process_result_with_streams(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
        recover_streams: bool,
    ) -> Result<Option<Value>, String> {
        if let Some(result) = self.services.command_execution
            .completed_process_result_with_streams(process_id, incarnation, recover_streams).await
        {
            return Ok(Some(result));
        }
        let handles = ProcessHandles::from([(process_id, incarnation)]);
        let Some(records) = self.durable_process_records(&handles).await? else {
            return Ok(None);
        };
        records.lookup(process_id, incarnation)
    }

    /// A grouped wait shares this single read/parse instead of reloading the
    /// same durable rollout once for every retired handle. Retain only exact
    /// requested terminal histories, but keep diagnostics from the full scan.
    /// `Ok(None)` means
    /// there is no durable rollout (or none materialized yet); `Err` names the
    /// path, reader or worker failure. A partially parsed snapshot preserves
    /// exact positive receipts, but its lookup cannot establish a clean miss.
    pub(crate) async fn durable_process_records(
        &self,
        terminal_handles: &ProcessHandles,
    ) -> Result<Option<Arc<DurableProcessRecords>>, String> {
        let path = self.current_rollout_path().await
            .map_err(|error| format!("durable rollout path unavailable: {error}"))?;
        const MAX_CACHED_HANDLES: usize = 128;
        const MAX_CACHED_DEPENDENCIES: usize = 512;
        let source = if terminal_handles.len() <= MAX_CACHED_HANDLES {
            codex_rollout::RolloutHistoryVersion::read(&path).await
        } else {
            None
        };
        if let Some(source) = source.as_ref() {
            let candidate = {
                let cache = self.durable_process_cache.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.as_ref().and_then(|cache| {
                    (cache.source == *source && terminal_handles.is_subset(&cache.handles))
                        .then(|| (Arc::clone(&cache.dependencies), Arc::clone(&cache.records)))
                })
            };
            if let Some((dependencies, records)) = candidate
                && (dependencies.is_empty()
                    || codex_rollout::payload_dependencies_unchanged(&dependencies).await)
                && codex_rollout::RolloutHistoryVersion::read(&path).await.as_ref() == Some(source)
            {
                return Ok(Some(records));
            }
        }

        // The visit reads the whole rollout whichever handles it keeps, and each
        // handle's rows are selected independently. Keep the handles the cached
        // projection already answers, within the same bound, so alternating
        // lookups of different retired handles stop evicting each other.
        let widened_handles = source.as_ref().and_then(|_| {
            let cache = self.durable_process_cache.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let retained = &cache.as_ref()?.handles;
            let union = terminal_handles.union(retained).copied().collect::<ProcessHandles>();
            (union.len() > terminal_handles.len() && union.len() <= MAX_CACHED_HANDLES)
                .then_some(union)
        });
        let terminal_handles = widened_handles.as_ref().unwrap_or(terminal_handles);
        let mut history_records = BTreeMap::new();
        let mut corrections = super::shutdown_corrections::ShutdownCorrections::default();
        let observe = |index, item| {
            observe_command_record(index, &item, &mut history_records, Some(terminal_handles), &mut corrections);
        };
        let scanned = if source.is_some() {
            codex_rollout::RolloutRecorder::visit_rollout_history_with_dependencies(&path, observe).await
        } else {
            codex_rollout::RolloutRecorder::visit_rollout_history(&path, observe).await
                .map(|errors| (errors, Vec::new()))
        };
        let (parse_errors, dependencies) = match scanned {
            Ok(result) => result,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!(
                "durable rollout {} could not be read: {error}", path.display()
            )),
        };
        let incomplete_history = (parse_errors != 0).then(|| format!(
            "durable rollout {} is incomplete ({parse_errors} skipped records); no matching receipt was found in readable evidence",
            path.display(),
        ));
        let records = tokio::task::spawn_blocking(move || Arc::new(DurableProcessRecords {
            terminal_records: {
                let mut records = BTreeMap::new();
                for record in history_records.into_values() {
                    let Some(key) = durable_process_key(&record) else { continue };
                    let entry = records.entry(key);
                    match entry {
                        std::collections::btree_map::Entry::Vacant(entry) => {
                            entry.insert(record);
                        }
                        std::collections::btree_map::Entry::Occupied(mut entry) => {
                            if durable_process_order(&record) >= durable_process_order(entry.get()) {
                                entry.insert(record);
                            }
                        }
                    }
                }
                for record in records.values_mut() {
                    corrections.apply(record);
                }
                records
            },
            incomplete_history,
        })).await
            .map_err(|error| format!("durable receipt reader task failed: {error}"))?;
        if let Some(source) = source
            && parse_errors == 0
            && dependencies.len() <= MAX_CACHED_DEPENDENCIES
            && (dependencies.is_empty()
                || codex_rollout::payload_dependencies_unchanged(&dependencies).await)
            && codex_rollout::RolloutHistoryVersion::read(&path).await.as_ref() == Some(&source)
        {
            let stale = {
                let mut cache = self.durable_process_cache.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.replace(DurableProcessCache {
                    source,
                    dependencies: dependencies.into(),
                    handles: terminal_handles.clone(),
                    records: Arc::clone(&records),
                })
            };
            drop(stale);
        }
        Ok(Some(records))
    }

    fn durable_process_result(
        records: &BTreeMap<(u32, uuid::Uuid), Value>,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Option<Value> {
        let record = records.get(&(process_id, incarnation))?;
        let receipt = &record["terminal_receipt"];
        let detailed = receipt["source"] == DurableOrigin::Command.receipt_source();
        let sandbox_denied = receipt["sandbox_denied"] == true;
        let mut facts = codex_code_mode::command_outcome::CommandOutcome::from_receipt(receipt);
        facts.exit = codex_code_mode::command_outcome::CommandExit::classify(
            receipt["exit_code"].as_i64(),
            receipt["search_no_match"] == true,
            facts.result.filter(|_| facts.drained == Some(true)),
        );
        facts.failure |= sandbox_denied || !receipt["failure_cause"].is_null();
        let success = if detailed || facts.failure { facts.success() } else { None };
        let artifact_id = receipt["raw_output_artifact_id"].clone();
        let mut result = json!({
            "completion_recovered": true, "polled_session_id": process_id,
            "incarnation": incarnation,
            "completion_provenance": {
                "source": receipt["source"], "rollout_item_index": record["rollout_item_index"],
                "end_publication": receipt["end_publication"],
                "call_id": record["call_id"], "execution_id": record["execution_id"],
                "parent_call_id": record["parent_call_id"], "parent_cell_id": record["parent_cell_id"],
            },
            "execution_state": ExecutionState::Exited, "process_exited": true,
            "exit_code": receipt["exit_code"], "output_drained": receipt["output_drained"],
            "shutdown": facts.shutdown,
            "success": success, "search_no_match": success == Some(true) && receipt["search_no_match"] == true,
            "outcome": facts.result.filter(|_| facts.shutdown.is_none()),
            "error": receipt["failure_cause"], "terminal_facts_available": detailed,
            "output": "", "output_complete": false, "output_reduced": true,
            "raw_output_artifact_retention_limit_hit": null, "retained_artifact_complete": false,
            "raw_output_artifact_id": artifact_id,
            "output_reference": {
                "owner_thread_id": null, "artifact_id": artifact_id,
                "capture_complete": false, "missing_bytes": null, "retained_bytes": null,
                "retrieval_availability": codex_tool_artifacts::RetrievalAvailability::Unknown,
                "missing_bytes_reason": HISTORICAL_EXIT_MEANING,
            },
            "notice": REUSED_TERMINAL_EVIDENCE,
        });
        if sandbox_denied {
            result["tool_failure"] = json!(recorded_sandbox_denial_failure());
        }
        if let Some(id) = artifact_id.as_str() {
            let recovery = crate::tools::command_output_artifact::command_log_recovery_recipe(id);
            result["output_reference"]["recovery"] = recovery.clone();
            result["recovery"] = recovery;
        } else {
            result.as_object_mut()?.remove("raw_output_artifact_id");
        }
        Some(result)
    }
}

pub(super) type ProcessHandles = std::collections::HashSet<(u32, uuid::Uuid)>;

pub(in crate::session) struct DurableProcessCache {
    source: codex_rollout::RolloutHistoryVersion,
    dependencies: Arc<[codex_rollout::PayloadDependencyVersion]>,
    handles: ProcessHandles,
    records: Arc<DurableProcessRecords>,
}

pub(crate) struct DurableProcessRecords {
    terminal_records: BTreeMap<(u32, uuid::Uuid), Value>,
    incomplete_history: Option<String>,
}

/// Builds before the removal of the sandbox could report a denial after launch. The command may
/// have performed work already, so neither rollback nor retry is established.
fn recorded_sandbox_denial_failure() -> ToolFailure {
    let mut failure = ToolFailure::new(
        ToolFailureCode::PermissionDenied,
        "The local executor reported a sandbox denial.",
    )
    .with_completed_execution();
    failure.details = Some(json!({
        "permission_denial": {"source": "executor_sandbox", "scope": "local_process"},
    }));
    failure
}
