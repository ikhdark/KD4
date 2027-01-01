//! On-demand reconciliation. Durable observations are not current control grants.
use super::Session;
use super::rollout_reconstruction::PendingToolRecovery;
use super::rollout_reconstruction::recovery_item_turn;
use crate::unified_exec::process_inventory::ObservationStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;

mod call_arguments;
mod outstanding;
mod pages;
mod process_records;
mod shutdown_corrections;
mod work_graph;

use process_records::DurableOrigin;
use process_records::OperationOutcome;
use process_records::observe_command_record;
use process_records::reconcile;

pub(crate) use codex_conversation::RESUME_STATE_LOCATOR as LOCATOR;
pub(super) use process_records::DurableProcessCache;
use call_arguments::RecordedArgument;
use call_arguments::recorded_call_arguments;
use process_records::ProcessHandles;
use work_graph::WorkGraph;
use outstanding::summarize_outstanding;

const INVALID_IDENTITY: &str =
    "resume_filter identities must be nonempty, at most 512 bytes and contain no control characters; use occurrence from the inventory for a longer call ID";
const INVALID_OCCURRENCE: &str =
    "resume_filter.occurrence requires rollout_item_index and a 64-digit lowercase sha256 from the invocation.";
const INVENTORY_POPULATION: &str =
    "retained durable command lifecycle/process checkpoints and unmatched prior-turn invocations, current process owner, and history/command artifact references; omitted historical records and unrecorded effects remain unknown";
const INVENTORY_CONSISTENCY: &str =
    "non_atomic_point_in_time; no output consumed, content examined, control granted, termination inferred or work restarted";
const INVENTORY_USE: &str =
    "Use original owner-issued handles/capabilities and retained evidence recipes. Missing/stale ownership is not exit, failure, non-execution or permission to retry. Live Code Mode cells are not reconstructed from script text; use their originating exec/wait owner.";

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
            // An overflow page's artifact ID changes even for the same rows.
            // Keep the row digest, coverage and gaps, not the transport links.
            if let Some(pages) = fields.get_mut("pages").and_then(Value::as_object_mut) {
                for group in pages.values_mut().filter_map(Value::as_object_mut) {
                    group.remove("first");
                }
            }
            if filter.is_some_and(ResumeInventoryFilter::has_identity) {
                fields.remove("unfiltered_durable_operations");
            }
        }
        _ => return None,
    }
    Some(json!({"selector":selector, "selection":filter, "view":view}))
}

// The ordinary read_file snapshot, including its summary, must fit in full.
// Overflow uses independently retained pages from the very same observation.
const RESUME_INVENTORY_MAX_BYTES: usize = 8 * 1024 * 1024;

struct InventoryWriter<W> {
    inner: W,
    remaining: usize,
}

impl<W: io::Write> InventoryWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, remaining: RESUME_INVENTORY_MAX_BYTES }
    }

    fn write_json(&mut self, value: &impl serde::Serialize) -> Result<bool, String> {
        match serde_json::to_writer_pretty(&mut *self, value) {
            Ok(()) => Ok(true),
            Err(error) if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) => Ok(false),
            Err(error) => Err(error.to_string()),
        }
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

/// Index distinguishes repeated identical invocations. The digest binds that slot to
/// the full typed call (including unabridged IDs and inputs) and effective turn.
/// A skipped or restored history record must not silently retarget an old lookup.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct InvocationOccurrence {
    rollout_item_index: usize,
    sha256: String,
}

impl InvocationOccurrence {
    pub(super) fn new(index: usize, turn: &str, item: &ResponseItem) -> Self {
        #[expect(clippy::expect_used, reason = "Response items were decoded from JSON")]
        let bytes = serde_json::to_vec(&(index, turn, item)).expect("serializable invocation");
        Self { rollout_item_index: index, sha256: crate::tool_history::sha256(&bytes) }
    }
}

/// Selection is read-only and conjunctive; it never creates a control grant.
#[derive(Clone, Debug, Default, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResumeInventoryFilter {
    pub parent_cell_id: Option<String>,
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurrence: Option<InvocationOccurrence>,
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
                return Err(INVALID_IDENTITY.into());
            }
        }
        if let Some(key) = &self.occurrence
            && (key.sha256.len() != 64
                || !key.sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        {
            return Err(INVALID_OCCURRENCE.into());
        }
        Ok(())
    }

    fn has_identity(&self) -> bool {
        self.parent_cell_id.is_some() || self.call_id.is_some() || self.artifact_id.is_some()
            || self.session_id.is_some() || self.occurrence.is_some()
    }

    fn matches(&self, record: &Value) -> bool {
        // An occurrence names one exact invocation. Its row has no cell, artifact or session of its
        // own, so asking it for them would hide the very row that was named.
        if self.occurrence.is_some() && (self.parent_cell_id.is_some() || self.artifact_id.is_some() || self.session_id.is_some()) {
            return Self { parent_cell_id: None, artifact_id: None, session_id: None, ..self.clone() }.matches(record);
        }
        self.parent_cell_id.as_deref().is_none_or(|id| record["parent_cell_id"].as_str() == Some(id))
            && self.occurrence.as_ref().is_none_or(|key| {
                record["occurrence"]["rollout_item_index"] == key.rollout_item_index
                    && record["occurrence"]["sha256"].as_str() == Some(key.sha256.as_str())
            })
            && self.call_id.as_deref().is_none_or(|id| record["call_id"].as_str() == Some(id)
                || record["parent_call_id"].as_str() == Some(id))
            && self.artifact_id.as_deref().is_none_or(|id| record["raw_output_artifact_id"].as_str() == Some(id))
            && self.session_id.is_none_or(|id| record["session_id"].as_u64() == Some(u64::from(id)))
            && (!self.unresolved_only || (!record["terminal_receipt"].is_object()
                && record["current_status"] != ObservationStatus::Exited.as_str()
                && record["status"] != ObservationStatus::Exited.as_str()))
    }
}

const FINISHED_LEFT_OUT: &str =
    "Operations with a recorded end and readable evidence are only counted here, because all of them would not fit. resume_filter selects any of them.";

/// Whether that took anything out.
fn leave_out_finished(inventory: &mut Value) -> bool {
    let mut left_out = json!({});
    for (group, is_settled) in [
        ("operations", (|row: &Value| row["terminal_receipt"].is_object()) as fn(&Value) -> bool),
        ("retained_evidence", |row: &Value| {
            row["access"] == codex_tool_artifacts::ArtifactAccess::Readable.as_str() && row["identity_matches_record"] != false
        }),
    ] {
        let Some(rows) = inventory[group].as_array_mut() else { continue };
        let before = rows.len();
        rows.retain(|row| !is_settled(row));
        if rows.len() < before {
            left_out[group] = json!(before - rows.len());
        }
    }
    let is_changed = left_out.as_object().is_some_and(|groups| !groups.is_empty());
    if is_changed {
        inventory["left_out"] = json!({"counts": left_out, "meaning": FINISHED_LEFT_OUT});
    }
    is_changed
}

impl Session {
    /// Reuses the durable rollout, process store and artifact recovery owners.
    /// No collectors, interaction gates, process controls or launches are used.
    pub(crate) async fn read_resume_inventory(
        self: &std::sync::Arc<Self>,
        turn: &super::turn_context::TurnContext,
        filter: Option<&ResumeInventoryFilter>,
        origin: &str,
    ) -> Result<String, String> {
        let path = self
            .current_rollout_path()
            .await
            .map_err(|error| error.to_string())?;
        let home = turn.config.codex_home.as_path();
        let active_turn = turn.sub_id.as_str();
        let mut work = filter.is_none().then(WorkGraph::default);
        let mut records = BTreeMap::new();
        let mut corrections = shutdown_corrections::ShutdownCorrections::default();
        let mut pending = PendingToolRecovery::default();
        // Pending call rows have none of these identities; no invocation can
        // match a filter that requests one.
        let mut prior_history = filter.is_none_or(|filter| filter.occurrence.is_some()
            || filter.parent_cell_id.is_none() && filter.artifact_id.is_none() && filter.session_id.is_none());
        let call_filter = filter.and_then(|filter| filter.call_id.as_deref());
        let arguments_filter = filter.filter(|filter| call_filter.is_some() || filter.occurrence.is_some());
        let mut argument_items = Vec::new();
        let mut operation_turns = BTreeMap::new();
        let mut context_turn = None::<String>;
        let mut source_integrity_complete = true;
        let parse_errors = codex_rollout::RolloutRecorder::visit_rollout_history(&path, |index, item| {
            source_integrity_complete = source_integrity_complete
                && codex_rollout::ensure_rollout_source_integrity(std::slice::from_ref(&item)).is_ok();
            observe_command_record(index, &item, &mut records, None, &mut corrections);
            if let Some(graph) = work.as_mut() {
                graph.observe(index, &item, self);
            }
            if prior_history {
                prior_history = recovery_item_turn(&item) != Some(active_turn);
                if prior_history {
                    pending.observe(index, &item, call_filter, ResponseItem::clone);
                }
            }
            if let Some(selection) = arguments_filter {
                match &item {
                    RolloutItem::TurnContext(context) => context_turn = Some(context.turn_id.clone()),
                    RolloutItem::ResponseItem(item) => {
                        if let Some(argument) = RecordedArgument::for_item(index, item, selection, context_turn.as_deref()) {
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
        let unresolved_invocations = pending.into_entries(false)
            .filter(|record| filter.is_none_or(|filter| filter.matches(record)))
            .collect::<Vec<_>>();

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
        // Recover exact arguments only for selected occurrences.
        let call_arguments = arguments_filter
            .map(|filter| {
                recorded_call_arguments(argument_items, &operation_turns, filter, &records, &unresolved_invocations)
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
                filter.occurrence.is_none()
                    && filter.artifact_id.as_deref().is_none_or(|expected| id == expected)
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
            evidence.push(audit);
        }
        let records = records.into_values().collect::<Vec<_>>();
        let mut inventory = json!({
            "kind": "resume_state_inventory", "version": 1,
            "observed_at": chrono::Utc::now().to_rfc3339(),
            "selection": filter, "unfiltered_durable_operations": total_operations,
            "scope": INVENTORY_POPULATION,
            "observation": INVENTORY_CONSISTENCY,
            "rollout_parse_errors": parse_errors, "rollout_parse_complete": parse_errors == 0,
            "history_complete": parse_errors == 0 && source_integrity_complete,
            "counts": {"durable_operations": records.len(),
                "durable_commands": records.iter().filter(|record| record["kind"] == DurableOrigin::Command.kind()).count(),
                "verified_live_handles": owners.iter().filter(|owner| owner["verified_live"] == true).count(),
                "durable_terminal_receipts": records.iter().filter(|record| record["terminal_receipt"].is_object()).count(),
                "unresolved_commands": records.iter().filter(|record| record["outcome"] == OperationOutcome::Unresolved.as_str()).count(),
                "unresolved_invocations": unresolved_invocations.len(), "evidence_references": evidence.len(),
                "current_process_owner": owners.len(), "call_arguments": call_arguments.len()},
            "recovery": INVENTORY_USE,
        });
        // Move the selected rows. Neither the ordinary snapshot nor paging needs
        // another in-memory copy of the potentially oversized population.
        inventory["operations"] = Value::Array(records);
        inventory["current_process_owner"] = Value::Array(owners);
        inventory["retained_evidence"] = Value::Array(evidence);
        inventory["unresolved_invocations"] = Value::Array(unresolved_invocations);
        if !call_arguments.is_empty() {
            inventory["call_arguments"] = Value::Array(call_arguments);
        }
        let mut budget = InventoryWriter::new(io::sink());
        if budget.write_json(&inventory)? {
            summarize_outstanding(filter, total_operations, &mut inventory);
        }
        if let Some(work) = work {
            let (graph, summary) = work.project(self, turn).await;
            inventory["work_graph"] = graph;
            if inventory["outstanding"].is_object() {
                inventory["outstanding"]["work_graph"] = summary;
            }
        }
        // A process can leave the live-owner inventory before a resumed
        // caller observes its exit. Keep recent terminal identities separate
        // from outstanding work and expose their original receipt locations.
        if filter.is_none() && inventory["outstanding"].is_object() {
            let recent = process_records::recent_terminals(&inventory["operations"]);
            if !recent.is_empty() {
                inventory["outstanding"]["recent_terminal_operations"] = Value::Array(recent);
            }
        }
        if inventory["outstanding"].is_object() {
            outstanding::bound_summary(&mut inventory["outstanding"]);
            // Include indentation and duplicated summary fields in the real limit.
            // Optional navigation must not displace a formerly fitting snapshot.
            loop {
                let mut snapshot = InventoryWriter::new(Vec::new());
                if snapshot.write_json(&inventory)? {
                    return String::from_utf8(snapshot.inner).map_err(|error| error.to_string());
                }
                if inventory["outstanding"].as_object_mut()
                    .and_then(|summary| summary.remove("recent_terminal_operations")).is_none()
                {
                    break;
                }
            }
        }
        // Finished work is the bulk of a long session, and what this is asked for is the rest.
        if filter.is_none() && leave_out_finished(&mut inventory) {
            let work_summary = inventory["outstanding"]["work_graph"].take();
            summarize_outstanding(filter, total_operations, &mut inventory);
            inventory["outstanding"]["work_graph"] = work_summary;
            outstanding::bound_summary(&mut inventory["outstanding"]);
            let mut snapshot = InventoryWriter::new(Vec::new());
            if snapshot.write_json(&inventory)? {
                return String::from_utf8(snapshot.inner).map_err(|error| error.to_string());
            }
        }
        pages::freeze(self, origin, inventory).await
    }
}
