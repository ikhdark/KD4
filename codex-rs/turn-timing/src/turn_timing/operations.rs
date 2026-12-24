//! Result-owner inventory. Exact immutable byte reads and observed command
//! revisions are deliberately different qualifications; the latter cannot
//! certify arbitrary external process/environment/workspace state.
use super::*;
use serde_json::{Value, json};

const LIMIT: usize = 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Capture {
    actual: u64,
    validations: Vec<Value>,
    validation_count: u64,
    rows: BTreeMap<String, Value>,
    dropped: u64,
    actual_by_kind: BTreeMap<String, u64>,
    dropped_by_kind: BTreeMap<String, u64>,
}

impl Capture {
    // Independent of result delivery: a yielded command may settle after
    // its original tool result, or before that result reaches this owner.
    pub(super) fn validation(&mut self, call: Option<&str>, duration_ns: u64, exit: Option<i32>) {
        self.validation_count = self.validation_count.saturating_add(1);
        if self.validations.len() < LIMIT {
            self.validations.push(json!({
                "callId":call, "durationNs":duration_ns, "exitCode":exit,
            }));
        }
    }

    pub(super) fn read_resource(&self, execution: &str, call: &str, hash: &str) -> Option<&str> {
        let row = self.rows.get(execution)?;
        if row["kind"] == NativeOperationKind::Read.as_str() && row["callId"] == call && row["contentSha256"] == hash {
            row["resourceId"].as_str()
        } else {
            None
        }
    }

    pub(super) fn snapshot(&self, calls: &[TurnTimingToolCall], nested: &Value) -> Value {
        let mut calls_by_execution = BTreeMap::new();
        for call in calls {
            // An ambiguous identity is not evidence of either endpoint.
            calls_by_execution
                .entry(call.execution_id.0.as_str())
                .and_modify(|entry| *entry = None)
                .or_insert(Some(call));
        }
        let mut releases_by_identity = BTreeMap::new();
        if let Some(nested) = nested["rows"].as_array() {
            for row in nested {
                if let (Some(cell), Some(runtime)) =
                    (row["cellId"].as_str(), row["runtimeCallId"].as_str())
                {
                    releases_by_identity
                        .entry((cell, runtime))
                        .and_modify(|entry| *entry = None)
                        .or_insert_with(|| row["releasedAtMs"].as_u64());
                }
            }
        }

        // Join after collection: direct file deliveries can be settled later
        // than their recovery. Never infer a resource from a digest alone.
        let mut origins = BTreeMap::new();
        for row in self.rows.values() {
            if let Some(id) = row["snapshotArtifactId"].as_str() {
                origins.entry(id).and_modify(|entry| *entry = None).or_insert(Some(row));
            }
        }
        let mut qualified = true;
        let mut reads_qualified = true;
        let mut commands_qualified = true;
        let mut rows = Vec::with_capacity(self.rows.len());
        for (execution, source) in &self.rows {
            let mut row = source.clone();
            if let Some(id) = row["recoveredArtifactId"].as_str()
                && let Some(origin) = origins.get(id).copied().flatten()
                && origin["callId"] == row["originCallId"]
                && origin["sourceThreadId"].is_string()
                && origin["sourceThreadId"] == row["sourceThreadId"]
                && origin["contentSha256"] == row["contentSha256"]
                && origin["contentBytes"] == row["contentBytes"]
            {
                // Only identity is shared. Each page keeps its own extents;
                // no hull across a gap and no inference of whole-file credit.
                row["resourceId"] = origin["resourceId"].clone();
                record_read_identity(&mut row);
            }
            let call = calls_by_execution.get(execution.as_str()).copied().flatten();
            row["startMs"] = json!(call.and_then(|call| call.accepted_at_ms));
            row["endMs"] = json!(call.and_then(|call| {
                if call.source == TurnTimingToolCallSource::Direct {
                    call.delivered_at_ms
                } else {
                    releases_by_identity.get(&(
                        call.parent_cell_id.as_deref()?,
                        call.runtime_tool_call_id.as_deref()?,
                    )).copied().flatten()
                }
            }));
            let outcome = call.and_then(|call| call.outcome.as_deref())
                .and_then(ToolDispatchOutcome::from_wire)
                .and_then(ToolDispatchOutcome::operation);
            row["outcome"] = json!(outcome);
            let kind = row["kind"].as_str().and_then(NativeOperationKind::from_wire);
            let row_qualified = outcome.is_some() && operation_qualified(&row, kind);
            qualified &= row_qualified;
            match kind {
                Some(NativeOperationKind::Read) => reads_qualified &= row_qualified,
                Some(NativeOperationKind::Command) => commands_qualified &= row_qualified,
                None => {}
            }
            rows.push(row);
        }
        let inventory = |kind: NativeOperationKind, qualified: bool| {
            let selected = rows.iter().filter(|row| row["kind"] == kind.as_str()).collect::<Vec<_>>();
            let actual = self.actual_by_kind.get(kind.as_str()).copied().unwrap_or(0);
            let dropped = self.dropped_by_kind.get(kind.as_str()).copied().unwrap_or(0);
            json!({"complete":qualified && dropped == 0 && actual != u64::MAX
                    && actual == selected.len() as u64,
                "actualCount":actual, "droppedRows":dropped, "rows":selected,
                "rangeAccounting":if kind == NativeOperationKind::Read { Some("immutable_ranges_v1") } else { None }})
        };
        let read_inventory = inventory(NativeOperationKind::Read, reads_qualified);
        let command_inventory = inventory(NativeOperationKind::Command, commands_qualified);
        let complete = qualified && self.dropped == 0 && self.actual != u64::MAX
            && self.actual == rows.len() as u64;
        json!({"schemaVersion":2, "complete":complete,
            "actualCount":self.actual, "rows":rows, "droppedRows":self.dropped,
            "readInventory":read_inventory, "commandInventory":command_inventory,
            "executedValidations":{
                "scope":"observed validation process exits before snapshot; not semantic acceptance",
                "actualCount":self.validation_count,
                "complete":self.validations.len() as u64 == self.validation_count,
                "rows":self.validations,
            },
            "scope":"native_command_launch_calls_and_immutable_snapshot_read_deliveries; not process child census",
            "unavailableReason":if complete { None } else { Some("exact_command_state_or_complete_immutable_read_extent_not_recorded") }})
    }
}

fn record_read_identity(row: &mut Value) {
    let identity = json!([row["resourceId"], row["contentSha256"], row["contentBytes"]]);
    row["inputStateSha256"] = json!(hex::encode(Sha256::digest(identity.to_string().as_bytes())));
}

fn operation_qualified(row: &Value, kind: Option<NativeOperationKind>) -> bool {
    let endpoints = row["startMs"]
        .as_u64()
        .zip(row["endMs"].as_u64())
        .is_some_and(|(start, end)| start <= end);
    endpoints && row["inputStateSha256"].is_string()
        && match kind {
            Some(NativeOperationKind::Read) => {
                // Empty is a known zero-byte delivery. Keep independent ranges
                // intact; the legacy scalar extent is only for a single range.
                row["resourceId"].is_string() && row["contentSha256"].is_string()
                    && row["contentBytes"].as_u64().is_some_and(|size| {
                        row["ranges"].as_array().is_some_and(|ranges| {
                            ranges.len() <= 8192 && ranges.iter().all(|range| {
                                range.as_array().is_some_and(|span| match span.as_slice() {
                                    [start, end] => start.as_u64().zip(end.as_u64())
                                        .is_some_and(|(start, end)| start <= end && end <= size),
                                    _ => false,
                                })
                            })
                        })
                    })
            }
            Some(NativeOperationKind::Command) => row["commandSha256"].is_string(),
            None => false,
        }
}

impl TurnTimingState {
    pub fn record_native_operation(
        &self,
        execution: &str,
        call: &str,
        kind: &str,
        receipt: Option<Value>,
        history: Option<Value>,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let capture = &mut state.measurements.operations;
        capture.actual = capture.actual.saturating_add(1);
        let count = capture.actual_by_kind.entry(kind.to_owned()).or_default();
        *count = count.saturating_add(1);
        if capture.rows.len() >= LIMIT || capture.rows.contains_key(execution) {
            capture.dropped = capture.dropped.saturating_add(1);
            let dropped = capture.dropped_by_kind.entry(kind.to_owned()).or_default();
            *dropped = dropped.saturating_add(1);
            return;
        }
        let mut row = json!({"executionId":execution, "operationId":execution, "callId":call,
            "kind":kind, "retryOf":null});
        if let Some(receipt) = receipt.filter(|_| kind == NativeOperationKind::Read.as_str()) {
            for key in [
                "resourceId",
                "contentSha256",
                "contentBytes",
                "ranges",
                "basis",
                "selectionComplete",
                "snapshotArtifactId",
                "recoveredArtifactId",
                "originCallId",
            ] {
                if let Some(value) = receipt.get(key) {
                    row[key] = value.clone();
                }
            }
            record_read_identity(&mut row);
            if let Some(ranges) = receipt["ranges"]
                .as_array()
                .filter(|ranges| ranges.len() == 1)
                && let (Some(start), Some(end)) = (ranges[0][0].as_u64(), ranges[0][1].as_u64())
                && let Some(length) = end.checked_sub(start)
            {
                row["offsetBytes"] = json!(start);
                row["lengthBytes"] = json!(length);
            }
        }
        if let Some(history) = history {
            let instance = &history["instance"];
            if instance["call_id"] == call
                && (row["snapshotArtifactId"].is_string() || row["recoveredArtifactId"].is_string())
            {
                row["sourceThreadId"] = instance["thread_id"].clone();
            }
            row["effectiveInputKnown"] = instance["effective_input_known"].clone();
            row["observedInputSha256"] = instance["input_revision"].clone();
            row["observedStateSha256"] = instance["observed_state_revision"].clone();
            row["configurationSha256"] = instance["configuration_revision"].clone();
            row["stateCoverage"] = history["state_coverage"].clone();
            // This is an owner-observed repeat candidate, not proof the
            // external state stayed unchanged or an effects-safe retry.
            let previous = &history["last_unsuccessful_attempt"];
            if instance["effective_input_known"] == true
                && previous["same_observed_state"] == true
                && instance["thread_id"] == previous["thread_id"]
                && instance["turn_id"] == previous["turn_id"]
                && instance["strategy"] == previous["strategy"]
                && instance["input_revision"].is_string()
                && instance["input_revision"] == previous["parameters_revision"]
                && let Some(previous_call) = previous["call_id"].as_str()
                && previous_call != call
            {
                row["observedPreviousUnsuccessfulCallId"] = json!(previous_call);
            }
        }
        capture.rows.insert(execution.to_owned(), row);
    }
}
