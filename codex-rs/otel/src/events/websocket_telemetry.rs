//! Validate whole frames and report only the fixed set of provider timing fields.
use std::time::Duration;

use super::session_telemetry::SessionTelemetry;
use super::emission::log_and_trace_event;
use super::emission::log_event;
use super::emission::trace_event;
use crate::metrics::RESPONSES_API_ENGINE_IAPI_TBT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_IAPI_TTFT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_SERVICE_TBT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_ENGINE_SERVICE_TTFT_DURATION_METRIC;
use crate::metrics::RESPONSES_API_INFERENCE_TIME_DURATION_METRIC;
use crate::metrics::RESPONSES_API_OVERHEAD_DURATION_METRIC;
use serde::de::DeserializeSeed;
use serde::de::MapAccess;
use serde::de::SeqAccess;
use serde::de::Visitor;
use serde_json::Value;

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
        // Keep the names understood by the Responses stream consumer, plus its
        // diagnostic events. Provider extensions get a single stable tag.
        match kind {
            "" => Self::Malformed,
            "responsesapi.websocket_timing" => Self::ServerTiming,
            "error" => Self::Failure("error"),
            "response.failed" => Self::Failure("response.failed"),
            "response.incomplete" => Self::Failure("response.incomplete"),
            "codex.rate_limits" => Self::Known("codex.rate_limits"),
            "codex.response.metadata" => Self::Known("codex.response.metadata"),
            "response.metadata" => Self::Known("response.metadata"),
            "response.created" => Self::Known("response.created"),
            "response.queued" => Self::Known("response.queued"),
            "response.in_progress" => Self::Known("response.in_progress"),
            "response.compaction.compacting" => Self::Known("response.compaction.compacting"),
            "response.completed" => Self::Known("response.completed"),
            "response.output_item.done" => Self::Known("response.output_item.done"),
            "response.output_item.added" => Self::Known("response.output_item.added"),
            "response.output_text.delta" => Self::Known("response.output_text.delta"),
            "response.refusal.delta" => Self::Known("response.refusal.delta"),
            "response.refusal.done" => Self::Known("response.refusal.done"),
            "response.custom_tool_call_input.delta" => Self::Known("response.custom_tool_call_input.delta"),
            "response.function_call_arguments.delta" => Self::Known("response.function_call_arguments.delta"),
            "response.reasoning_summary_text.delta" => Self::Known("response.reasoning_summary_text.delta"),
            "response.reasoning_summary_text.done" => Self::Known("response.reasoning_summary_text.done"),
            "response.reasoning_text.delta" => Self::Known("response.reasoning_text.delta"),
            "response.reasoning_summary_part.added" => Self::Known("response.reasoning_summary_part.added"),
            _ => Self::Unknown,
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

#[derive(Clone, Copy)]
enum Projection {
    Root,
    Timing,
    EventType,
    Number,
    Ignore,
}

enum Projected {
    Frame(Frame),
    Timing(serde_json::Map<String, Value>),
    EventType(EventKind),
    Number(serde_json::Number),
    Ignored,
}

pub(super) fn parse(text: &str) -> serde_json::Result<Frame> {
    let mut decoder = serde_json::Deserializer::from_str(text);
    let value = Projection::Root.deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(match value {
        Projected::Frame(frame) => frame,
        _ => Frame::default(),
    })
}

impl<'de> DeserializeSeed<'de> for Projection {
    type Value = Projected;

    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<Projected, D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Projection {
    type Value = Projected;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Projected, A::Error> {
        if !matches!(self, Self::Root | Self::Timing) {
            // Only the first key can carry serde_json's tagged number.
            match map.next_key_seed(FieldSelector {
                projection: self,
                first_key: true,
            })? {
                Some(Field::NumberToken) => return map.next_value_seed(NumberToken(self)),
                Some(_) => map.next_value_seed(Self::Ignore)?,
                None => return Ok(Projected::Ignored),
            };
            while map.next_key_seed(DiscardedKey)?.is_some() {
                map.next_value_seed(Self::Ignore)?;
            }
            return Ok(Projected::Ignored);
        }

        let mut frame = Frame::default();
        let mut timing = serde_json::Map::new();
        let mut first_key = true;
        while let Some(field) = map.next_key_seed(FieldSelector {
            projection: self,
            first_key,
        })? {
            first_key = false;
            match field {
                Field::NumberToken => return map.next_value_seed(NumberToken(self)),
                Field::EventType => {
                    frame.kind = match map.next_value_seed(Self::EventType)? {
                        Projected::EventType(kind) => kind,
                        _ => EventKind::Malformed,
                    };
                }
                Field::Timing => {
                    frame.timing = match map.next_value_seed(Self::Timing)? {
                        Projected::Timing(timing) => Some(timing),
                        _ => None,
                    };
                }
                Field::TimingMetric(name) => {
                    let value = match map.next_value_seed(Self::Number)? {
                        Projected::Number(number) => Value::Number(number),
                        _ => Value::Null,
                    };
                    timing.insert(name.to_owned(), value);
                }
                Field::Ignored => {
                    map.next_value_seed(Self::Ignore)?;
                }
            }
        }
        // Assigning each selected field preserves Value's last-duplicate-key
        // semantics, including an invalid type replacing a valid value.
        Ok(match self {
            Self::Root => Projected::Frame(frame),
            Self::Timing => Projected::Timing(timing),
            _ => Projected::Ignored,
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Projected, A::Error> {
        while sequence.next_element_seed(Self::Ignore)?.is_some() {}
        Ok(Projected::Ignored)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Projected, E> {
        Ok(if matches!(self, Self::EventType) {
            Projected::EventType(EventKind::from_type(value))
        } else {
            Projected::Ignored
        })
    }

    fn visit_bool<E: serde::de::Error>(self, _value: bool) -> Result<Projected, E> {
        Ok(Projected::Ignored)
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Projected, E> {
        Ok(if matches!(self, Self::Number) {
            Projected::Number(value.into())
        } else {
            Projected::Ignored
        })
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Projected, E> {
        Ok(if matches!(self, Self::Number) {
            Projected::Number(value.into())
        } else {
            Projected::Ignored
        })
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Projected, E> {
        Ok(if matches!(self, Self::Number) {
            serde_json::Number::from_f64(value).map_or(Projected::Ignored, Projected::Number)
        } else {
            Projected::Ignored
        })
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Projected, E> {
        Ok(Projected::Ignored)
    }
}

enum Field {
    NumberToken,
    EventType,
    Timing,
    TimingMetric(&'static str),
    Ignored,
}

struct FieldSelector {
    projection: Projection,
    first_key: bool,
}

impl<'de> DeserializeSeed<'de> for FieldSelector {
    type Value = Field;

    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<Field, D::Error> {
        decoder.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for FieldSelector {
    type Value = Field;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON object key")
    }

    fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<Field, E> {
        Ok(match (self.projection, key) {
            (Projection::Root, "type") => Field::EventType,
            (Projection::Root, "timing_metrics") => Field::Timing,
            (Projection::Timing, key) => RESPONSES_API_TIMING_METRICS
                .iter()
                .find(|(field, _)| *field == key)
                .map_or(Field::Ignored, |(field, _)| Field::TimingMetric(field)),
            _ => Field::Ignored,
        })
    }

    fn visit_newtype_struct<D: serde::Deserializer<'de>>(
        self,
        decoder: D,
    ) -> Result<Field, D::Error> {
        struct NumberKey;
        impl<'de> Visitor<'de> for NumberKey {
            type Value = Field;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a tagged JSON number key")
            }

            fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<Field, E> {
                if key == "$serde_json::private::Number" {
                    Ok(Field::NumberToken)
                } else {
                    Err(E::invalid_value(serde::de::Unexpected::Str(key), &self))
                }
            }
        }
        // The wrapper, not the spelling of an ordinary key, signals a number.
        if self.first_key {
            decoder.deserialize_str(NumberKey)
        } else {
            Err(serde::de::Error::custom("number tag after an object key"))
        }
    }
}

// Keep strict key decoding: IgnoredAny does not require paired Unicode surrogates.
struct DiscardedKey;

impl<'de> DeserializeSeed<'de> for DiscardedKey {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<(), D::Error> {
        decoder.deserialize_str(self)
    }
}

impl<'de> Visitor<'de> for DiscardedKey {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON object key")
    }

    fn visit_str<E: serde::de::Error>(self, _key: &str) -> Result<(), E> {
        Ok(())
    }
}

struct NumberToken(Projection);

impl<'de> DeserializeSeed<'de> for NumberToken {
    type Value = Projected;

    fn deserialize<D: serde::Deserializer<'de>>(self, decoder: D) -> Result<Projected, D::Error> {
        decoder.deserialize_string(self)
    }
}

impl<'de> Visitor<'de> for NumberToken {
    type Value = Projected;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a string containing a JSON number")
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Projected, E> {
        let number = value.parse::<serde_json::Number>().map_err(E::custom)?;
        Ok(if matches!(self.0, Projection::Number) {
            Projected::Number(number)
        } else {
            Projected::Ignored
        })
    }

    fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Projected, E> {
        // The pinned serde_json from_str decoder borrows ordinary strings
        // (or visits its scratch buffer for escapes). Only its synthetic
        // arbitrary_precision number deserializer owns the already parsed text.
        if matches!(self.0, Projection::Number) {
            self.visit_str(&value)
        } else {
            Ok(Projected::Ignored)
        }
    }
}

impl SessionTelemetry {
    pub(super) fn record_responses_websocket_timing_receipt(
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

    pub(super) fn record_responses_websocket_timing_metrics(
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
