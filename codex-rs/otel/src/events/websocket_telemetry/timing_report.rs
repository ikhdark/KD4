//! Reports the provider timing fields of an accepted frame.

use std::time::Duration;

use super::RESPONSES_API_ENGINE_IAPI_TBT_FIELD;
use super::RESPONSES_API_ENGINE_IAPI_TTFT_FIELD;
use super::RESPONSES_API_ENGINE_SERVICE_TBT_FIELD;
use super::RESPONSES_API_ENGINE_SERVICE_TTFT_FIELD;
use super::RESPONSES_API_INFERENCE_FIELD;
use super::RESPONSES_API_OVERHEAD_FIELD;
use super::RESPONSES_API_TIMING_METRICS;
use super::super::emission::log_and_trace_event;
use super::super::emission::log_event;
use super::super::emission::trace_event;
use super::super::session_telemetry::SessionTelemetry;

impl SessionTelemetry {
    pub(in crate::events) fn record_responses_websocket_timing_receipt(
        &self,
        timing: Option<&serde_json::Map<String, serde_json::Value>>,
        logical_request_id: Option<&str>,
    ) {
        let field = |name: &str| {
            let raw = timing.and_then(|value| value.get(name));
            duration_from_ms_value(raw)?;
            raw?.as_f64()
        };
        // Preserve provider definitions and fractional milliseconds. IDs are
        // structured receipt fields, never high-cardinality histogram tags.
        log_and_trace_event!(self,
            common: {
                event.name = "codex.provider_websocket_timing",
                logical_request_id = logical_request_id,
                attempt_correlation = "unknown_provider_frame_has_no_attempt_identity",
                provenance = "provider_reported",
                responses_duration_excl_engine_and_client_tool_time_ms = field(RESPONSES_API_OVERHEAD_FIELD),
                engine_service_total_ms = field(RESPONSES_API_INFERENCE_FIELD),
                engine_iapi_ttft_total_ms = field(RESPONSES_API_ENGINE_IAPI_TTFT_FIELD),
                engine_service_ttft_total_ms = field(RESPONSES_API_ENGINE_SERVICE_TTFT_FIELD),
                engine_iapi_tbt_across_engine_calls_ms = field(RESPONSES_API_ENGINE_IAPI_TBT_FIELD),
                engine_service_tbt_across_engine_calls_ms = field(RESPONSES_API_ENGINE_SERVICE_TBT_FIELD),
            },
            log: {}, trace: {},
        );
    }

    pub(in crate::events) fn record_responses_websocket_timing_metrics(
        &self,
        timing_metrics: Option<&serde_json::Map<String, serde_json::Value>>,
    ) {
        for &(field, metric) in &RESPONSES_API_TIMING_METRICS {
            let value = timing_metrics.and_then(|timing| timing.get(field));
            if let Some(duration) = duration_from_ms_value(value) {
                self.record_duration(metric, duration, &[]);
            }
        }
    }
}

fn duration_from_ms_value(value: Option<&serde_json::Value>) -> Option<Duration> {
    let value = value?;
    let ms = value
        .as_f64()
        .or_else(|| value.as_i64().map(|v| v as f64))
        .or_else(|| value.as_u64().map(|v| v as f64))?;
    if !ms.is_finite() || ms < 0.0 {
        return None;
    }
    // Keep fractional milliseconds; the runtime summary rounds only after summing a window.
    let clamped = ms.min(u64::MAX as f64);
    Some(Duration::from_secs_f64(clamped / 1000.0))
}
