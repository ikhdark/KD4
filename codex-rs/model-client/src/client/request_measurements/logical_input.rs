//! Measure full logical input from retained items or their exact encoded representation.

use std::io::Write;
use std::sync::Arc;

use codex_api::ResponsesApiRequest;
use codex_conversation::context::PromptContextBreakdown;
use codex_conversation::context::PromptContextCategory;
use codex_conversation::context::PromptProvenanceSidecar;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ProviderItem;
use codex_protocol::models::ResponseItem;
use codex_utils_string::approx_tokens_from_byte_count;
use tokio_util::sync::CancellationToken;

use crate::client::logical_context_hash::LOGICAL_PROMPT_FRAMING_BYTES;
use crate::client::logical_context_hash::LOGICAL_PROMPT_HEAD;
use crate::client::logical_context_hash::LOGICAL_PROMPT_SEPARATOR;
use crate::client::logical_context_hash::LOGICAL_PROMPT_TAIL;
use super::ModelRequestMeasurements;
use super::encoding::{
    CancellableWriter, EncodedRequestFields, MEASUREMENT_CHUNK_BYTES,
    ensure_measurement_not_cancelled, serialize_cancellable, serialized_digest,
    serialized_len_cancellable,
};
use super::tool_schemas::measure_input_tool_schemas;

fn embedded_base_index(request: &ResponsesApiRequest, base: &str) -> Option<usize> {
    if base.is_empty() {
        return None;
    }
    request
        .input
        .prepended_items()
        .iter()
        .position(|item| {
            matches!(item, ResponseItem::Message { role, content, .. }
                if role == "developer" && matches!(content.as_slice(),
                    [ContentItem::InputText { text }] if text == base))
        })
        .map(|index| request.input.prepended_wire_index(index))
}

/// Measurement-only cache, with one immutable logical input and its compact
/// per-item summaries. A late job cannot replace a newer request's baseline.
#[derive(Default)]
pub(in crate::client) struct LogicalInputMeasurementCache {
    previous: Arc<std::sync::Mutex<Option<CachedLogicalInput>>>,
    sequence: u64,
}

struct CachedLogicalInput {
    sequence: u64,
    input: codex_api::ResponsesInput,
    items: Arc<[LogicalItemMeasurement]>,
}

#[derive(Clone, Copy)]
struct LogicalItemMeasurement {
    bytes: usize,
    digest: [u8; 32],
    has_image_marker: bool,
    // None means no image-bearing estimate has needed this item. An invalid
    // fragment is cached separately: the complete tuple would also fall back
    // to its original byte count, e.g. at serde's nesting limit.
    image_part: Option<Result<ImageAwarePromptPart, ()>>,
}

#[derive(Clone, Copy)]
struct ImageAwarePromptPart {
    canonical_bytes: usize,
    image_tokens: u64,
}

pub(in crate::client) struct LogicalInputMeasurementTicket {
    previous: std::sync::Weak<std::sync::Mutex<Option<CachedLogicalInput>>>,
    sequence: u64,
}

impl LogicalInputMeasurementCache {
    pub(in crate::client) fn begin(&mut self) -> LogicalInputMeasurementTicket {
        self.sequence = self.sequence.saturating_add(1);
        LogicalInputMeasurementTicket {
            previous: Arc::downgrade(&self.previous),
            sequence: self.sequence,
        }
    }
}

impl LogicalInputMeasurementTicket {
    fn measure(
        &self,
        input: &codex_api::ResponsesInput,
        envelope_has_image_marker: bool,
        cancellation: Option<&CancellationToken>,
    ) -> serde_json::Result<Arc<[LogicalItemMeasurement]>> {
        let owner = self.previous.upgrade();
        let previous = owner.as_ref().and_then(|owner| {
            let cache = owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.as_ref().filter(|entry| entry.sequence < self.sequence)
                .map(|entry| (entry.input.clone(), Arc::clone(&entry.items)))
        });
        let mut measurements = Vec::with_capacity(input.len());
        if let Some((before, items)) = &previous {
            for ((before, after), summary) in before.iter().zip(input.iter()).zip(items.iter()) {
                ensure_measurement_not_cancelled(cancellation)?;
                if !crate::client::logical_context_hash::same_serialized_item(before, after) {
                    break;
                }
                measurements.push(*summary);
            }
        }
        let mut needs_image_parts =
            envelope_has_image_marker || measurements.iter().any(|item| item.has_image_marker);
        let mut scratch = Vec::new();
        for item in input.iter().skip(measurements.len()) {
            let encoded = serialize_cancellable(&ProviderItem(item), cancellation)?;
            let has_image_marker = serialized_contains_image_marker(&encoded, cancellation)?;
            needs_image_parts |= has_image_marker;
            measurements.push(LogicalItemMeasurement {
                bytes: encoded.len(),
                digest: serialized_digest(&encoded, cancellation)?,
                has_image_marker,
                image_part: if needs_image_parts {
                    Some(measure_image_part(
                        &encoded,
                        PromptPartPosition::InputItem,
                        &mut scratch,
                        cancellation,
                    )?)
                } else {
                    None
                },
            });
        }
        if needs_image_parts {
            // An image can first appear after a text-only prefix. Backfill
            // those items once; subsequent requests reuse these summaries.
            for (item, summary) in input.iter().zip(&mut measurements) {
                ensure_measurement_not_cancelled(cancellation)?;
                if summary.image_part.is_none() {
                    let encoded = serialize_cancellable(&ProviderItem(item), cancellation)?;
                    summary.image_part = Some(measure_image_part(
                        &encoded,
                        PromptPartPosition::InputItem,
                        &mut scratch,
                        cancellation,
                    )?);
                }
            }
        }
        let measurements: Arc<[LogicalItemMeasurement]> = measurements.into();
        ensure_measurement_not_cancelled(cancellation)?;
        if let Some(owner) = owner {
            let retained_bytes = measurements.iter().fold(0usize, |bytes, item| bytes.saturating_add(item.bytes));
            let old = {
                let mut cache = owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if cache.as_ref().is_none_or(|entry| entry.sequence < self.sequence) {
                    // Keep the sequence even if the input is too large to
                    // retain, so a late older attempt cannot restore a baseline.
                    cache.replace(if input.len() <= 16_384 && retained_bytes <= 32 * 1024 * 1024 {
                        CachedLogicalInput {
                            sequence: self.sequence,
                            input: input.clone(),
                            items: Arc::clone(&measurements),
                        }
                    } else {
                        CachedLogicalInput {
                            sequence: self.sequence,
                            input: codex_api::ResponsesInput::default(),
                            items: Arc::from([]),
                        }
                    })
                } else {
                    None
                }
            };
            drop(old);
        }
        Ok(measurements)
    }
}

fn serialized_contains_image_marker(
    bytes: &[u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<bool> {
    const IMAGE_MARKER: &[u8] = b"\"input_image\"";
    for start in (0..bytes.len()).step_by(MEASUREMENT_CHUNK_BYTES) {
        ensure_measurement_not_cancelled(cancellation)?;
        let end = start.saturating_add(MEASUREMENT_CHUNK_BYTES + IMAGE_MARKER.len() - 1)
            .min(bytes.len());
        if bytes[start..end].windows(IMAGE_MARKER.len()).any(|part| part == IMAGE_MARKER) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Clone, Copy)]
enum PromptPartPosition {
    InputItem,
    EnvelopeField,
}

fn measure_image_part(
    encoded: &[u8],
    position: PromptPartPosition,
    scratch: &mut Vec<u8>,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<Result<ImageAwarePromptPart, ()>> {
    let (open, close, pointer): (&[u8], &[u8], &str) = match position {
        PromptPartPosition::InputItem => (b"[[", b"]]", "/0/0"),
        PromptPartPosition::EnvelopeField => (b"[", b"]", "/0"),
    };
    // Preserve the original tuple's serde depth budget. The synthetic arrays
    // contain one field/item and are never counted as part of the fragment.
    scratch.clear();
    let mut writer = CancellableWriter::new(&mut *scratch, cancellation);
    writer
        .write_all(open)
        .and_then(|()| writer.write_all(encoded))
        .and_then(|()| writer.write_all(close))
        .map_err(serde_json::Error::io)?;
    let parsed = serde_json::from_slice::<serde_json::Value>(scratch);
    ensure_measurement_not_cancelled(cancellation)?;
    let Ok(mut value) = parsed else {
        return Ok(Err(()));
    };
    let Some(part) = value.pointer_mut(pointer) else {
        return Ok(Err(()));
    };
    let image_tokens = codex_conversation::context::strip_prompt_image_urls(part);
    let canonical_bytes = usize::try_from(serialized_len_cancellable(part, cancellation)?)
        .unwrap_or(usize::MAX);
    Ok(Ok(ImageAwarePromptPart {
        canonical_bytes,
        image_tokens,
    }))
}

fn independent_logical_prompt_estimate(
    text: &[u8],
    input_bytes: usize,
    items: &[LogicalItemMeasurement],
    text_has_image_marker: bool,
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<u64> {
    let ordinary_bytes = LOGICAL_PROMPT_FRAMING_BYTES
        .saturating_add(input_bytes)
        .saturating_add(text.len());
    let ordinary = approx_tokens_from_byte_count(ordinary_bytes);
    if !text_has_image_marker && !items.iter().any(|item| item.has_image_marker) {
        return Ok(ordinary);
    }

    // Count the tuple and input delimiters once and round after summing all
    // canonical bytes. Images contribute independently rounded budgets.
    let mut canonical_bytes = LOGICAL_PROMPT_FRAMING_BYTES
        .saturating_add(2)
        .saturating_add(items.len().saturating_sub(1));
    let mut image_tokens = 0u64;
    for item in items {
        ensure_measurement_not_cancelled(cancellation)?;
        let Some(Ok(part)) = item.image_part else {
            return Ok(ordinary);
        };
        canonical_bytes = canonical_bytes.saturating_add(part.canonical_bytes);
        image_tokens = image_tokens.saturating_add(part.image_tokens);
    }
    let mut scratch = Vec::new();
    let Ok(part) = measure_image_part(
        text,
        PromptPartPosition::EnvelopeField,
        &mut scratch,
        cancellation,
    )? else {
        return Ok(ordinary);
    };
    canonical_bytes = canonical_bytes.saturating_add(part.canonical_bytes);
    image_tokens = image_tokens.saturating_add(part.image_tokens);
    if image_tokens == 0 {
        return Ok(ordinary);
    }
    Ok(approx_tokens_from_byte_count(canonical_bytes).saturating_add(image_tokens))
}

fn independent_encoded_prompt_estimate(
    input: &[u8],
    text: &[u8],
    cancellation: Option<&CancellationToken>,
) -> serde_json::Result<u64> {
    // Only build the independent tuple when the image-aware estimator may
    // inspect its JSON. The fixed framing keeps the Lite estimate comparable.
    if !serialized_contains_image_marker(input, cancellation)?
        && !serialized_contains_image_marker(text, cancellation)?
    {
        let bytes = LOGICAL_PROMPT_FRAMING_BYTES
            .saturating_add(input.len())
            .saturating_add(text.len());
        return Ok(approx_tokens_from_byte_count(bytes));
    }
    let mut tuple = CancellableWriter::new(Vec::new(), cancellation);
    for part in [
        LOGICAL_PROMPT_HEAD,
        input,
        LOGICAL_PROMPT_SEPARATOR,
        text,
        LOGICAL_PROMPT_TAIL,
    ] {
        tuple.write_all(part).map_err(serde_json::Error::io)?;
    }
    ensure_measurement_not_cancelled(cancellation)?;
    Ok(codex_conversation::context::content_aware_serialized_tokens(&tuple.inner))
}

// A full WebSocket frame still includes transport-only fields (type, trace
// and send metadata). Count the same logical envelope for full and delta
// dispatches, reusing the measured input rather than serializing it again.
fn logical_request_len(
    request: &ResponsesApiRequest,
    input_bytes: usize,
    cancellation: Option<&CancellationToken>,
    known_len: Option<u64>,
) -> serde_json::Result<u64> {
    if let Some(bytes) = known_len {
        return Ok(bytes);
    }
    let envelope = ResponsesApiRequest {
        input: codex_api::ResponsesInput::default(),
        ..request.clone()
    };
    Ok(serialized_len_cancellable(&envelope, cancellation)?
        .saturating_sub(2) // Remove the empty input array.
        .saturating_add(u64::try_from(input_bytes).unwrap_or(u64::MAX)))
}

impl ModelRequestMeasurements {
    pub(super) fn for_responses_request_cancellable(
        request: &ResponsesApiRequest,
        provenance: &PromptProvenanceSidecar,
        base_instructions: &str,
        cancellation: Option<&CancellationToken>,
        logical_request_bytes: Option<u64>,
        logical_input_measurements: &LogicalInputMeasurementTicket,
    ) -> serde_json::Result<Self> {
        ensure_measurement_not_cancelled(cancellation)?;
        let text = serialize_cancellable(&request.text, cancellation)?;
        let text_has_image_marker = serialized_contains_image_marker(&text, cancellation)?;
        let item_measurements =
            logical_input_measurements.measure(&request.input, text_has_image_marker, cancellation)?;
        // Compact JSON array syntax: brackets plus one comma between items.
        let input_bytes = item_measurements.iter()
            .fold(2usize.saturating_add(item_measurements.len().saturating_sub(1)), |bytes, item| {
                bytes.saturating_add(item.bytes)
            });
        let logical_request_bytes =
            logical_request_len(request, input_bytes, cancellation, logical_request_bytes)?;
        ensure_measurement_not_cancelled(cancellation)?;
        let items = request.input.iter().collect::<Vec<_>>();
        let mut context = PromptContextBreakdown::from_response_items_with_checkpoint(
            &items,
            provenance,
            embedded_base_index(request, base_instructions),
            &|| ensure_measurement_not_cancelled(cancellation),
        )?;
        ensure_measurement_not_cancelled(cancellation)?;
        let tool_schema_breakdown = measure_input_tool_schemas(&request.input, None, cancellation)?;
        if request.text.is_some() {
            context.record_serialized(PromptContextCategory::OtherInjected, &text);
        }
        Self::from_context(
            logical_request_bytes,
            independent_logical_prompt_estimate(
                &text,
                input_bytes,
                &item_measurements,
                text_has_image_marker,
                cancellation,
            )?,
            context,
            tool_schema_breakdown,
            item_measurements.iter().map(|item| item.digest).collect(),
        )
    }

    pub(super) fn for_responses_request_from_encoded_cancellable(
        request: &ResponsesApiRequest,
        provenance: &PromptProvenanceSidecar,
        base_instructions: &str,
        cancellation: Option<&CancellationToken>,
        fields: &EncodedRequestFields<'_>,
        input: &[&[u8]],
        logical_request_bytes: Option<u64>,
    ) -> serde_json::Result<Self> {
        fn field_bytes<'a>(fields: &EncodedRequestFields<'a>, field: &str) -> Option<&'a [u8]> {
            fields.get(field).copied()
        }
        fn missing_field(field: &str) -> serde_json::Error {
            serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("encoded request omitted logical {field}"),
            ))
        }

        ensure_measurement_not_cancelled(cancellation)?;
        let input_bytes = field_bytes(fields, "input").ok_or_else(|| missing_field("input"))?;
        if input.len() != request.input.len() {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "encoded full request does not match the logical input",
            )));
        }
        let embedded_base_index = embedded_base_index(request, base_instructions);
        let items = request.input.iter().collect::<Vec<_>>();
        let mut context = PromptContextBreakdown::from_serialized_response_slices_with_checkpoint(
            &items,
            input,
            provenance,
            embedded_base_index,
            &|| ensure_measurement_not_cancelled(cancellation),
        )?;
        ensure_measurement_not_cancelled(cancellation)?;
        let tool_schema_breakdown =
            measure_input_tool_schemas(&request.input, Some(input), cancellation)?;
        let text = field_bytes(fields, "text");
        if request.text.is_some() {
            context.record_serialized(
                PromptContextCategory::OtherInjected,
                text.ok_or_else(|| missing_field("text"))?,
            );
        }
        let full_prompt_estimated_tokens = independent_encoded_prompt_estimate(
            input_bytes,
            text.unwrap_or(b"null"),
            cancellation,
        )?;
        let input_item_digests = input
            .iter()
            .map(|item| serialized_digest(item, cancellation))
            .collect::<serde_json::Result<Vec<_>>>()?;
        Self::from_context(
            logical_request_len(request, input_bytes.len(), cancellation, logical_request_bytes)?,
            full_prompt_estimated_tokens,
            context,
            tool_schema_breakdown,
            input_item_digests,
        )
    }
}
