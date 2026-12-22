//! Bounded provider diagnostics and token receipt accounting.

use super::FrameKind;
use super::ResponseEnvelope;
use super::ResponsesStreamEvent;
use super::ScopedTokenReceiptLimit;
use super::valid_receipt_identity;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;

#[derive(Deserialize, serde::Serialize)]
pub(super) struct ScopedTokenReceipt {
    version: u64,
    response_id: String,
    evidence_ref: String,
    sequence: u64,
    scope: ScopedTokenScope,
    token_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_counts: Option<[u64; 3]>,
}

// Wire labels cross the public string/JSON telemetry boundary. Keep decoding,
// serialization, and the bounded set admitted into per-attempt evidence together.
macro_rules! observation_labels {
    ($name:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, serde::Serialize)]
        pub enum $name {
            $(#[serde(rename = $label)] $variant,)+
        }

        impl $name {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $label,)+ }
            }

            pub fn from_wire(value: &str) -> Option<Self> {
                match value { $($label => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

observation_labels!(ProviderPhase {
    Created => "created",
    Queued => "queued",
    InProgress => "in_progress",
    Completed => "completed",
    CompletedRejected => "completed_rejected",
    Failed => "failed",
    Incomplete => "incomplete",
    ReasoningStarted => "reasoning_started",
    ReasoningFinished => "reasoning_finished",
    SafetyBuffering => "safety_buffering",
    ScopedOutputTokens => "scoped_output_tokens",
    OutputTokens => "output_tokens",
    ServerTiming => "server_timing",
});

observation_labels!(ReasoningInputStatus {
    Reported => "reported",
    Truncated => "truncated",
    Malformed => "malformed",
    Unavailable => "unavailable",
});

observation_labels!(ScopedTokenScope {
    Text => "text",
    Reasoning => "reasoning",
    Tool => "tool",
    Complete => "complete",
});

pub fn is_service_tier_label(tier: &str) -> bool {
    !tier.is_empty()
        && tier.len() <= 64
        && tier.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

impl ScopedTokenScope {
    pub fn index(self) -> Option<usize> {
        match self {
            Self::Text => Some(0),
            Self::Reasoning => Some(1),
            Self::Tool => Some(2),
            Self::Complete => None,
        }
    }
}

// Only contiguous packets for one admitted response and evidence reference
// can prove increasing progress or complete token coverage.
#[derive(Default)]
pub(super) struct ScopedTokenProgress {
    evidence_ref: Option<String>,
    next_sequence: u64,
    total: u64,
    counts: [u64; 3],
}

impl ScopedTokenProgress {
    pub(super) fn accepts(
        &self,
        packet: &ScopedTokenReceipt,
        owner: &str,
        completed: bool,
        limit: ScopedTokenReceiptLimit,
    ) -> bool {
        packet.response_id == owner
            && valid_receipt_identity(&packet.response_id)
            && valid_receipt_identity(&packet.evidence_ref)
            && packet.version == 1
            && packet.sequence == self.next_sequence
            && self.evidence_ref.as_deref().is_none_or(|reference| reference == packet.evidence_ref)
            && match packet.scope.index() {
                Some(_) => !completed
                    && packet.scope_counts.is_none()
                    && (1..=limit.0.saturating_sub(self.total)).contains(&packet.token_count),
                None => completed && packet.token_count == 0
                    && packet.scope_counts == Some(self.counts),
            }
    }

    pub(super) fn record_progress(&mut self, packet: &ScopedTokenReceipt) -> bool {
        let Some(index) = packet.scope.index() else {
            return false;
        };
        self.evidence_ref.get_or_insert_with(|| packet.evidence_ref.clone());
        self.next_sequence += 1;
        self.total += packet.token_count;
        self.counts[index] += packet.token_count;
        true
    }
}

#[derive(Clone, Copy)]
pub(super) struct TokenObservation {
    pub(super) complete: bool,
    pub(super) text_complete: bool,
    pub(super) text_delta_bytes: u64,
    pub(super) text_final_bytes: u64,
}

impl TokenObservation {
    pub(super) fn stage(&mut self, event: &ResponsesStreamEvent<'_>) -> Option<u64> {
        let receipts = event.output_token_receipts();
        if event.kind == FrameKind::OutputTextDelta
            && let Some(delta) = event.delta.as_ref()
            && !delta.is_empty()
        {
            self.text_complete &= receipts.is_some();
            self.text_delta_bytes = self.text_delta_bytes.saturating_add(delta.len() as u64);
        }
        self.text_complete &= self.text_delta_bytes != u64::MAX;
        if event.kind.as_str().ends_with(".delta") && event.delta.as_ref().is_some_and(|s| !s.is_empty()) {
            self.complete &= receipts.is_some();
        }
        if event.kind == FrameKind::ItemAdded {
            self.complete &= event.item.as_ref().and_then(|v| v.get("type"))
                .and_then(Value::as_str) == Some("message");
        }
        receipts
    }

    pub(super) fn record_final_text(&mut self, item: &ResponseItem) {
        if let ResponseItem::Message { content, .. } = item {
            for part in content {
                if let ContentItem::OutputText { text } = part {
                    self.text_final_bytes = self.text_final_bytes.saturating_add(text.len() as u64);
                }
            }
            self.text_complete &= self.text_final_bytes != u64::MAX;
        }
    }

    pub(super) fn populate_counts(self, observation: &mut crate::telemetry::ProviderObservation) {
        observation.text_token_receipts_complete =
            self.text_complete && self.text_delta_bytes == self.text_final_bytes;
        observation.token_receipts_complete =
            self.complete && observation.text_token_receipts_complete;
        observation.text_delta_bytes = self.text_delta_bytes;
        observation.text_final_bytes = self.text_final_bytes;
    }
}

fn reasoning_input_observation(response: &ResponseEnvelope) -> Value {
    const MAX_TRANSFORMATIONS: usize = 128;
    let label = |value: &Value, limit: usize| {
        value.as_str().is_some_and(|value| {
            !value.is_empty() && value.len() <= limit && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
            })
        })
    };
    let context = match response.reasoning.as_ref() {
        Some(reasoning) if !reasoning.is_object() => serde_json::json!({"status":ReasoningInputStatus::Malformed}),
        Some(reasoning) if reasoning.get("context").is_some_and(|value| label(value, 64)) =>
            serde_json::json!({"status":ReasoningInputStatus::Reported,"value":reasoning["context"]}),
        Some(reasoning) if reasoning.get("context").is_some_and(|value| !value.is_null()) =>
            serde_json::json!({"status":ReasoningInputStatus::Malformed}),
        _ => serde_json::json!({"status":ReasoningInputStatus::Unavailable}),
    };
    let transformations = match response.input_transformations.as_ref() {
        None => serde_json::json!({"status":ReasoningInputStatus::Unavailable}),
        Some(Value::Array(rows)) => {
            let mut observations = Vec::new();
            for row in rows.iter().take(MAX_TRANSFORMATIONS) {
                if !label(&row["id"], 256) || !label(&row["action"], 64)
                    || !label(&row["reason"], 64) || !label(&row["type"], 64)
                {
                    return serde_json::json!({
                        "effective_context":context,"transformations":{"status":ReasoningInputStatus::Malformed}
                    });
                }
                observations.push(serde_json::json!({
                    "id":row["id"],"action":row["action"],"reason":row["reason"],"type":row["type"]
                }));
            }
            let status = if rows.len() > MAX_TRANSFORMATIONS {
                ReasoningInputStatus::Truncated
            } else {
                ReasoningInputStatus::Reported
            };
            serde_json::json!({"status":status,"items":observations})
        }
        Some(_) => serde_json::json!({"status":ReasoningInputStatus::Malformed}),
    };
    serde_json::json!({"effective_context":context,"transformations":transformations})
}

/// Server-reported timing (`timing_metrics` of `responsesapi.websocket_timing`).
/// Keeps only finite numbers, booleans and short labels under safe names, so the
/// receipt stays content-free and bounded; a malformed extension never rejects the
/// response. Field names are the provider's own (for example `engine_service_total_ms`).
const SERVER_TIMING_MAX_FIELDS: usize = 32;

fn parse_server_timing_metrics(value: &Value, incomplete: &mut bool) -> Option<Value> {
    let object = value.as_object()?;
    let safe = |text: &str, extra: &[u8]| {
        !text.is_empty() && text.len() <= 64
            && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || extra.contains(&byte))
    };
    let mut result = serde_json::Map::new();
    for (name, value) in object {
        let keep = safe(name, &[]) && match value {
            // Arbitrary precision preserves the entire spelling, even
            // when the number is small. Bound it like a label.
            Value::Number(number) if number.as_str().len() > 64 => {
                *incomplete = true;
                false
            }
            Value::Number(number) => number.as_f64().is_some_and(f64::is_finite),
            Value::Bool(_) => true,
            Value::String(label) => safe(label, b"-."),
            _ => false,
        };
        if keep {
            if result.len() == SERVER_TIMING_MAX_FIELDS {
                *incomplete = true;
                break;
            }
            result.insert(name.clone(), value.clone());
        }
    }
    (!result.is_empty()).then_some(Value::Object(result))
}

/// Retain only content-free diagnostic fields. Malformed extensions must not
/// reject an otherwise valid model response or invalidate unrelated measurements.
fn parse_prompt_cache_diagnostics(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let label = |value: &Value| {
        value.as_str().is_some_and(|label| {
            !label.is_empty() && label.len() <= 128
                && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    };
    let kind = object.get("type").filter(|value| label(value))?;
    let mut result = serde_json::Map::new();
    result.insert("type".to_owned(), kind.clone());
    if let Some(reason) = object.get("reason").filter(|value| !value.is_null()) {
        if !label(reason) {
            return None;
        }
        result.insert("reason".to_owned(), reason.clone());
    }
    for name in ["cache_missed_tokens", "comparison_reusable_tokens"] {
        if let Some(value) = object.get(name).filter(|value| !value.is_null()) {
            value.as_i64().filter(|count| *count >= 0)?;
            result.insert(name.to_owned(), value.clone());
        }
    }
    if kind.as_str() == Some("cache_miss")
        && (!result.contains_key("reason") || !result.contains_key("cache_missed_tokens"))
    {
        return None;
    }
    Some(Value::Object(result))
}

impl ResponsesStreamEvent<'_> {
    fn output_token_receipts(&self) -> Option<u64> {
        if self.kind != FrameKind::OutputTextDelta {
            return None;
        }
        #[derive(Deserialize)]
        struct Token<'a> {
            #[serde(borrow)]
            token: Cow<'a, str>,
            logprob: f64,
        }
        struct ReceiptVisitor<'a>(&'a str);

        impl<'de> serde::de::Visitor<'de> for ReceiptVisitor<'_> {
            type Value = u64;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded sequence of tokens that matches the text delta")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut entries: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error as _;

                const MAX_LOGPROB_RECEIPTS: u64 = 262_144;
                let mut remaining = self.0;
                let mut count = 0;
                while count < MAX_LOGPROB_RECEIPTS {
                    let Some(token) = entries.next_element::<Token<'de>>()? else {
                        break;
                    };
                    if token.token.is_empty() || !token.logprob.is_finite() {
                        return Err(A::Error::custom("invalid token receipt"));
                    }
                    remaining = remaining
                        .strip_prefix(token.token.as_ref())
                        .ok_or_else(|| A::Error::custom("token receipt does not match text delta"))?;
                    count += 1;
                }
                if count == MAX_LOGPROB_RECEIPTS
                    && entries.next_element::<serde::de::IgnoredAny>()?.is_some()
                {
                    return Err(A::Error::custom("too many token receipts"));
                }
                if count == 0 || !remaining.is_empty() {
                    return Err(A::Error::custom("token receipts do not cover text delta"));
                }
                Ok(count)
            }
        }

        // Malformed optional metadata never rejects text. Check each entry without retaining
        // a vector; the carrier separately bounds bytes (including any single escaped token).
        let mut deserializer = serde_json::Deserializer::from_str(self.logprobs?.get());
        let count = serde::Deserializer::deserialize_seq(
            &mut deserializer,
            ReceiptVisitor(self.delta.as_deref()?),
        )
        .ok()?;
        deserializer.end().ok()?;
        Some(count)
    }

    pub(super) fn provider_observation(
        &self,
        safety_buffering: bool,
        token_receipts: Option<u64>,
    ) -> Option<crate::telemetry::ProviderObservation> {
        // Default streams keep control-only callbacks. Token metadata opts into
        // one content-free receipt callback per admitted batch, before queues.
        let is_reasoning = || self.item.as_ref().and_then(|item| item.get("type"))
            .and_then(Value::as_str) == Some("reasoning");
        let phase = match self.kind {
            FrameKind::InProgress if self.token_receipt.is_some() => ProviderPhase::ScopedOutputTokens,
            FrameKind::OutputTextDelta if token_receipts.is_some() => ProviderPhase::OutputTokens,
            FrameKind::Created => ProviderPhase::Created,
            FrameKind::Queued => ProviderPhase::Queued,
            FrameKind::InProgress => ProviderPhase::InProgress,
            FrameKind::Completed => ProviderPhase::Completed,
            FrameKind::Failed => ProviderPhase::Failed,
            FrameKind::Incomplete => ProviderPhase::Incomplete,
            FrameKind::ItemAdded if is_reasoning() => ProviderPhase::ReasoningStarted,
            FrameKind::ItemDone if is_reasoning() => ProviderPhase::ReasoningFinished,
            FrameKind::ServerTiming => ProviderPhase::ServerTiming,
            _ if safety_buffering => ProviderPhase::SafetyBuffering,
            _ => return None,
        };
        let response = self.response.as_ref();
        let raw_id = response.and_then(|v| v.id.as_ref()).and_then(Value::as_str)
            .or(self.response_id.as_deref());
        let response_id = raw_id.filter(|id| valid_receipt_identity(id));
        let timestamp = |value: Option<&Value>| value.and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 9_007_199_254_740_992.0);
        let created = response.and_then(|v| v.created_at.as_ref());
        let completed = response.and_then(|v| v.completed_at.as_ref());
        let created_at = timestamp(created);
        let completed_at = timestamp(completed);
        let raw_tier = response
            .and_then(|response| response.service_tier.as_ref())
            .filter(|tier| !tier.is_null());
        let response_service_tier = raw_tier.and_then(Value::as_str)
            .filter(|tier| is_service_tier_label(tier));
        let raw_diagnostics = response.filter(|_| phase == ProviderPhase::Completed)
            .and_then(|response| response.prompt_cache_diagnostics.as_ref())
            .filter(|value| !value.is_null());
        let prompt_cache_diagnostics = raw_diagnostics.and_then(parse_prompt_cache_diagnostics);
        let mut incomplete = false;
        let server_timing = self.timing_metrics.as_ref()
            .filter(|_| phase == ProviderPhase::ServerTiming)
            .and_then(|value| parse_server_timing_metrics(value, &mut incomplete));
        Some(crate::telemetry::ProviderObservation {
            // A timing frame without usable metrics stays explicit rather than absent.
            server_timing_invalid: phase == ProviderPhase::ServerTiming && (incomplete || server_timing.is_none()),
            server_timing,
            phase: phase.as_str(), response_id: response_id.map(str::to_owned), created_at, completed_at,
            response_service_tier: response_service_tier.map(str::to_owned),
            response_service_tier_invalid: raw_tier.is_some() && response_service_tier.is_none(),
            prompt_cache_diagnostics_invalid: raw_diagnostics.is_some()
                && prompt_cache_diagnostics.is_none(),
            prompt_cache_diagnostics,
            reasoning_input: response
                .filter(|_| phase == ProviderPhase::Completed && response_id.is_some())
                .map(reasoning_input_observation),
            safety_buffering,
            output_token_receipts: token_receipts,
            token_receipts_complete: false,
            reported_output_tokens: None,
            scoped_token_receipt: None,
            scoped_token_receipt_invalid: false,
            reported_reasoning_tokens: None,
            text_token_receipts_complete: false,
            text_delta_bytes: 0,
            text_final_bytes: 0,
            invalid_source_fields: raw_id.is_some() && response_id.is_none()
                || response.and_then(|v| v.id.as_ref()).is_some_and(|v| !v.is_null() && !v.is_string())
                || created.is_some_and(|v| !v.is_null()) && created_at.is_none()
                || completed.is_some_and(|v| !v.is_null()) && completed_at.is_none(),
        })
    }
}
