//! Bounded, content-free structural requests captured before the terminal
//! freeze. A resolved selector does not imply delivery of its source bytes.
use std::sync::Arc;

use codex_protocol::timing::observations::structural::{StructuralObservation, StructuralObserver};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{LIMIT, TurnTimingState};
use crate::tool_dispatch_trace::active_tool_dispatch_timing;

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Request {
    sequence: u64,
    call_id: String,
    execution_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    observed_at_ns: Option<u64>,
    #[serde(flatten)]
    observation: StructuralObservation,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Inventory {
    actual: u64,
    records: Vec<Arc<Request>>,
}

fn bounded(row: &StructuralObservation) -> bool {
    let labels = [
        &row.operation,
        &row.language,
        &row.grammar,
        &row.parser,
        &row.mode,
        &row.cache_rejection,
        &row.limit,
        &row.fallback,
    ];
    let hashes = [
        &row.path_sha256,
        &row.source_sha256,
        &row.resource_id,
        &row.canonical_uri_sha256,
        &row.environment_sha256,
    ];
    labels.into_iter().flatten().all(|label| {
        !label.is_empty()
            && label.len() <= 128
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:@+/".contains(&byte))
    }) && hashes
        .into_iter()
        .flatten()
        .all(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

impl TurnTimingState {
    /// Bind identities at dispatch, never by looking up a possibly recycled
    /// wire ID or the generation current when a worker eventually finishes.
    pub fn structural_observer(self: &Arc<Self>, call_id: &str) -> StructuralObserver {
        let Some(dispatch) = active_tool_dispatch_timing() else {
            return StructuralObserver::default();
        };
        let generation_index = dispatch.sampling_generation_index();
        let execution_id = dispatch.execution_id().0.clone();
        let call_id = (call_id.len() <= 512).then(|| call_id.to_owned());
        let owner = Arc::downgrade(self);
        StructuralObserver::new(move |observation| {
            let Some(owner) = owner.upgrade() else { return };
            let now = owner.clock.sample().time.monotonic_ns;
            let mut state = owner.state();
            if state.completed_snapshot.is_some() {
                return;
            }
            let observed_at_ns = state
                .event_offset_ns(now)
                .and_then(|ns| u64::try_from(ns).ok());
            state.measurements.enabled = true;
            let inventory = &mut state.measurements.structural;
            inventory.actual = inventory.actual.saturating_add(1);
            let Some(call_id) = &call_id else { return };
            if inventory.records.len() >= LIMIT || !bounded(&observation) {
                return;
            }
            inventory.records.push(Arc::new(Request {
                sequence: inventory.actual,
                call_id: call_id.clone(),
                execution_id: execution_id.clone(),
                generation_index,
                observed_at_ns,
                observation,
            }));
        })
    }
}

/// Match read_file's native_read_measurement resource identity even when a
/// failed selector prevents publication of an exact delivery receipt.
pub fn structural_observer_for_source(
    path: &str,
    environment: &str,
    canonical_uri: &str,
) -> StructuralObserver {
    let observer = StructuralObserver::current();
    let scope = json!({"path": path, "environment": environment, "canonical_uri": canonical_uri});
    let resource = serde_json::to_vec(&scope)
        .ok()
        .map(|bytes| hex::encode(Sha256::digest(bytes)));
    let uri = hex::encode(Sha256::digest(canonical_uri.as_bytes()));
    let environment = hex::encode(Sha256::digest(environment.as_bytes()));
    StructuralObserver::new(move |mut row| {
        row.resource_id.clone_from(&resource);
        row.canonical_uri_sha256 = Some(uri.clone());
        row.environment_sha256 = Some(environment.clone());
        observer.record(row);
    })
}

impl super::Capture {
    pub(in crate::turn_timing) fn structural_snapshot(&self) -> Value {
        // On measured turns, an observed empty inventory must remain distinct
        // from a legacy or unmeasured turn without structural instrumentation.
        let inventory = &self.structural;
        let dropped = inventory
            .actual
            .saturating_sub(inventory.records.len() as u64);
        let records = inventory
            .records
            .iter()
            .map(|request| {
                let mut row = json!(request.as_ref());
                if request.observation.resource_id.is_none()
                    && let Some(hash) = request.observation.source_sha256.as_deref()
                    && let Some(resource) =
                        self.operations
                            .read_resource(&request.execution_id, &request.call_id, hash)
                {
                    row["resource_id"] = json!(resource);
                }
                row
            })
            .collect::<Vec<_>>();
        let mut snapshot = json!({
            "schemaVersion": 1,
            "actualCount": inventory.actual,
            "complete": dropped == 0,
            "dropped": dropped,
        });
        snapshot["records"] = Value::Array(records);
        snapshot
    }
}
