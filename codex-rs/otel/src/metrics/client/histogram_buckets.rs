//! Chooses histogram bucket boundaries by metric family.

use crate::metrics::names;

const MILLISECOND_DURATION_BOUNDARIES: &[f64] = &[
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0,
];

// Preserve the existing boundaries for comparable buckets; extend each family
// in the range where the previous histogram lost resolution.
const PHASE_DURATION_BOUNDARIES_MS: &[f64] = &[
    0.0, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0,
    500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0, 10000.0,
];

const OPERATION_DURATION_BOUNDARIES_MS: &[f64] = &[
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0, 15000.0, 30000.0, 60000.0, 120000.0, 300000.0, 600000.0,
];

pub(super) const WIRE_BYTE_BOUNDARIES: &[f64] = &[
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0, 16384.0, 32768.0, 65536.0, 131072.0, 262144.0, 524288.0, 1048576.0, 4194304.0, 16777216.0,
    67108864.0,
];

pub(super) const SECOND_DURATION_BOUNDARIES: &[f64] = &[
    0.0, 0.00001, 0.00005, 0.0001, 0.00025, 0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.075,
    0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0,
];

pub(super) fn millisecond_duration_boundaries(name: &str) -> &'static [f64] {
    match name {
        names::STARTUP_PHASE_DURATION_METRIC
        | names::TOOL_LIFECYCLE_PHASE_DURATION_METRIC => PHASE_DURATION_BOUNDARIES_MS,
        names::API_CALL_DURATION_METRIC
        | names::WEBSOCKET_REQUEST_DURATION_METRIC
        | names::TOOL_CALL_DURATION_METRIC
        | names::TURN_E2E_DURATION_METRIC
        | names::TURN_TTFT_DURATION_METRIC
        | names::TURN_TTFM_DURATION_METRIC
        | names::RESPONSES_API_OVERHEAD_DURATION_METRIC
        | names::RESPONSES_API_INFERENCE_TIME_DURATION_METRIC
        | names::SSE_EVENT_DURATION_METRIC
        | names::WEBSOCKET_EVENT_DURATION_METRIC
        | names::RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC
        | names::RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC
        | names::RESPONSES_API_ENGINE_IAPI_TBT_DURATION_METRIC
        | names::RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC => OPERATION_DURATION_BOUNDARIES_MS,
        _ => MILLISECOND_DURATION_BOUNDARIES,
    }
}
