//! On-demand reconciliation. Durable observations are not current control grants.
use super::Session;
use super::rollout_reconstruction::PendingToolRecovery;
use super::rollout_reconstruction::recovery_item_turn;
use crate::unified_exec::process_inventory::ObservationStatus;
use codex_conversation::tool_history::EvidenceAttribution;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_tool_artifacts::ArtifactAccess;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

mod process_records;
mod shutdown_corrections;

use process_records::DurableOrigin;
use process_records::OperationOutcome;
use process_records::observe_command_record;
use process_records::reconcile;

pub(crate) use codex_conversation::RESUME_STATE_LOCATOR as LOCATOR;

pub(crate) fn inspection(filter: Value) -> Value {
    json!({"tool": "read_file", "arguments": {"path": LOCATOR, "resume_filter": filter}})
}

// Filters are conjunctive. A poll can belong to the failed cell while its
// process belongs to a different launch cell. Keep the lookups independent.
pub(crate) fn include_session_inspections(recovery: &mut Value, ids: impl Iterator<Item = u32>) {
    let sessions = ids.collect::<BTreeSet<_>>();
    if !sessions.is_empty() {
        recovery["inspect_sessions"] = Value::Array(sessions.into_iter()
            .map(|id| inspection(json!({"session_id": id})))
            .collect());
    }
}

/// Only a convergence identity, never byte coverage or proof of freshness.
/// A new inventory snapshot hashes the clock and unrelated operations too.
/// Compare the delivered view for repeated status reads; retain every owner,
/// incarnation, receipt, filter, omission and selected state change.
pub(crate) fn progress_view(identity: &Value, filter: Option<&ResumeInventoryFilter>) -> Option<Value> {
    if !identity["ranges"].as_array()?.is_empty() {
        return None;
    }
    let [row] = identity["values"].as_array()?.as_slice() else { return None };
    let selector = &row["selector"];
    if selector["kind"] != "json_pointer" {
        return None;
    }
    let mut view = row.get("value")?.clone();
    match selector["pointer"].as_str()? {
        "/current_process_owner" if view.is_array() => {}
        "/outstanding" if view["kind"] == "resume_state_summary" && view["version"] == 1 => {
            let fields = view.as_object_mut()?;
            fields.remove("observed_at");
            if filter.is_some_and(ResumeInventoryFilter::has_identity) {
                fields.remove("unfiltered_durable_operations");
            }
        }
        _ => return None,
    }
    Some(json!({"selector":selector, "selection":filter, "view":view}))
}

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
                && record["current_status"] != ObservationStatus::Exited.as_str()
                && record["status"] != ObservationStatus::Exited.as_str()))
    }
}

type ProcessHandles = std::collections::HashSet<(u32, uuid::Uuid)>;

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
                    "obligation_id": id, "artifact_id": receipt.artifact_id(),
                    "worker_proof": receipt.worker_target(),
                    "evidence_scope": match (receipt.artifact_id(),receipt.worker_target()) {
                        (Some(_), None)=>Some(codex_verification::assurance::EvidenceScope::CheckOnly),
                        (None, Some(_))=>Some(codex_verification::assurance::EvidenceScope::SourceAcquisition),
                        _=>None,
                    },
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
        let mut corrections = shutdown_corrections::ShutdownCorrections::default();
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
            observe_command_record(index, &item, &mut records, None, &mut corrections);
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
                json!(owner["status"] == ObservationStatus::Running.as_str() && owner["incarnation"].is_string());
        }
        for record in records.values_mut() {
            corrections.apply(record);
            reconcile(record, &owners);
        }
        let total_operations = records.len();
        if let Some(filter) = filter {
            records.retain(|_, record| filter.matches(record));
            owners.retain(|owner| {
                (!filter.unresolved_only || owner["status"] != ObservationStatus::Exited.as_str())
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
        let mut descendants = None;
        for (id, expected) in references {
            let mut audit = self.audit_history_artifact(home, &id, 16_384, &mut descendants).await;
            audit["recorded_reference"] = history
                .tool_history_state_ref()
                .retention_recovery_obligation(&id);
            let matches = expected.and_then(|(bytes, sha)| {
                super::tool_artifacts::recorded_identity_match(&audit, Some(bytes), Some(&sha))
            });
            audit["identity_matches_record"] = json!(matches);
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
                "durable_commands": records.iter().filter(|record| record["kind"] == DurableOrigin::Command.kind()).count(),
                "verified_live_handles": owners.iter().filter(|owner| owner["verified_live"] == true).count(),
                "durable_terminal_receipts": records.iter().filter(|record| record["terminal_receipt"].is_object()).count(),
                "unresolved_commands": records.iter().filter(|record| record["outcome"] == OperationOutcome::Unresolved.as_str()).count(),
                "unresolved_invocations": unresolved_invocations.len(), "evidence_references": evidence.len()},
            "operations": records, "current_process_owner": owners,
            "retained_evidence": evidence, "unresolved_invocations": unresolved_invocations,
            "recovery": "Use original owner-issued handles/capabilities and retained evidence recipes. Missing/stale ownership is not exit, failure, non-execution or permission to retry. Live Code Mode cells are not reconstructed from script text; use their originating exec/wait owner.",
        });
        // Keep the complete immutable inventory recoverable, but default to
        // bounded identities and exact pointers, never historical output bodies.
        let operations = inventory["operations"].as_array().into_iter().flatten()
            .enumerate().filter(|(_, record)| filter.is_some() || record["outcome"] != OperationOutcome::DurableTerminalReceipt.as_str())
            .take(32).map(|(index, record)| json!({
                "pointer": format!("/operations/{index}"),
                "call_id": record["call_id"], "session_id": record["session_id"],
                "incarnation": record["incarnation"], "outcome": record["outcome"],
                "owner_verification": record["owner_verification"],
                "parent_cell_id": record["parent_cell_id"],
                "raw_output_artifact_id": record["raw_output_artifact_id"],
                "terminal_receipt": record["terminal_receipt"],
                "current_status": record["current_status"],
                "recorded_status": record["recorded_status"],
            })).collect::<Vec<_>>();
        let invocations = inventory["unresolved_invocations"].as_array().into_iter().flatten()
            .enumerate().take(32).map(|(index, _)| json!({
                "pointer": format!("/unresolved_invocations/{index}"),
            })).collect::<Vec<_>>();
        let owners = inventory["current_process_owner"].as_array().into_iter().flatten()
            .enumerate().filter(|(_, owner)| owner["status"] != ObservationStatus::Exited.as_str())
            .take(32).map(|(index, owner)| json!({
                "pointer": format!("/current_process_owner/{index}"),
                "session_id": owner["session_id"], "incarnation": owner["incarnation"],
                "status": owner["status"], "shutdown": owner["shutdown"],
                "verified_live": owner["verified_live"],
            })).collect::<Vec<_>>();
        // Outstanding evidence comes from the owners' own state: a reference held
        // by an unfinished operation or live process owner, retention still being
        // written, or a recorded identity that cannot be confirmed. Settled
        // references stay counted and complete at /retained_evidence.
        let held = inventory["operations"].as_array().into_iter().flatten()
            .filter(|record| record["outcome"] != OperationOutcome::DurableTerminalReceipt.as_str())
            .chain(inventory["current_process_owner"].as_array().into_iter().flatten()
                .filter(|owner| owner["status"] != ObservationStatus::Exited.as_str()))
            .filter_map(|record| record["raw_output_artifact_id"].as_str())
            .collect::<std::collections::BTreeSet<_>>();
        // Identity and access only. The recorded obligation repeats fixed
        // coverage text per row (about 560 bytes) and stays at the pointer.
        let evidence = inventory["retained_evidence"].as_array().into_iter().flatten()
            .enumerate().filter(|(_, evidence)| filter.is_some()
                || evidence["access"] == ArtifactAccess::Writing.as_str()
                || evidence["identity_matches_record"] == false
                || (evidence["identity_matches_record"].is_null()
                    && evidence["recorded_reference"]["reference_status"] == EvidenceAttribution::Recorded.as_str())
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
            "retained_evidence_selection": "unfiltered view lists only references held by an unfinished operation or live owner, still being written, or with an unconfirmed recorded identity; counts.evidence_references includes every reference",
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
        // A process can leave the live-owner inventory before a resumed
        // caller observes its exit. Keep recent terminal identities separate
        // from outstanding work and expose their original receipt locations.
        if filter.is_none() {
            let recent = process_records::recent_terminals(&inventory["operations"]);
            if !recent.is_empty() {
                inventory["outstanding"]["recent_terminal_operations"] = Value::Array(recent);
            }
        }
        // Include the envelope, indentation and duplicated summary fields in
        // the actual output limit. The writer never emits an oversized string.
        let mut snapshot = InventoryWriter::new(Vec::new());
        if let Err(error) = snapshot.write_json(&inventory) {
            // Optional navigation must not displace a formerly fitting snapshot.
            let removed = inventory["outstanding"].as_object_mut()
                .and_then(|summary| summary.remove("recent_terminal_operations"));
            if removed.is_none() {
                return Err(error);
            }
            drop(removed);
            snapshot = InventoryWriter::new(Vec::new());
            snapshot.write_json(&inventory)?;
        }
        String::from_utf8(snapshot.inner).map_err(|error| error.to_string())
    }
}
