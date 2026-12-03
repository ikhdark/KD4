//! On-demand reconciliation. Durable observations are not current control grants.
use super::Session;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::Arc;

pub(crate) use codex_conversation::RESUME_STATE_LOCATOR as LOCATOR;

// Match the read_file text-snapshot limit. Reject the entire selection rather
// than publishing a snapshot with missing rows or unresolvable exact pointers.
const RESUME_INVENTORY_MAX_BYTES: usize = 8 * 1024 * 1024;

struct InventoryWriter<W> {
    inner: W,
    remaining: usize,
}

impl<W: io::Write> InventoryWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, remaining: RESUME_INVENTORY_MAX_BYTES }
    }

    fn write_json(&mut self, value: &impl serde::Serialize) -> Result<(), String> {
        serde_json::to_writer_pretty(&mut *self, value).map_err(|error| {
            if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
                format!(
                    "Resume inventory incomplete: selection exceeds the {RESUME_INVENTORY_MAX_BYTES}-byte snapshot budget; no inventory snapshot was produced. Narrow the selection with resume_filter."
                )
            } else {
                error.to_string()
            }
        })
    }
}

impl<W: io::Write> io::Write for InventoryWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let written = self.inner.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Selection is read-only and conjunctive; it never creates a control grant.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResumeInventoryFilter {
    pub parent_cell_id: Option<String>,
    pub call_id: Option<String>,
    pub artifact_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u32>,
    #[serde(default)]
    pub unresolved_only: bool,
}

impl ResumeInventoryFilter {
    pub(crate) fn validate(&self) -> Result<(), String> {
        for value in [&self.parent_cell_id, &self.call_id, &self.artifact_id].into_iter().flatten() {
            if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
                return Err("resume_filter identities must be nonempty, at most 512 bytes and contain no control characters".into());
            }
        }
        Ok(())
    }

    fn has_identity(&self) -> bool {
        self.parent_cell_id.is_some() || self.call_id.is_some() || self.artifact_id.is_some()
            || self.session_id.is_some()
    }

    fn matches(&self, record: &Value) -> bool {
        self.parent_cell_id.as_deref().is_none_or(|id| record["parent_cell_id"].as_str() == Some(id))
            && self.call_id.as_deref().is_none_or(|id| record["call_id"].as_str() == Some(id)
                || record["parent_call_id"].as_str() == Some(id))
            && self.artifact_id.as_deref().is_none_or(|id| record["raw_output_artifact_id"].as_str() == Some(id))
            && self.session_id.is_none_or(|id| record["session_id"].as_u64() == Some(u64::from(id)))
            && (!self.unresolved_only || (!record["terminal_receipt"].is_object()
                && record["current_status"] != "exited" && record["status"] != "exited"))
    }
}

fn checkpoint_records(item: &ResponseItem, index: usize, records: &mut BTreeMap<String, Value>) {
    let Some(inventory) = crate::unified_exec::process_inventory::recorded_inventory(item) else {
        return;
    };
    for entry in inventory["entries"].as_array().into_iter().flatten() {
        let Some(id) = entry["session_id"].as_u64() else {
            continue;
        };
        let incarnation = entry["incarnation"].as_str().unwrap_or("unknown");
        let key = format!("checkpoint:{id}:{incarnation}");
        if entry["status"] != "exited"
            && records.get(&key).is_some_and(|record| record["terminal_receipt"].is_object())
        {
            continue;
        }
        records.insert(key, json!({
            "kind": "durable_process_checkpoint", "rollout_item_index": index,
            "session_id": id, "incarnation": entry["incarnation"], "call_id": entry["call_id"],
            "recorded_status": entry["status"],
            "terminal_receipt": (entry["status"] == "exited").then(|| json!({
                "source": "durable_process_checkpoint", "exit_code": entry["exit_code"],
                "raw_output_artifact_id": entry["raw_output_artifact_id"], "output_drained": null,
            })),
            "raw_output_artifact_id": entry["raw_output_artifact_id"],
        }));
    }
}

fn command_records(items: &[RolloutItem]) -> BTreeMap<String, Value> {
    let mut records = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            RolloutItem::ResponseItem(item) => checkpoint_records(item, index, &mut records),
            RolloutItem::Compacted(item) => {
                for item in item.replacement_history.iter().flatten() {
                    checkpoint_records(item, index, &mut records);
                }
            }
            _ => {}
        }
        let item = match item {
            RolloutItem::EventMsg(EventMsg::ItemStarted(event)) => &event.item,
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => &event.item,
            _ => continue,
        };
        let TurnItem::CommandExecution(command) = item else {
            continue;
        };
        let metadata = command.output_metadata.as_ref();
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
            continue;
        }
        records.insert(key, json!({
            "kind": "durable_command", "call_id": command.id,
            "rollout_item_index": index, "execution_id": command.execution_id,
            "parent_call_id": command.parent_call_id, "parent_cell_id": command.parent_cell_id,
            "environment": command.environment,
            "session_id": command.process_id.as_deref().and_then(|id| id.parse::<u32>().ok()),
            "incarnation": metadata.and_then(|metadata| metadata.incarnation.as_deref()),
            "recorded_status": command.status,
            "terminal_receipt": metadata.filter(|metadata| metadata.process_exited).map(|metadata|
                json!({"source": "durable_command_lifecycle", "exit_code": command.exit_code,
                    "output_drained": metadata.output_drained,
                    "search_no_match": metadata.search_no_match,
                    "sandbox_denied": metadata.sandbox_denied,
                    "failure_cause": metadata.failure_cause,
                    "raw_output_artifact_id": metadata.raw_output_artifact_id})).or(previous),
            "raw_output_artifact_id": metadata.and_then(|metadata| metadata.raw_output_artifact_id.as_deref()),
        }));
    }
    records
}

/// Exact recorded arguments of the named call (function or custom tool). Read-only; no control grant.
fn recorded_call_arguments(
    items: &[RolloutItem],
    filter: &ResumeInventoryFilter,
    operations: &BTreeMap<String, Value>,
    unresolved_invocations: &[Value],
    budget: &mut InventoryWriter<io::Sink>,
) -> Result<Vec<Value>, String> {
    use sha2::Digest;
    let Some(call_id) = filter.call_id.as_deref() else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    let mut turn_id = None;
    for (index, item) in items.iter().enumerate() {
        let item = match item {
            RolloutItem::TurnContext(context) => {
                turn_id = context.turn_id.as_deref();
                continue;
            }
            RolloutItem::ResponseItem(item) => item,
            _ => continue,
        };
        let (kind, name, text) = match item {
            ResponseItem::FunctionCall { call_id: id, name, arguments, .. } if id == call_id =>
                ("function_call", name, arguments),
            ResponseItem::CustomToolCall { call_id: id, name, input, .. } if id == call_id =>
                ("custom_tool_call", name, input),
            _ => continue,
        };
        found.push((index, turn_id, kind, name, text));
    }

    // A bare call ID is the exact recovery path even without an inventory row.
    // Additional selectors require a surviving operation or invocation to bind
    // each argument occurrence, rather than revealing every reuse of the ID.
    if filter.parent_cell_id.is_some() || filter.artifact_id.is_some()
        || filter.session_id.is_some() || filter.unresolved_only
    {
        let rollout_index = |record: &Value| {
            usize::try_from(record["rollout_item_index"].as_u64()?).ok()
        };
        let mut selected = unresolved_invocations
            .iter()
            .filter_map(rollout_index)
            .collect::<BTreeSet<_>>();
        for record in operations.values() {
            let Some(index) = rollout_index(record) else { continue };
            let operation_turn = match items.get(index) {
                Some(RolloutItem::EventMsg(EventMsg::ItemStarted(event))) =>
                    Some(event.turn_id.as_str()),
                Some(RolloutItem::EventMsg(EventMsg::ItemCompleted(event))) =>
                    Some(event.turn_id.as_str()),
                // Process checkpoints lack an authoritative originating turn.
                Some(RolloutItem::ResponseItem(_) | RolloutItem::Compacted(_)) => None,
                _ => continue,
            };
            let mut candidates = found.iter().filter(|(call_index, call_turn, ..)| {
                *call_index < index
                    && operation_turn.is_none_or(|turn| *call_turn == Some(turn))
            });
            if let Some((call_index, ..)) = candidates.next()
                && candidates.next().is_none()
            {
                selected.insert(*call_index);
            }
        }
        found.retain(|(index, ..)| selected.contains(index));
    }

    #[derive(serde::Serialize)]
    struct RecordedCallArguments<'a> {
        kind: &'a str,
        rollout_item_index: usize,
        call_id: &'a str,
        name: &'a str,
        bytes: usize,
        sha256: String,
        arguments: &'a str,
    }

    found.into_iter().map(|(index, _, kind, name, text)| {
        let record = RecordedCallArguments {
            kind, rollout_item_index: index, call_id, name, bytes: text.len(),
            sha256: hex::encode(sha2::Sha256::digest(text.as_bytes())),
            arguments: text,
        };
        budget.write_json(&record)?;
        serde_json::to_value(record).map_err(|error| error.to_string())
    }).collect()
}

fn reconcile(record: &mut Value, owners: &[Value]) {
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
        (Some(expected), Some(observed)) if expected == observed => "matched",
        (Some(_), Some(_)) => "stale_incarnation_rejected",
        (None, _) => "recorded_incarnation_unavailable",
        _ => "owner_unavailable",
    };
    record["owner_verification"] = verification.into();
    record["current_status"] = if verification == "matched" {
        owner
            .map(|owner| owner["status"].clone())
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    record["outcome"] = if record["terminal_receipt"].is_object() {
        "durable_terminal_receipt"
    } else if record["current_status"] == "exited" {
        "owner_observed_exit"
    } else if record["current_status"] == "running" {
        "verified_live"
    } else {
        "unresolved"
    }
    .into();
}

pub(crate) struct DurableProcessRecords {
    terminal_records: Vec<Value>,
    incomplete_history: Option<String>,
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
    /// Historical facts only; this never reconstructs control rights.
    /// `Ok(None)` means the evidence was readable and holds no receipt for this
    /// handle; `Err` means there was no matching receipt and the durable
    /// evidence could not be read completely.
    pub(crate) async fn retained_process_result(
        &self,
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Result<Option<Value>, String> {
        if let Some(result) = self.services.command_execution
            .completed_process_result(process_id, incarnation).await
        {
            return Ok(Some(result));
        }
        let Some(records) = self.durable_process_records().await? else {
            return Ok(None);
        };
        records.lookup(process_id, incarnation)
    }

    /// A grouped wait shares this single read/parse instead of reloading the
    /// same durable rollout once for every retired handle. `Ok(None)` means
    /// there is no durable rollout (or none materialized yet); `Err` names the
    /// path, reader or worker failure. A partially parsed snapshot preserves
    /// exact positive receipts, but its lookup cannot establish a clean miss.
    pub(crate) async fn durable_process_records(
        &self,
    ) -> Result<Option<Arc<DurableProcessRecords>>, String> {
        let Some(path) = self.current_rollout_path().await
            .map_err(|error| format!("durable rollout path unavailable: {error}"))?
        else {
            return Ok(None);
        };
        let (items, parse_errors) = match codex_rollout::RolloutRecorder::load_rollout_items(&path).await {
            Ok((items, _, parse_errors)) => (items, parse_errors),
            // A rollout path can be reserved before its file is materialized.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "durable rollout {} could not be read: {error}",
                    path.display()
                ));
            }
        };
        let incomplete_history = (parse_errors != 0).then(|| format!(
            "durable rollout {} is incomplete ({parse_errors} skipped records); no matching receipt was found in readable evidence",
            path.display(),
        ));
        tokio::task::spawn_blocking(move || Arc::new(DurableProcessRecords {
            terminal_records: command_records(&items).into_values()
                .filter(|record| record["terminal_receipt"].is_object()).collect(),
            incomplete_history,
        })).await
            .map(Some)
            .map_err(|error| format!("durable receipt reader task failed: {error}"))
    }

    fn durable_process_result(
        records: &[Value],
        process_id: u32,
        incarnation: uuid::Uuid,
    ) -> Option<Value> {
        let record = records.iter().filter(|record| {
            record["session_id"].as_u64() == Some(u64::from(process_id))
                && record["incarnation"].as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()) == Some(incarnation)
        }).max_by_key(|record| (
            record["terminal_receipt"]["source"] == "durable_command_lifecycle",
            record["rollout_item_index"].as_u64(),
        ))?;
        let receipt = &record["terminal_receipt"];
        let detailed = receipt["source"] == "durable_command_lifecycle";
        let sandbox_denied = receipt["sandbox_denied"] == true;
        let success = (detailed && (sandbox_denied || receipt["exit_code"].is_i64() || receipt["failure_cause"].is_string()))
            .then(|| !sandbox_denied && receipt["failure_cause"].is_null()
            && (receipt["exit_code"] == 0 || receipt["search_no_match"] == true));
        let artifact_id = receipt["raw_output_artifact_id"].clone();
        let mut result = json!({
            "completion_recovered": true, "polled_session_id": process_id,
            "incarnation": incarnation,
            "completion_provenance": {
                "source": receipt["source"], "rollout_item_index": record["rollout_item_index"],
                "call_id": record["call_id"], "execution_id": record["execution_id"],
                "parent_call_id": record["parent_call_id"], "parent_cell_id": record["parent_cell_id"],
            },
            "execution_state": "exited", "process_exited": true,
            "exit_code": receipt["exit_code"], "output_drained": receipt["output_drained"],
            "success": success, "search_no_match": !sandbox_denied && receipt["search_no_match"] == true,
            "error": receipt["failure_cause"], "terminal_facts_available": detailed,
            "output": "", "output_complete": false, "output_reduced": true,
            "raw_output_artifact_retention_limit_hit": null, "retained_artifact_complete": false,
            "raw_output_artifact_id": artifact_id,
            "output_reference": {
                "owner_thread_id": null, "artifact_id": artifact_id,
                "capture_complete": false, "missing_bytes": null, "retained_bytes": null,
                "retrieval_availability": "unknown",
                "missing_bytes_reason": "Historical exit/output-drain evidence does not establish complete retained capture or current artifact availability.",
            },
            "notice": "Durable terminal evidence reused; no live handle was queried. Recover output through the original artifact owner; exit does not prove complete capture or delivery.",
        });
        if sandbox_denied {
            result["tool_failure"] = json!(crate::tools::context::executor_sandbox_denial_failure());
        }
        if let Some(id) = artifact_id.as_str() {
            let recovery = json!({"tool": "read_tool_output", "arguments": {
                "artifact_id": id, "selectors": [{"kind": "tail", "lines": 200, "max_bytes": 4096}]
            }});
            result["output_reference"]["recovery"] = recovery.clone();
            result["recovery"] = recovery;
        } else {
            result.as_object_mut()?.remove("raw_output_artifact_id");
        }
        Some(result)
    }

    /// Reuses the durable rollout, process store and artifact recovery owners.
    /// No collectors, interaction gates, process controls or launches are used.
    pub(crate) async fn read_resume_inventory(
        &self,
        home: &Path,
        active_turn: &str,
        filter: Option<&ResumeInventoryFilter>,
    ) -> Result<String, String> {
        let path = self
            .current_rollout_path()
            .await
            .map_err(|error| error.to_string())?
            .ok_or("resume inventory requires a durable session rollout")?;
        let (items, _, parse_errors) = codex_rollout::RolloutRecorder::load_rollout_items(&path)
            .await
            .map_err(|error| error.to_string())?;
        let active_turn = active_turn.to_string();
        let invocation_filter = filter.cloned();
        let recover_arguments = filter.is_some_and(|filter| filter.call_id.is_some());
        let (mut records, unresolved_invocations, argument_items, mut budget) = tokio::task::spawn_blocking(move || {
            let records = command_records(&items);
            // In-flight calls in this turn still have their original owner.
            // Do not classify the inventory call itself as a lost result.
            let history = super::rollout_reconstruction::history_before_active_turn(&items, &active_turn);
            let mut budget = InventoryWriter::new(io::sink());
            let unresolved = super::rollout_reconstruction::unsettled_tool_recovery_entries(history)
                .filter(|record| invocation_filter.as_ref().is_none_or(|filter| filter.matches(record)))
                .map(|record| {
                    budget.write_json(&record)?;
                    Ok(record)
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok::<_, String>((records, unresolved, recover_arguments.then_some(items), budget))
        }).await.map_err(|error| error.to_string())??;

        // Release each owner before consulting the next. This is explicitly a
        // series of point-in-time observations, not a cross-owner transaction.
        let mut owners = self
            .services
            .unified_exec_manager
            .process_inventory_entries()
            .await;
        for owner in &mut owners {
            if let Some(fields) = owner.as_object_mut() {
                fields.remove("command_preview");
                fields.remove("command_preview_truncated");
            }
            owner["verified_live"] =
                json!(owner["status"] == "running" && owner["incarnation"].is_string());
        }
        for record in records.values_mut() {
            reconcile(record, &owners);
        }
        let total_operations = records.len();
        if let Some(filter) = filter {
            records.retain(|_, record| filter.matches(record));
            owners.retain(|owner| {
                (!filter.unresolved_only || owner["status"] != "exited")
                    && (!filter.has_identity() || filter.matches(owner)
                        || records.values().any(|record| record["session_id"].is_number()
                            && record["session_id"] == owner["session_id"]
                            && record["incarnation"].is_string()
                            && record["incarnation"] == owner["incarnation"]))
            });
        }
        // Charge selected rows before auditing their evidence or assembling the
        // snapshot. Do not charge unrelated rollout history against a narrow filter.
        for row in records.values().chain(owners.iter()) {
            budget.write_json(row)?;
        }
        // S16/AT03: recover the exact original arguments, scoped to the selected rows.
        let call_arguments = filter
            .zip(argument_items)
            .map(|(filter, items)| {
                recorded_call_arguments(&items, filter, &records, &unresolved_invocations, &mut budget)
            })
            .transpose()?
            .unwrap_or_default();
        let history = self.clone_history().await;
        let mut references = history
            .tool_history_state_ref()
            .artifact_references()
            .into_iter()
            .map(|(id, (bytes, sha))| (id, Some((bytes, sha))))
            .collect::<BTreeMap<_, _>>();
        for record in records.values().chain(owners.iter()) {
            if let Some(id) = record["raw_output_artifact_id"].as_str() {
                references.entry(id.to_string()).or_insert(None);
            }
        }
        if let Some(filter) = filter {
            references.retain(|id, _| {
                filter.artifact_id.as_deref().is_none_or(|expected| id == expected)
                    && (filter.artifact_id.is_some() && filter.parent_cell_id.is_none()
                        && filter.call_id.is_none() && filter.session_id.is_none() && !filter.unresolved_only
                        || filter.parent_cell_id.is_none() && filter.session_id.is_none() && !filter.unresolved_only
                            && filter.call_id.as_deref().is_some_and(|call|
                                history.tool_history_state_ref().retention_recovery_obligation(id)
                                    ["origin_call_id"].as_str() == Some(call))
                        || records.values().chain(owners.iter())
                            .any(|record| record["raw_output_artifact_id"].as_str() == Some(id.as_str())))
            });
        }
        let mut evidence = Vec::new();
        for (id, expected) in references {
            let (mut audit, _) =
                crate::tools::command_output_artifact::audit_tool_output_reference(
                    home,
                    &self.thread_id.to_string(),
                    &id,
                    16_384,
                )
                .await;
            audit["recorded_reference"] = history
                .tool_history_state_ref()
                .retention_recovery_obligation(&id);
            audit["identity_matches_record"] = expected
                .map(|(bytes, sha)| {
                    json!(
                        audit["identity"]["canonical_bytes"].as_u64() == Some(bytes)
                            && audit["identity"]["canonical_sha256"].as_str() == Some(sha.as_str())
                    )
                })
                .unwrap_or(Value::Null);
            budget.write_json(&audit)?;
            evidence.push(audit);
        }
        let records = records.into_values().collect::<Vec<_>>();
        let mut inventory = json!({
            "kind": "resume_state_inventory", "version": 1,
            "observed_at": chrono::Utc::now().to_rfc3339(),
            "selection": filter, "unfiltered_durable_operations": total_operations,
            "scope": "retained durable command lifecycle/process checkpoints and unmatched prior-turn invocations, current process owner, and history/command artifact references; omitted historical records and unrecorded effects remain unknown",
            "observation": "non_atomic_point_in_time; no output consumed, content examined, control granted, termination inferred or work restarted",
            "rollout_parse_errors": parse_errors, "rollout_parse_complete": parse_errors == 0,
            "counts": {"durable_operations": records.len(),
                "durable_commands": records.iter().filter(|record| record["kind"] == "durable_command").count(),
                "verified_live_handles": owners.iter().filter(|owner| owner["verified_live"] == true).count(),
                "durable_terminal_receipts": records.iter().filter(|record| record["terminal_receipt"].is_object()).count(),
                "unresolved_commands": records.iter().filter(|record| record["outcome"] == "unresolved").count(),
                "unresolved_invocations": unresolved_invocations.len(), "evidence_references": evidence.len()},
            "operations": records, "current_process_owner": owners,
            "retained_evidence": evidence, "unresolved_invocations": unresolved_invocations,
            "recovery": "Use original owner-issued handles/capabilities and retained evidence recipes. Missing/stale ownership is not exit, failure, non-execution or permission to retry. Live Code Mode cells are not reconstructed from script text; use their originating exec/wait owner.",
        });
        // Keep the complete immutable inventory recoverable, but default to
        // bounded identities and exact pointers, never historical output bodies.
        let operations = inventory["operations"].as_array().into_iter().flatten()
            .enumerate().filter(|(_, record)| filter.is_some() || record["outcome"] != "durable_terminal_receipt")
            .take(32).map(|(index, record)| json!({
                "pointer": format!("/operations/{index}"),
                "call_id": record["call_id"], "session_id": record["session_id"],
                "incarnation": record["incarnation"], "outcome": record["outcome"],
                "owner_verification": record["owner_verification"],
                "parent_cell_id": record["parent_cell_id"],
                "raw_output_artifact_id": record["raw_output_artifact_id"],
                "terminal_receipt": record["terminal_receipt"],
            })).collect::<Vec<_>>();
        let invocations = inventory["unresolved_invocations"].as_array().into_iter().flatten()
            .enumerate().take(32).map(|(index, _)| json!({
                "pointer": format!("/unresolved_invocations/{index}"),
            })).collect::<Vec<_>>();
        let owners = inventory["current_process_owner"].as_array().into_iter().flatten()
            .enumerate().filter(|(_, owner)| owner["status"] != "exited")
            .take(32).map(|(index, owner)| json!({
                "pointer": format!("/current_process_owner/{index}"),
                "session_id": owner["session_id"], "incarnation": owner["incarnation"],
                "status": owner["status"], "shutdown": owner["shutdown"],
                "verified_live": owner["verified_live"],
            })).collect::<Vec<_>>();
        // Outstanding evidence comes from the owners' own state: a reference held
        // by an unfinished operation or live process owner, retention still being
        // written, or an identity that differs from the recorded one. Settled
        // references stay counted and complete at /retained_evidence.
        let held = inventory["operations"].as_array().into_iter().flatten()
            .filter(|record| record["outcome"] != "durable_terminal_receipt")
            .chain(inventory["current_process_owner"].as_array().into_iter().flatten()
                .filter(|owner| owner["status"] != "exited"))
            .filter_map(|record| record["raw_output_artifact_id"].as_str())
            .collect::<std::collections::BTreeSet<_>>();
        // Identity and access only. The recorded obligation repeats fixed
        // coverage text per row (about 560 bytes) and stays at the pointer.
        let evidence = inventory["retained_evidence"].as_array().into_iter().flatten()
            .enumerate().filter(|(_, evidence)| filter.is_some()
                || evidence["access"] == "writing"
                || evidence["identity_matches_record"] == false
                || evidence["artifact_id"].as_str().is_some_and(|id| held.contains(id)))
            .take(32).map(|(index, evidence)| json!({
                "pointer": format!("/retained_evidence/{index}"),
                "artifact_id": evidence["artifact_id"],
                "access": evidence["access"],
                "reference_status": evidence["recorded_reference"]["reference_status"],
                "identity_matches_record": evidence["identity_matches_record"],
            })).collect::<Vec<_>>();
        inventory["outstanding"] = json!({
            "kind": "resume_state_summary", "version": 1,
            "observed_at": inventory["observed_at"], "counts": inventory["counts"],
            "selection": inventory["selection"], "unfiltered_durable_operations": total_operations,
            "observation": inventory["observation"],
            "rollout_parse_complete": inventory["rollout_parse_complete"],
            "operations": operations, "unresolved_invocations": invocations,
            "retained_evidence": evidence,
            "retained_evidence_selection": "unfiltered view lists only references held by an unfinished operation or live owner, still being written, or whose identity differs from the record; counts.evidence_references includes every reference",
            "current_process_owner": owners, "limit_per_group": 32,
            "recovery": "Use read_tool_output on this read's retained artifact with the exact JSON pointers above. For remaining rows use structured selectors over /operations, /unresolved_invocations, /current_process_owner or /retained_evidence; do not reconstruct the inventory to page it. Counts include omitted rows. No new control authority is granted.",
        });
        if !call_arguments.is_empty() {
            inventory["outstanding"]["call_arguments"] = json!(call_arguments.iter().enumerate().take(8)
                .map(|(index, record)| json!({
                    "pointer": format!("/call_arguments/{index}/arguments"),
                    "call_id": record["call_id"], "name": record["name"],
                    "bytes": record["bytes"], "sha256": record["sha256"],
                })).collect::<Vec<_>>());
            inventory["call_arguments"] = Value::Array(call_arguments);
        }
        // Include the envelope, indentation and duplicated summary fields in
        // the actual output limit. The writer never emits an oversized string.
        let mut snapshot = InventoryWriter::new(Vec::new());
        snapshot.write_json(&inventory)?;
        String::from_utf8(snapshot.inner).map_err(|error| error.to_string())
    }
}
