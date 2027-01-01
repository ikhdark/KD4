//! Decode admitted wire events, including provider errors and retry advice.

use super::FrameKind;
use super::ResponsesEventError;
use super::ResponsesStreamEvent;
use super::decode_diagnostic;
use super::json_headers_to_http_headers;
use super::valid_receipt_identity;
use crate::error::ApiError;
use crate::responses::ResponseEvent;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::time::Instant;
use tracing::debug;
use tracing::trace;

pub(super) fn parse_usage(value: Option<Value>) -> Option<TokenUsage> {
    use codex_protocol::protocol::TokenUsageCoverage;
    let value = value?;
    if value.is_null() {
        return None;
    }
    let Some(object) = value.as_object() else {
        return Some(TokenUsage {
            coverage: Some(TokenUsageCoverage {
                receipts: 1,
                invalid_receipts: 1,
                reported_receipts: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        });
    };
    let mut invalid = false;
    let mut count = |value: Option<&Value>| {
        let parsed = value.and_then(Value::as_i64).filter(|value| *value >= 0);
        invalid |= value.is_some_and(|value| !value.is_null()) && parsed.is_none();
        parsed
    };
    let input = count(object.get("input_tokens"));
    let output = count(object.get("output_tokens"));
    let total = count(object.get("total_tokens"));
    let cached = count(
        object
            .get("input_tokens_details")
            .and_then(|v| v.get("cached_tokens")),
    );
    let cache_write = count(
        object
            .get("input_tokens_details")
            .and_then(|v| v.get("cache_write_tokens")),
    );
    let reasoning = count(
        object
            .get("output_tokens_details")
            .and_then(|v| v.get("reasoning_tokens")),
    );
    invalid |= ["input_tokens_details", "output_tokens_details"]
        .into_iter()
        .any(|key| {
            object
                .get(key)
                .is_some_and(|value| !value.is_null() && !value.is_object())
        });
    invalid |= input
        .zip(cached)
        .is_some_and(|(input, cached)| cached > input);
    invalid |= input
        .zip(cache_write)
        .is_some_and(|(input, write)| write > input);
    invalid |= output
        .zip(reasoning)
        .is_some_and(|(output, reasoning)| reasoning > output);
    invalid |= input
        .zip(cached)
        .zip(cache_write)
        .is_some_and(|((input, cached), write)| {
            cached.checked_add(write).is_none_or(|sum| sum > input)
        });
    invalid |= total.is_some_and(|total| {
        // Partial receipts still establish disjoint lower bounds.
        let input_floor = i128::from(cached.unwrap_or(0)) + i128::from(cache_write.unwrap_or(0));
        let output_floor = output.or(reasoning).unwrap_or(0);
        input.map(i128::from).unwrap_or(input_floor) + i128::from(output_floor) > i128::from(total)
            || input.zip(output).is_some_and(|(input, output)| {
                input.checked_add(output).is_none_or(|sum| sum != total)
            })
    });
    Some(TokenUsage {
        input_tokens: input.unwrap_or(0),
        cached_input_tokens: cached.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
        reasoning_output_tokens: reasoning.unwrap_or(0),
        total_tokens: total.unwrap_or(0),
        coverage: Some(TokenUsageCoverage {
            receipts: 1,
            input_tokens: u64::from(input.is_some()),
            reported_receipts: Some(1),
            cache_write_input_tokens: cache_write.unwrap_or(0),
            cache_write_receipts: u64::from(cache_write.is_some()),
            cached_input_tokens: u64::from(cached.is_some()),
            output_tokens: u64::from(output.is_some()),
            reasoning_output_tokens: u64::from(reasoning.is_some()),
            total_tokens: u64::from(total.is_some()),
            invalid_receipts: u64::from(invalid),
            saturated: false,
        }),
        interval_coverage: None,
    })
}

/// The plan does not include this usage.
pub(crate) const USAGE_NOT_INCLUDED_CODE: &str = "usage_not_included";

/// Stable error fields are independent of optional provider metadata. HTTP
/// adapters keep their status-based fallback when both code and type are unknown.
pub(crate) fn classify_provider_error(value: &Value, allow_generic: bool) -> Option<ApiError> {
    classify_provider_error_with_retry_after(value, None, Instant::now(), allow_generic)
}

pub(super) fn retry_after_from_json_headers(
    value: Option<&Value>,
    received_at: Instant,
) -> Option<codex_http_client::RetryAfter> {
    let headers = value?.as_object()?;
    let headers = json_headers_to_http_headers(headers.iter().filter(|(name, _)| {
        name.eq_ignore_ascii_case("retry-after") || name.eq_ignore_ascii_case("retry-after-ms")
    }));
    codex_http_client::RetryAfter::from_headers_at(&headers, received_at)
}

/// How the provider words an undecodable image under its generic code.
pub(crate) const INVALID_IMAGE_MESSAGE: &str = "The image data you provided does not represent a valid image";

fn classify_provider_error_with_retry_after(
    value: &Value,
    envelope_advice: Option<codex_http_client::RetryAfter>,
    received_at: Instant,
    allow_generic: bool,
) -> Option<ApiError> {
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Most specific valid headers win: error > response > event > message.
    let retry_after =
        retry_after_from_json_headers(value.get("headers"), received_at).or(envelope_advice);
    // A provider-specific code can refine a stable type without being known to
    // this client. Prefer recognized codes, but do not let an unknown one hide
    // a recognized type (for example server_error).
    [value.get("code"), value.get("type")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find_map(|code| {
            Some(match code {
                "context_length_exceeded" => ApiError::ContextWindowExceeded,
                "insufficient_quota" | "quota_exceeded" | "billing_hard_limit_reached"
                | "credit_balance_exhausted" | "organization_spend_limit_exceeded"
                | "project_spend_limit_exceeded" | "organization_usage_limit_exceeded" => {
                    ApiError::QuotaExceeded
                }
                USAGE_NOT_INCLUDED_CODE => ApiError::UsageNotIncluded,
                "cyber_policy" => ApiError::CyberPolicy {
                    message: cyber_policy_message(Some(message.to_owned())),
                },
                "server_is_overloaded" => ApiError::ServerOverloaded { retry_after },
                "slow_down" | "rate_limit_exceeded" => ApiError::ServerOverloaded {
                    retry_after: retry_after.or_else(|| {
                        try_parse_retry_after(message).map(|delay| {
                            codex_http_client::RetryAfter::from_delay_at(delay, received_at)
                        })
                    }),
                },
                "server_error" | "internal_server_error" => ApiError::Retryable {
                    message: message.to_owned(),
                    delay: retry_after,
                },
                "invalid_request_error" if !allow_generic => return None,
                "invalid_request_error" if message.contains(INVALID_IMAGE_MESSAGE) => ApiError::InvalidImage,
                "invalid_request_error"
                | "invalid_prompt"
                | "bio_policy"
                | "content_policy_violation"
                | "image_content_policy_violation" => ApiError::InvalidRequest {
                    message: message.to_owned(),
                },
                "invalid_image"
                | "invalid_image_format"
                | "invalid_base64_image"
                | "invalid_image_url"
                | "image_too_large"
                | "image_too_small"
                | "image_parse_error"
                | "invalid_image_mode"
                | "image_file_too_large"
                | "unsupported_image_media_type"
                | "empty_image_file"
                | "image_file_not_found" => ApiError::InvalidImage,

                _ => return None,
            })
        })
}

pub(super) fn provider_error(
    value: &Value,
    envelope_advice: Option<codex_http_client::RetryAfter>,
    received_at: Instant,
) -> ApiError {
    classify_provider_error_with_retry_after(value, envelope_advice, received_at, /*allow_generic*/ true).unwrap_or_else(|| ApiError::ProviderFailure {
        code: value.get("code").and_then(Value::as_str).map(str::to_owned),
        message: value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unrecognized provider failure")
            .to_owned(),
    })
}

pub(super) fn process_responses_event(
    event: ResponsesStreamEvent<'_>,
    completion_usage: Option<TokenUsage>,
    received_at: Instant,
) -> Result<Option<ResponseEvent>, ResponsesEventError> {
    match event.kind {
        FrameKind::ItemDone => {
            let item = parse_required_response_item(FrameKind::ItemDone, event.item)?;
            return Ok(Some(ResponseEvent::OutputItemDone(item)));
        }
        FrameKind::OutputTextDelta | FrameKind::RefusalDelta => {
            if let Some(delta) = event.delta {
                return Ok(Some(ResponseEvent::OutputTextDelta(delta)));
            }
        }
        FrameKind::CustomInputDelta | FrameKind::ArgumentsDelta => {
            if let (Some(delta), Some(item_id)) =
                (event.delta, event.item_id.or_else(|| event.call_id.clone()))
            {
                return Ok(Some(ResponseEvent::ToolCallInputDelta {
                    item_id,
                    call_id: event.call_id,
                    delta,
                }));
            }
        }
        FrameKind::SummaryTextDelta => {
            if let (Some(delta), Some(summary_index)) = (event.delta, event.summary_index) {
                return Ok(Some(ResponseEvent::ReasoningSummaryDelta {
                    delta,
                    summary_index,
                }));
            }
        }
        FrameKind::SummaryTextDone => {
            if let (Some(item_id), Some(text), Some(summary_index)) =
                (event.item_id, event.text, event.summary_index)
            {
                return Ok(Some(ResponseEvent::ReasoningSummaryDone {
                    item_id,
                    text,
                    summary_index,
                }));
            }
        }
        FrameKind::ReasoningTextDelta => {
            if let (Some(delta), Some(content_index)) = (event.delta, event.content_index) {
                return Ok(Some(ResponseEvent::ReasoningContentDelta {
                    delta,
                    content_index,
                }));
            }
        }
        FrameKind::Created => {
            if let Some(response) = event.response {
                let response_id = response.id.as_ref().and_then(Value::as_str)
                    .filter(|id| valid_receipt_identity(id)).map(str::to_owned);
                return Ok(Some(ResponseEvent::Created { response_id }));
            }
        }
        FrameKind::Failed => {
            let envelope_advice = retry_after_from_json_headers(
                event.response.as_ref().and_then(|response| response.headers.as_ref()),
                received_at,
            ).or_else(|| retry_after_from_json_headers(event.headers.as_ref(), received_at));
            let response = event.response;
            let response_id = response
                .as_ref()
                .and_then(|response| response.id.as_ref())
                .and_then(Value::as_str)
                .map(str::to_owned);
            let error = provider_error(
                response
                    .as_ref()
                    .and_then(|response| response.error.as_ref())
                    .unwrap_or(&Value::Null),
                envelope_advice,
                received_at,
            );
            // An admitted failure is terminal even if the provider omitted both
            // optional receipts. Absence of usage does not imply a lost stream.
            let token_usage = parse_usage(response.and_then(|response| response.usage));
            return Err(ResponsesEventError::Api(ApiError::TerminalResponse {
                source: Box::new(error),
                response_id,
                token_usage,
            }));
        }
        FrameKind::Incomplete => {
            let response = event.response;
            let reason = response
                .as_ref()
                .and_then(|response| response.incomplete_details.as_ref())
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let response_id = response
                .as_ref()
                .and_then(|response| response.id.as_ref())
                .and_then(Value::as_str)
                .map(str::to_owned);
            let token_usage = parse_usage(response.and_then(|response| response.usage));
            return Err(ResponsesEventError::Api(ApiError::IncompleteResponse(
                Box::new(codex_protocol::error::IncompleteResponse {
                    response_id,
                    reason,
                    token_usage,
                }),
            )));
        }
        FrameKind::Completed => {
            let response = event.response.ok_or_else(|| {
                ResponsesEventError::Api(ApiError::invalid_response(
                    "response.completed event missing response",
                ))
            })?;
            // An envelope can omit status, but an explicit non-success
            // status cannot establish completion or response ancestry.
            if response.status.as_ref().is_some_and(|status| status.as_str() != Some("completed"))
                || response.error.as_ref().is_some_and(|error| !error.is_null())
                || response.incomplete_details.as_ref().is_some_and(|details| !details.is_null())
            {
                return Err(ResponsesEventError::Api(ApiError::invalid_response(
                    "response.completed contradicts the response envelope",
                )));
            }
            // Decode only the required fields. Rebuilding a JSON object here
            // clones optional usage trees and the response id on every completion.
            let (response_id, end_turn) = (|| -> serde_json::Result<(String, Option<bool>)> {
                Ok((
                    serde_json::from_value(response.id.unwrap_or(Value::Null))?,
                    serde_json::from_value(response.end_turn.unwrap_or(Value::Null))?,
                ))
            })()
            .map_err(|error| {
                ResponsesEventError::Api(ApiError::invalid_response(decode_diagnostic(
                    "failed to parse ResponseCompleted",
                    &error,
                )))
            })?;
            if response_id.is_empty() {
                return Err(ResponsesEventError::Api(ApiError::invalid_response(
                    "response.completed carries an empty response id",
                )));
            }
            return Ok(Some(ResponseEvent::Completed {
                response_id,
                token_usage: completion_usage.or_else(|| parse_usage(response.usage)),
                end_turn,
            }));
        }
        FrameKind::ItemAdded => {
            let item = parse_required_response_item(FrameKind::ItemAdded, event.item)?;
            return Ok(Some(ResponseEvent::OutputItemAdded(item)));
        }
        FrameKind::SummaryPartAdded => {
            if let Some(summary_index) = event.summary_index {
                return Ok(Some(ResponseEvent::ReasoningSummaryPartAdded {
                    summary_index,
                }));
            }
        }
        _ => trace!(target: super::TRACE_TARGET, "unhandled responses event: {}", event.kind.diagnostic_name()),
    }
    Ok(None)
}

pub(super) fn parse_required_response_item(
    event_kind: FrameKind<'_>,
    item: Option<Value>,
) -> Result<ResponseItem, ResponsesEventError> {
    let done = event_kind == FrameKind::ItemDone;
    let event_kind = event_kind.as_str();
    let item = item.ok_or_else(|| {
        let message = format!("{event_kind} event missing item");
        debug!(target: super::TRACE_TARGET, "{message}");
        ResponsesEventError::Api(ApiError::invalid_response(message))
    })?;
    // The event name is not sufficient authority to execute a tool. Check
    // explicit provider finality before deserialization can discard status
    // (notably for FunctionCall). An omitted or null status is accepted.
    if done
        && matches!(
            item.get("type").and_then(Value::as_str),
            Some("function_call" | "custom_tool_call" | "tool_search_call")
        )
        && let Some(status) = item.get("status").filter(|status| !status.is_null())
        && status.as_str() != Some("completed")
    {
        return Err(ResponsesEventError::Api(ApiError::invalid_response(
            "executable output item has a non-completed status",
        )));
    }
    let mut item: ResponseItem = serde_json::from_value(item).map_err(|error| {
        let message = decode_diagnostic(
            &format!("failed to parse ResponseItem from {event_kind}"),
            &error,
        );
        debug!(target: super::TRACE_TARGET, "{message}");
        ResponsesEventError::Api(ApiError::invalid_response(message))
    })?;
    // ResponseItem is also the durable host-input schema. Deserializing it
    // does not grant a provider authority to create local policy or mail.
    let admitted = match &item {
        ResponseItem::Message { role, content, .. } => {
            role == "assistant"
                && content.iter().all(|part| {
                    matches!(
                        part,
                        codex_protocol::models::ContentItem::OutputText { .. }
                            | codex_protocol::models::ContentItem::Refusal { .. }
                    )
                })
        }
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. } => true,
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::Other => false,
    };
    if !admitted {
        return Err(ResponsesEventError::Api(ApiError::invalid_response(
            format!("{event_kind} contains a host-only or invalid provider output item"),
        )));
    }
    item.clear_internal_chat_message_metadata_passthrough();
    Ok(item)
}

fn try_parse_retry_after(message: &str) -> Option<Duration> {
    let captures = rate_limit_regex().captures(message)?;
    let expression = captures.get(1)?;
    let mut tail = message[expression.end()..].trim_start().as_bytes();
    // A following number (including signed or malformed decimals) is part
    // of the advice, not ordinary trailing prose. The pattern did not consume it.
    if matches!(tail.first(), Some(b'+' | b'-')) {
        tail = &tail[1..];
    }
    if let Some(rest) = tail.strip_prefix(b".") {
        tail = rest;
    }
    if tail.first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    // Long waits arrive as compound durations such as `1m30s` or `1h2m3.5s`;
    // an unparseable or overflowing component discards the whole advice.
    let mut delay = Duration::ZERO;
    for component in retry_delay_component_regex().captures_iter(expression.as_str()) {
        let value = component.get(1)?.as_str().parse::<f64>().ok()?;
        let seconds = match component.get(2)?.as_str().to_ascii_lowercase().as_str() {
            "ms" | "millisecond" | "milliseconds" => value / 1000.0,
            "s" | "sec" | "secs" | "second" | "seconds" => value,
            "m" | "min" | "mins" | "minute" | "minutes" => value * 60.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => value * 3600.0,
            _ => return None,
        };
        delay = delay.checked_add(Duration::try_from_secs_f64(seconds).ok()?)?;
    }
    Some(delay)
}

fn cyber_policy_message(message: Option<String>) -> String {
    message
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| "This request has been flagged for possible cybersecurity risk.".into())
}

fn rate_limit_regex() -> &'static regex_lite::Regex {
    static RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    #[expect(clippy::unwrap_used)]
    RE.get_or_init(|| {
        regex_lite::Regex::new(&format!(r"(?i)try again in\s*((?:{RETRY_DELAY_COMPONENT}\s*)+)\b"))
            .unwrap()
    })
}

/// One `<number><unit>` part of a retry delay. Alternation is ordered, so
/// longer units precede their prefixes (`ms` before `m`, `mins` before `m`).
const RETRY_DELAY_COMPONENT: &str =
    r"(\d+(?:\.\d+)?)\s*(ms|milliseconds?|seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h)";

fn retry_delay_component_regex() -> &'static regex_lite::Regex {
    static RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    #[expect(clippy::unwrap_used)]
    RE.get_or_init(|| regex_lite::Regex::new(&format!("(?i){RETRY_DELAY_COMPONENT}")).unwrap())
}
