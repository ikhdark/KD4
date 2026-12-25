//! Describes the untyped timing evidence for generated schemas.

use std::collections::BTreeMap;

use schemars::JsonSchema;

// Schema views constrain the stable evidence boundary, while native and offline
// producers can continue adding producer-specific extension records.
#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(untagged)]
pub(super) enum TurnTimingMeasurementEvidenceSchema {
    Versioned(TurnTimingMeasurementEvidenceV1Schema),
    // Older archive-only profiles were emitted without an envelope version.
    Archive(TurnTimingLegacyArchiveEvidenceSchema),
    ProcessWait(TurnTimingLegacyProcessWaitEvidenceSchema),
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) struct TurnTimingMeasurementEvidenceV1Schema {
    #[schemars(range(min = 1, max = 1))]
    schema_version: u16,
    causal_identity: Option<TurnTimingEvidenceIdentitySchema>,
    requests: Option<TurnTimingEvidenceInventorySchema<TurnTimingEvidenceRequestSchema>>,
    outputs: Option<TurnTimingEvidenceInventorySchema<BTreeMap<String, serde_json::Value>>>,
    budget_decisions: Option<TurnTimingEvidenceInventorySchema<BTreeMap<String, serde_json::Value>>>,
    tool_timing_overflow: Option<BTreeMap<String, serde_json::Value>>,
    process_wait_attribution: Option<BTreeMap<String, serde_json::Value>>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) struct TurnTimingLegacyArchiveEvidenceSchema {
    schema_version: Option<()>,
    tool_timing_overflow: BTreeMap<String, serde_json::Value>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) struct TurnTimingLegacyProcessWaitEvidenceSchema {
    schema_version: Option<()>,
    process_wait_attribution: BTreeMap<String, serde_json::Value>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct TurnTimingEvidenceIdentitySchema {
    #[schemars(length(min = 1))]
    session: String,
    #[schemars(length(min = 1))]
    turn: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingEvidenceInventorySchema<T> {
    complete: bool,
    actual_count: u64,
    rows: Vec<T>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingEvidenceRequestSchema {
    #[schemars(length(min = 1))]
    sampling_request_id: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
pub(super) struct TurnTimingPerformanceObservationsSchema {
    #[schemars(range(min = 1, max = 1))]
    schema_version: u16,
    #[schemars(length(min = 1))]
    clock_domain_id: Option<String>,
    #[schemars(range(min = 0))]
    observed_through_ms: f64,
    connections: Vec<BTreeMap<String, serde_json::Value>>,
    transport_phases: Vec<BTreeMap<String, serde_json::Value>>,
    resources: Vec<BTreeMap<String, serde_json::Value>>,
    capture: TurnTimingPerformanceCaptureSchema,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingPerformanceCaptureSchema {
    complete: bool,
    dropped_connections: u64,
    dropped_transport_phases: u64,
    resource_sample_available: bool,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
pub(super) struct TurnTimingRecoveryTelemetrySchema {
    #[schemars(range(min = 1, max = 1))]
    schema_version: u16,
    #[schemars(length(min = 1))]
    scope_id: String,
    #[schemars(length(min = 1))]
    clock_id: Option<String>,
    scope_complete: bool,
    actual_request_count: u64,
    counter_saturated: bool,
    attempts: Vec<TurnTimingRecoveryAttemptSchema>,
    events_complete: bool,
    events: Vec<BTreeMap<String, serde_json::Value>>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct TurnTimingRecoveryAttemptSchema {
    #[schemars(length(min = 1))]
    request_id: String,
    #[schemars(length(min = 1))]
    attempt_id: String,
    #[schemars(range(min = 0))]
    start_time: f64,
    input_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    output_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
}
