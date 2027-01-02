//! Model-visible item and image cost estimates shared by history and prompt measurement.

mod image;

use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_tokens_from_byte_count_i64;
use serde::Serialize;
use std::io::Write;
pub(crate) use image::IMAGE_CHECKPOINT_CANNOT_FAIL;
pub use image::estimate_image_bytes;
use image::RESIZED_IMAGE_BYTES_ESTIMATE;

fn estimate_reasoning_length(encoded_len: usize) -> usize {
    encoded_len
        .saturating_mul(3)
        .checked_div(4)
        .unwrap_or(0)
        .saturating_sub(650)
}

fn estimate_encrypted_function_output_length(encoded_len: usize) -> usize {
    encoded_len.saturating_mul(9).div_ceil(16)
}

pub fn estimate_item_token_count(item: &ResponseItem) -> i64 {
    if crate::user_decision::AcceptedUserDecision::is_native_snapshot(item) {
        return 0;
    }
    let model_visible_bytes = estimate_response_item_model_visible_bytes(item);
    approx_tokens_from_byte_count_i64(model_visible_bytes)
}

fn estimate_response_item_model_visible_bytes(item: &ResponseItem) -> i64 {
    match item {
        ResponseItem::Message { content, .. } => content
            .iter()
            .map(|part| match part {
                ContentItem::InputText { text }
                | ContentItem::OutputText { text }
                | ContentItem::Refusal { refusal: text } => {
                    text_bytes(text)
                }
                ContentItem::InputImage { image_url, detail, .. } => {
                    estimate_image_bytes(image_url, *detail)
                }
            })
            .fold(0i64, i64::saturating_add),
        ResponseItem::AgentMessage {
            author,
            recipient,
            content,
            ..
        } => content
            .iter()
            .map(|part| match part {
                AgentMessageInputContent::InputText { text } => text_bytes(text),
                AgentMessageInputContent::EncryptedContent { encrypted_content } => i64::try_from(
                    estimate_encrypted_function_output_length(encrypted_content.len()),
                )
                .unwrap_or(i64::MAX),
            })
            .fold(
                text_bytes(author).saturating_add(text_bytes(recipient)),
                i64::saturating_add,
            ),
        ResponseItem::Reasoning {
            encrypted_content: Some(content),
            ..
        }
        | ResponseItem::Compaction {
            encrypted_content: content,
            ..
        } => i64::try_from(estimate_reasoning_length(content.len())).unwrap_or(i64::MAX),
        ResponseItem::FunctionCall {
            name,
            namespace,
            arguments: input,
            ..
        }
        | ResponseItem::CustomToolCall {
            name,
            namespace,
            input,
            ..
        } => text_bytes(name)
            .saturating_add(text_bytes(namespace.as_deref().unwrap_or("functions")))
            .saturating_add(text_bytes(input)),
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        } => estimate_function_output_bytes(&output.body).saturating_add(text_bytes(call_id)),
        ResponseItem::CustomToolCallOutput {
            call_id,
            name,
            output,
            ..
        } => estimate_function_output_bytes(&output.body)
            .saturating_add(text_bytes(call_id))
            .saturating_add(text_bytes(name.as_deref().unwrap_or_default())),
        // Preserve syntax for structured payloads, but not transport envelopes or escaping.
        ResponseItem::AdditionalTools { tools, .. } => json_content_bytes(tools.as_ref()),
        ResponseItem::ToolSearchOutput { tools, .. } => json_content_bytes(tools),
        ResponseItem::ToolSearchCall { arguments, .. } => json_content_bytes(arguments),
        ResponseItem::ImageGenerationCall {
            revised_prompt,
            result,
            ..
        } => text_bytes(revised_prompt.as_deref().unwrap_or_default()).saturating_add(
            if result.as_ref().is_none_or(|result| result.is_empty()) {
                0
            } else {
                RESIZED_IMAGE_BYTES_ESTIMATE
            },
        ),
        // Plaintext reasoning and bookkeeping-only items are not replay content.
        ResponseItem::Reasoning {
            encrypted_content: None,
            ..
        }
        | ResponseItem::CompactionTrigger {}
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::Other => 0,
    }
}

/// Longer stretches of blanks than any layout needs are packed tightly by the tokenizer.
const BLANKS_IN_FULL: usize = 32;
/// A recorded answer of 588,000 characters, nearly all blank, was billed at 48 of them per token.
/// Counted like words, two such answers filled the window of a session that had half of it left.
const PACKED_BLANKS_PER_BYTE: usize = 8;

fn text_bytes(text: &str) -> i64 {
    let (mut packed, mut run) = (0usize, 0usize);
    let surplus = |run: usize| run.saturating_sub(BLANKS_IN_FULL);
    for char in text.chars() {
        if char.is_whitespace() {
            run += char.len_utf8();
        } else if run > 0 {
            packed += surplus(run);
            run = 0;
        }
    }
    packed += surplus(run);
    i64::try_from(text.len() - packed + packed.div_ceil(PACKED_BLANKS_PER_BYTE)).unwrap_or(i64::MAX)
}

fn json_content_bytes(value: &(impl Serialize + ?Sized)) -> i64 {
    serialized_json_len(value)
        .map(|len| i64::try_from(len).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[derive(Default)]
struct SerializedByteCounter {
    bytes: usize,
}

impl Write for SerializedByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_json_len<T: Serialize + ?Sized>(value: &T) -> serde_json::Result<usize> {
    let mut counter = SerializedByteCounter::default();
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.bytes)
}

fn estimate_function_output_bytes(output: &FunctionCallOutputBody) -> i64 {
    match output {
        FunctionCallOutputBody::Text(text) => text_bytes(text),
        FunctionCallOutputBody::ContentItems(items) => items
            .iter()
            .map(|part| match part {
                FunctionCallOutputContentItem::InputText { text } => text_bytes(text),
                FunctionCallOutputContentItem::InputImage { image_url, detail } => {
                    estimate_image_bytes(image_url, *detail)
                }
                FunctionCallOutputContentItem::EncryptedContent { encrypted_content } => {
                    i64::try_from(estimate_encrypted_function_output_length(
                        encrypted_content.len(),
                    ))
                    .unwrap_or(i64::MAX)
                }
            })
            .fold(0i64, i64::saturating_add),
    }
}
