use super::TurnRequestProcessor;
use codex_protocol::models::ContentItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::LOCAL_PATH_CONTEXT_EXCEEDED;
use codex_protocol::protocol::AdditionalContextEntry as CoreAdditionalContextEntry;
use codex_protocol::protocol::AdditionalContextKind as CoreAdditionalContextKind;
use codex_protocol::models::image_url_error;
use crate::request_processors::AdditionalContextEntry;
use crate::request_processors::AdditionalContextKind;
use crate::request_processors::CodexErr;
use crate::request_processors::INPUT_TOO_LARGE_ERROR_CODE;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::MAX_USER_INPUT_TEXT_CHARS;
use crate::request_processors::ResponseItem;
use crate::request_processors::Result;
use crate::request_processors::ThreadInjectItemsParams;
use crate::request_processors::ThreadInjectItemsResponse;
use crate::request_processors::V2UserInput;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_params;
use crate::request_processors::invalid_request;
use indexmap::IndexMap;

const MAX_ADDITIONAL_CONTEXT_ENTRIES: usize = 64;
const MAX_ADDITIONAL_CONTEXT_SOURCE_BYTES: usize = 256;
const MAX_ADDITIONAL_CONTEXT_AGGREGATE_RAW_BYTES: usize = 128 * 1_024;
const MAX_ADDITIONAL_CONTEXT_AGGREGATE_RENDERED_BYTES: usize = 128 * 1_024;

pub(super) fn validate_user_input_image_urls(input: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
    if let Some(error) = input.iter().find_map(|item| match item {
        V2UserInput::Image { url, .. } => image_url_error(url),
        _ => None,
    }) {
        return Err(invalid_request(error));
    }
    Ok(())
}

fn validate_response_item_image_urls(items: &[ResponseItem]) -> Result<(), JSONRPCErrorError> {
    if let Some(error) = items.iter().find_map(|item| match item {
        ResponseItem::Message { content, .. } => content.iter().find_map(|item| match item {
            ContentItem::InputImage { image_url, .. } => image_url_error(image_url),
            _ => None,
        }),
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            output.content_items().and_then(|content| {
                content.iter().find_map(|item| match item {
                    FunctionCallOutputContentItem::InputImage { image_url, .. } => {
                        image_url_error(image_url)
                    }
                    _ => None,
                })
            })
        }
        ResponseItem::Reasoning { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::AdditionalTools { .. }
        | ResponseItem::Other => None,
    }) {
        return Err(invalid_request(error));
    }
    Ok(())
}

pub(super) fn map_additional_context(
    additional_context: Option<IndexMap<String, AdditionalContextEntry>>,
) -> Result<IndexMap<String, CoreAdditionalContextEntry>, JSONRPCErrorError> {
    let additional_context = additional_context.unwrap_or_default();
    if additional_context.len() > MAX_ADDITIONAL_CONTEXT_ENTRIES {
        return Err(invalid_request(format!(
            "additionalContext may contain at most {MAX_ADDITIONAL_CONTEXT_ENTRIES} entries (received {})",
            additional_context.len()
        )));
    }

    let longest_source_bytes = additional_context
        .keys()
        .map(String::len)
        .max()
        .unwrap_or_default();
    if longest_source_bytes > MAX_ADDITIONAL_CONTEXT_SOURCE_BYTES {
        return Err(invalid_request(format!(
            "additionalContext source identifiers may contain at most {MAX_ADDITIONAL_CONTEXT_SOURCE_BYTES} bytes (longest was {longest_source_bytes} bytes)"
        )));
    }

    let raw_bytes = additional_context
        .iter()
        .fold(0usize, |total, (source, entry)| {
            total
                .saturating_add(source.len())
                .saturating_add(entry.value.len())
        });
    if raw_bytes > MAX_ADDITIONAL_CONTEXT_AGGREGATE_RAW_BYTES {
        let mut error = invalid_request(format!(
            "additionalContext may contain at most {MAX_ADDITIONAL_CONTEXT_AGGREGATE_RAW_BYTES} raw bytes (received {raw_bytes} bytes)"
        ));
        error.data = Some(serde_json::json!({
            "reason": "additionalContextTooLarge",
            "maxBytes": MAX_ADDITIONAL_CONTEXT_AGGREGATE_RAW_BYTES,
            "actualBytes": raw_bytes,
        }));
        return Err(error);
    }

    let mapped = additional_context
        .into_iter()
        .map(|(key, entry)| {
            (
                key,
                CoreAdditionalContextEntry {
                    value: entry.value,
                    kind: match entry.kind {
                        AdditionalContextKind::Untrusted => CoreAdditionalContextKind::Untrusted,
                        AdditionalContextKind::Application => {
                            CoreAdditionalContextKind::Application
                        }
                    },
                },
            )
        })
        .collect();
    let estimated_rendered_bytes = codex_core::additional_context_rendered_bytes(&mapped)
        .map_err(invalid_request)?;
    if estimated_rendered_bytes > MAX_ADDITIONAL_CONTEXT_AGGREGATE_RENDERED_BYTES {
        return Err(invalid_request(format!(
            "additionalContext may render to at most {MAX_ADDITIONAL_CONTEXT_AGGREGATE_RENDERED_BYTES} bytes (estimated {estimated_rendered_bytes} bytes)"
        )));
    }
    Ok(mapped)
}

impl TurnRequestProcessor {
    pub(in crate::request_processors) fn validate_queue_context(
        context: &Option<IndexMap<String, AdditionalContextEntry>>,
    ) -> Result<(), JSONRPCErrorError> {
        if context.is_some() {
            map_additional_context(context.clone())?;
        }
        Ok(())
    }

    pub(in crate::request_processors) fn validate_queue_input(input: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
        if input.is_empty() {
            return Err(invalid_params("queued input must not be empty"));
        }
        validate_user_input_image_urls(input)?;
        Self::validate_v2_input_limit(input)
    }

    fn input_too_large_error(actual_chars: usize) -> JSONRPCErrorError {
        let mut error = invalid_params(format!(
            "Input exceeds the maximum length of {MAX_USER_INPUT_TEXT_CHARS} characters."
        ));
        error.data = Some(serde_json::json!({
            "input_error_code": INPUT_TOO_LARGE_ERROR_CODE,
            "max_chars": MAX_USER_INPUT_TEXT_CHARS,
            "actual_chars": actual_chars,
        }));
        error
    }

    pub(super) fn validate_v2_input_limit(items: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
        let actual_chars: usize = items.iter().map(V2UserInput::text_char_count).sum();
        if actual_chars > MAX_USER_INPUT_TEXT_CHARS
            || !codex_protocol::models::ResponseInputItem::local_path_content_fits(
                items.iter().filter_map(|item| match item {
                    V2UserInput::LocalPath { path, content } => Some((path.as_path(), content.as_str())),
                    _ => None,
                }),
            )
        {
            // Never infer an attachment from unstructured user directions.
            let mut directions = 0;
            let mut bytes = 0usize;
            for item in items {
                if let V2UserInput::LocalPath { content, .. } = item {
                    bytes = bytes.saturating_add(content.len());
                } else {
                    directions += item.text_char_count();
                }
            }
            if directions > MAX_USER_INPUT_TEXT_CHARS
                || bytes > codex_protocol::user_input::MAX_USER_ATTACHMENT_BYTES
            {
                let mut error = Self::input_too_large_error(actual_chars);
                error.message.push_str(" Keep instructions inline and submit documents as localPath attachments (32 MiB total before transport and queue limits).");
                return Err(error);
            }
            if !codex_protocol::models::attachment_locators_fit(items.iter().filter_map(|item| match item {
                V2UserInput::LocalPath { path, content } => Some((path.as_path(), content.len())),
                _ => None,
            })) {
                return Err(invalid_params(LOCAL_PATH_CONTEXT_EXCEEDED));
            }
        }
        Ok(())
    }

    pub(crate) async fn thread_inject_items(
        &self,
        params: ThreadInjectItemsParams,
    ) -> Result<ThreadInjectItemsResponse, JSONRPCErrorError> {
        let (_, thread) = self.load_direct_input_thread(&params.thread_id).await?;

        let mut items = params
            .items
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                let Some(_) = value.get("type").and_then(serde_json::Value::as_str) else {
                    return Err(format!(
                        "items[{index}] must be an object with a string type"
                    ));
                };
                let item = serde_json::from_value::<ResponseItem>(value)
                    .map_err(|err| format!("items[{index}] is not a valid response item: {err}"))?;
                // ResponseItem's forward-compatible fallback is useful on read,
                // but appending it would silently discard an unknown item's data.
                if matches!(item, ResponseItem::Other | ResponseItem::CompactionTrigger {}) {
                    return Err(format!(
                        "items[{index}] has an unsupported response item type"
                    ));
                }
                Ok(item)
            })
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(invalid_request)?;
        validate_response_item_image_urls(&items)?;

        for item in &mut items {
            if let ResponseItem::Message { role, .. } | ResponseItem::AdditionalTools { role, .. } = item
                && (role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer"))
            {
                return Err(invalid_request(
                    "externally injected items cannot have system or developer authority",
                ));
            }
            // Core allocates ordinary IDs when recording these items. A client
            // must never mint runtime-owned provenance such as msg_sctx_*.
            item.set_id(None);
        }

        thread
            .inject_response_items(items)
            .await
            .map_err(|err| match err {
                CodexErr::InvalidRequest(message) => invalid_request(message),
                err => internal_error(format!("failed to inject response items: {err}")),
            })?;
        Ok(ThreadInjectItemsResponse {})
    }
}
