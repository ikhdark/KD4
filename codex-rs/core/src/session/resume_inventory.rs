//! On-demand reconciliation. Durable observations are not current control grants.
use super::Session;
use super::rollout_reconstruction::PendingToolRecovery;
use super::rollout_reconstruction::recovery_item_turn;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io;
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

type ProcessHandles = std::collections::HashSet<(u32, uuid::Uuid)>;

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
) {
    let Some(inventory) = crate::unified_exec::process_inventory::recorded_inventory(item) else {
        return;
    };
    for entry in inventory["entries"].as_array().into_iter().flatten() {
        let Some(id) = entry["session_id"].as_u64() else {
            continue;
        };
        if let Some(handles) = terminal_handles
            && (entry["status"] != "exited"
                || !is_requested_process(
                    handles, u32::try_from(id).ok(), entry["incarnation"].as_str(),
                ))
        {
            continue;
        }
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

fn observe_command_record(
    index: usize,
    item: &RolloutItem,
    records: &mut BTreeMap<String, Value>,
    terminal_handles: Option<&ProcessHandles>,
) {
        match item {
            RolloutItem::ResponseItem(item) => checkpoint_records(item, index, records, terminal_handles),
            RolloutItem::Compacted(item) => {
                for item in &item.replacement_history {
                    checkpoint_records(item, index, records, terminal_handles);
                }
            }
            _ => {}
        }
        let item = match item {
            RolloutItem::EventMsg(EventMsg::ItemStarted(event)) => &event.item,
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) => &event.item,
            _ => return,
        };
        let TurnItem::CommandExecution(command) = item else {
            return;
        };
        let metadata = command.output_metadata.as_ref();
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
                    "outcome":metadata.outcome,
                    "sandbox_denied": metadata.sandbox_denied,
                    "failure_cause": metadata.failure_cause,
                    "raw_output_artifact_id": metadata.raw_output_artifact_id})).or(previous),
            "raw_output_artifact_id": metadata.and_then(|metadata| metadata.raw_output_artifact_id.as_deref()),
        }));
}

struct RecordedArgument {
    index: usize,
    turn_id: Option<String>,
    kind: &'static str,
    name: String,
    text: String,
}

impl RecordedArgument {
    fn for_item(index: usize, item: &ResponseItem, call_id: &str, context: Option<&str>) -> Option<Self> {
        let (kind, name, text) = match item {
            ResponseItem::FunctionCall { call_id: id, name, arguments, .. } if id == call_id =>
                ("function_call", name, arguments),
            ResponseItem::CustomToolCall { call_id: id, name, input, .. } if id == call_id =>
                ("custom_tool_call", name, input),
            _ => return None,
        };
        Some(Self {
            index,
            turn_id: item.turn_id().or(context).map(str::to_owned),
            kind,
            name: name.clone(),
            text: text.clone(),
        })
    }
}

/// Exact recorded arguments of the named call (function or custom tool). Read-only; no control grant.
fn recorded_call_arguments(
    mut found: Vec<RecordedArgument>,
    operation_turns: &BTreeMap<usize, String>,
    filter: &ResumeInventoryFilter,
    operations: &BTreeMap<String, Value>,
    unresolved_invocations: &[Value],
    budget: &mut InventoryWriter<io::Sink>,
) -> Result<Vec<Value>, String> {
    use sha2::Digest;
    let Some(call_id) = filter.call_id.as_deref() else {
        return Ok(Vec::new());
    };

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
            // Process checkpoints lack an authoritative originating turn.
            let operation_turn = operation_turns.get(&index).map(String::as_str);
            let mut candidates = found.iter().filter(|call| {
                call.index < index && operation_turn.is_none_or(|turn| call.turn_id.as_deref() == Some(turn))
            });
            if let Some(call) = candidates.next()
                && candidates.next().is_none()
            {
                selected.insert(call.index);
            }
        }
        found.retain(|call| selected.contains(&call.index));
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

    found.into_iter().map(|RecordedArgument { index, kind, name, text, .. }| {
        let record = RecordedCallArguments {
            kind, rollout_item_index: index, call_id, name: &name, bytes: text.len(),
            sha256: hex::encode(sha2::Sha256::digest(text.as_bytes())),
            arguments: &text,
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

fn durable_process_key(record: &Value) -> Option<(u32, uuid::Uuid)> {
    if !record["terminal_receipt"].is_object() {
        return None;
    }
    Some((
        u32::try_from(record["session_id"].as_u64()?).ok()?,
        uuid::Uuid::parse_str(record["incarnation"].as_str()?).ok()?,
    ))
}

fn durable_process_order(record: &Value) -> (bool, Option<u64>) {
    (
        record["terminal_receipt"]["source"] == "durable_command_lifecycle",
        record["rollout_item_index"].as_u64(),
    )
}

pub(super) struct DurableProcessCache {
    source: codex_rollout::RolloutHistoryVersion,
    dependencies: Arc<[codex_rollout::PayloadDependencyVersion]>,
    handles: ProcessHandles,
    records: Arc<DurableProcessRecords>,
}

pub(crate) struct DurableProcessRecords {
    terminal_records: BTreeMap<(u32, uuid::Uuid), Value>,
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

// Reconstruct from native effects, never proposed edits or model summaries.
// Keep only recent endpoints, not a second copy of the rollout's source bodies.
#[derive(Default)]
struct WorkGraph {
    patches: VecDeque<Value>,
    omitted: usize,
    uncertain: usize,
}

impl WorkGraph {
    fn observe_patch(&mut self, index: usize, item: &RolloutItem) {
        let RolloutItem::EventMsg(EventMsg::ItemCompleted(event)) = item else { return };
        let TurnItem::FileChange(file) = &event.item else { return };
        let Some(effects) = &file.effects else {
            self.uncertain += 1;
            return;
        };
        if !effects.exact {
            self.uncertain += 1;
        }
        let digest = |text: &String| {
            use sha2::Digest;
            hex::encode(sha2::Sha256::digest(text.as_bytes()))
        };
        for (ordinal, edit) in effects.changes.iter().enumerate() {
            if self.patches.len() == 64 {
                self.patches.pop_front();
                self.omitted += 1;
            }
            self.patches.push_back(json!({
                "rollout_item_index": index, "endpoint_index": ordinal,
                "turn_id": event.turn_id, "thread_id": event.thread_id,
                "call_id": file.id, "environment": file.environment,
                "exact_effect_inventory": effects.exact, "path": edit.path,
                "before_sha256": edit.before.as_ref().map(digest),
                "after_sha256": edit.after.as_ref().map(digest),
            }));
        }
    }

    async fn project(
        mut self,
        session: &Session,
        turn: &super::turn_context::TurnContext,
    ) -> (Value, Value) {
        let mut gaps = Vec::new();
        for index in 0..self.patches.len() {
            let current = &self.patches[index];
            let environment = &current["environment"];
            if environment.is_null() {
                continue;
            }
            // A local approval owner is process-scoped. Compare recorded bytes
            // across restarts of this thread without transferring ownership.
            // Other environments still require the exact original registration.
            let local = environment["environmentId"] == codex_exec_server::LOCAL_ENVIRONMENT_ID;
            let previous = (0..index).rev().find(|&i| {
                let prior = &self.patches[i];
                prior["thread_id"] == current["thread_id"]
                    && prior["path"] == current["path"]
                    && (prior["environment"] == *environment
                        || (local && prior["environment"]["environmentId"] == environment["environmentId"]))
            });
            if let Some(previous) = previous {
                let matches = self.patches[previous]["after_sha256"] == current["before_sha256"];
                if !matches {
                    gaps.push(index);
                }
                self.patches[index]["previous_endpoint"] = json!(previous);
                self.patches[index]["recorded_preimage_matches"] = json!(matches);
            }
        }
        let mut summary = json!({
            "pointer": "/work_graph", "recent_endpoints": self.patches.len(),
            "omitted_endpoints": self.omitted, "uncertain_publications": self.uncertain,
            "preimage_gaps": gaps, "plan": null,
            "scope": "Historical endpoint indices only, including superseded work. Check live state; no authorization, attribution across gaps or semantic approval."
        });
        let mut graph = json!({
            "endpoints": self.patches, "preimage_gaps": gaps, "plan": null,
            "scope": "Recent recorded effects in rollout order, not execution order or current source. Null digest means absent. Equal hashes do not establish continuous ownership. Only explicit requirement/validation edges are linked."
        });
        if let Some(mut plan) = session.services.plan_store.execution_snapshot().await {
            super::turn_execution::observe_plan_validation(session, turn, &mut plan).await;
            let open = &plan.obligations.unresolved;
            let validations = plan.validation_receipts.iter().take(64).map(|receipt| {
                let id = &receipt.obligation_id;
                json!({
                    "obligation_id": id, "artifact_id": receipt.artifact_id,
                    "stale": plan.stale_validation_ids.contains(id),
                    "reason": plan.stale_validation_reasons.get(id),
                })
            }).collect::<Vec<_>>();
            graph["plan"] = json!({
                "revision": plan.revision, "validation_count": plan.validation_receipts.len(),
                "validations": validations,
                "open": open.iter().take(64).map(|id| json!({
                    "id": id, "input": plan.original_input_sources.get(id),
                    "changed_dependency": plan.changed_validation_dependencies.contains(id),
                })).collect::<Vec<_>>(),
            });
            summary["plan"] = json!({
                "revision": plan.revision, "unresolved": open.len(),
                "open_ids": open.iter().take(8).collect::<Vec<_>>(),
                "stale": plan.stale_validation_ids.len(),
                "changed_dependencies": plan.changed_validation_dependencies.iter().take(8).collect::<Vec<_>>(),
            });
        }
        (graph, summary)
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
        let observe = |index, item| {
            observe_command_record(index, &item, &mut history_records, Some(terminal_handles));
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
        let detailed = receipt["source"] == "durable_command_lifecycle";
        let sandbox_denied = receipt["sandbox_denied"] == true;
        let success = (detailed && (sandbox_denied || receipt["exit_code"].is_i64() || receipt["failure_cause"].is_string()))
            .then(|| !sandbox_denied && receipt["failure_cause"].is_null()
            && (receipt["exit_code"] == 0 || receipt["search_no_match"] == true
                || (receipt["exit_code"] == 1 && receipt["output_drained"] == true && receipt["outcome"] == "differences_found")));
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
            "outcome":receipt["outcome"],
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
        turn: &super::turn_context::TurnContext,
        filter: Option<&ResumeInventoryFilter>,
    ) -> Result<String, String> {
        let path = self
            .current_rollout_path()
            .await
            .map_err(|error| error.to_string())?;
        let home = turn.config.codex_home.as_path();
        let active_turn = turn.sub_id.as_str();
        let mut work = (filter.is_none() && turn.file_system_sandbox_policy().has_full_disk_read_access())
            .then(WorkGraph::default);
        let mut records = BTreeMap::new();
        let mut pending = PendingToolRecovery::default();
        // Pending call rows have none of these identities; no invocation can
        // match a filter that requests one.
        let mut prior_history = filter.is_none_or(|filter| filter.parent_cell_id.is_none()
            && filter.artifact_id.is_none() && filter.session_id.is_none());
        let call_filter = filter.and_then(|filter| filter.call_id.as_deref());
        let mut argument_items = Vec::new();
        let mut operation_turns = BTreeMap::new();
        let mut context_turn = None::<String>;
        let parse_errors = codex_rollout::RolloutRecorder::visit_rollout_history(&path, |index, item| {
            observe_command_record(index, &item, &mut records, None);
            if let Some(graph) = work.as_mut() {
                graph.observe_patch(index, &item);
            }
            if prior_history {
                prior_history = recovery_item_turn(&item) != Some(active_turn);
                if prior_history {
                    pending.observe(index, &item, call_filter, ResponseItem::clone);
                }
            }
            if let Some(call_id) = call_filter {
                match &item {
                    RolloutItem::TurnContext(context) => context_turn.clone_from(&context.turn_id),
                    RolloutItem::ResponseItem(item) => {
                        if let Some(argument) = RecordedArgument::for_item(index, item, call_id, context_turn.as_deref()) {
                            argument_items.push(argument);
                        }
                    }
                    RolloutItem::EventMsg(EventMsg::ItemStarted(event))
                        if matches!(&event.item, TurnItem::CommandExecution(_)) => {
                            operation_turns.insert(index, event.turn_id.clone());
                        }
                    RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                        if matches!(&event.item, TurnItem::CommandExecution(_)) => {
                            operation_turns.insert(index, event.turn_id.clone());
                        }
                    _ => {}
                }
            }
        }).await.map_err(|error| error.to_string())?;
        let mut budget = InventoryWriter::new(io::sink());
        let unresolved_invocations = pending.into_entries()
            .filter(|record| filter.is_none_or(|filter| filter.matches(record)))
            .map(|record| {
                budget.write_json(&record)?;
                Ok::<_, String>(record)
            })
            .collect::<Result<Vec<_>, _>>()?;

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
            .map(|filter| {
                recorded_call_arguments(argument_items, &operation_turns, filter, &records, &unresolved_invocations, &mut budget)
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
        if let Some(filter) = filter.filter(|filter| filter.has_identity() || filter.unresolved_only) {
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
        if let Some(work) = work {
            let (graph, summary) = work.project(self, turn).await;
            inventory["work_graph"] = graph;
            inventory["outstanding"]["work_graph"] = summary;
        }
        // Include the envelope, indentation and duplicated summary fields in
        // the actual output limit. The writer never emits an oversized string.
        let mut snapshot = InventoryWriter::new(Vec::new());
        snapshot.write_json(&inventory)?;
        String::from_utf8(snapshot.inner).map_err(|error| error.to_string())
    }
}
