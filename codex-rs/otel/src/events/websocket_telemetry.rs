//! Validate whole frames and report only the fixed set of provider timing fields.
mod timing_report;

use crate::metrics::RESPONSES_API_ENGINE_IAPI_TBT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_INFERENCE_TIME_DURATION_METRIC;
use crate::metrics::RESPONSES_API_OVERHEAD_DURATION_METRIC;
use serde::Deserialize;
use serde_json::Number;
use serde_json::Value;
use serde_json::value::RawValue;
use std::borrow::Borrow;
use std::borrow::Cow;
use std::collections::BTreeMap;

const RESPONSES_API_OVERHEAD_FIELD: &str =
    "responses_duration_excl_engine_and_client_tool_time_ms";
const RESPONSES_API_INFERENCE_FIELD: &str = "engine_service_total_ms";
const RESPONSES_API_ENGINE_IAPI_TTFT_FIELD: &str = "engine_iapi_ttft_total_ms";
const RESPONSES_API_ENGINE_SERVICE_TTFT_FIELD: &str = "engine_service_ttft_total_ms";
const RESPONSES_API_ENGINE_IAPI_TBT_FIELD: &str =
    "engine_iapi_tbt_across_engine_calls_ms";
const RESPONSES_API_ENGINE_SERVICE_TBT_FIELD: &str =
    "engine_service_tbt_across_engine_calls_ms";

const RESPONSES_API_TIMING_METRICS: [(&str, &str); 6] = [
    (RESPONSES_API_OVERHEAD_FIELD, RESPONSES_API_OVERHEAD_DURATION_METRIC),
    (RESPONSES_API_INFERENCE_FIELD, RESPONSES_API_INFERENCE_TIME_DURATION_METRIC),
    (RESPONSES_API_ENGINE_IAPI_TTFT_FIELD, RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC),
    (RESPONSES_API_ENGINE_SERVICE_TTFT_FIELD, RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC),
    (RESPONSES_API_ENGINE_IAPI_TBT_FIELD, RESPONSES_API_ENGINE_IAPI_TBT_DURATION_METRIC),
    (RESPONSES_API_ENGINE_SERVICE_TBT_FIELD, RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC),
];

#[derive(Clone, Copy)]
pub(super) enum EventKind {
    Malformed,
    Unknown,
    Known(&'static str),
    ServerTiming,
    Failure(&'static str),
}

impl EventKind {
    fn from_type(kind: &str) -> Self {
        if kind.is_empty() {
            return Self::Malformed;
        }
        match codex_api::known_response_frame_name(kind) {
            Some("responsesapi.websocket_timing") => Self::ServerTiming,
            Some(name @ ("error" | "response.failed" | "response.incomplete")) => Self::Failure(name),
            Some(name) => Self::Known(name),
            None => Self::Unknown,
        }
    }

    pub(super) fn tag(self) -> &'static str {
        match self {
            Self::Malformed => "malformed_event",
            Self::Unknown => "unknown",
            Self::Known(kind) | Self::Failure(kind) => kind,
            Self::ServerTiming => "responsesapi.websocket_timing",
        }
    }

    pub(super) fn succeeded(self) -> bool {
        !matches!(self, Self::Malformed | Self::Failure(_))
    }
}

pub(super) struct Frame {
    pub(super) kind: EventKind,
    pub(super) timing: Option<serde_json::Map<String, Value>>,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            kind: EventKind::Malformed,
            timing: None,
        }
    }
}

#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Key<'a>(#[serde(borrow)] Cow<'a, str>);

impl Borrow<str> for Key<'_> {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// A map keeps the last of repeated keys, as `Value` does. A derived struct would reject them,
/// and would also read a JSON array as its fields. Values are checked for JSON syntax only, so an
/// unpaired surrogate escape in one is not an error. This runs for every frame, and with this few
/// keys an ordered map is faster than a hash map.
type Object<'a> = BTreeMap<Key<'a>, &'a RawValue>;

pub(super) fn parse(text: &str) -> serde_json::Result<Frame> {
    let Ok(frame) = serde_json::from_str::<Object>(text) else {
        // Valid JSON that is not an object is a malformed event, not a parse error.
        serde_json::from_str::<&RawValue>(text)?;
        return Ok(Frame::default());
    };
    let kind = frame
        .get("type")
        .and_then(|raw| serde_json::from_str::<Key>(raw.get()).ok())
        .map_or(EventKind::Malformed, |kind| EventKind::from_type(&kind.0));
    let timing = frame
        .get("timing_metrics")
        .and_then(|raw| serde_json::from_str::<Object>(raw.get()).ok())
        .map(|timing| {
            RESPONSES_API_TIMING_METRICS
                .iter()
                .filter_map(|(field, _)| {
                    let number = serde_json::from_str::<Number>(timing.get(*field)?.get());
                    Some(((*field).to_owned(), number.map_or(Value::Null, Value::Number)))
                })
                .collect()
        });
    Ok(Frame { kind, timing })
}
