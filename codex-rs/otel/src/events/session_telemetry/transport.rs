use super::PendingObservation;
use super::SessionTelemetry;
use crate::events::emission::log_and_trace_event;
use crate::events::emission::log_event;
use crate::events::emission::trace_event;
use crate::events::websocket_telemetry::EventKind;
use crate::metrics::API_CALL_COUNT_METRIC;
use crate::metrics::API_CALL_DURATION_METRIC;
use crate::metrics::WEBSOCKET_EVENT_COUNT_METRIC;
use crate::metrics::WEBSOCKET_EVENT_DURATION_METRIC;
use crate::metrics::WEBSOCKET_REQUEST_COUNT_METRIC;
use crate::metrics::WEBSOCKET_REQUEST_DURATION_METRIC;
use codex_api::ApiError;
use codex_api::ResponseEvent;
use codex_http_client::HttpError;
use codex_http_client::HttpResponse;
use codex_protocol::models::ResponseItem;
use std::borrow::Cow;
use std::future::Future;
use std::time::Duration;
use tracing::Span;

const WEBSOCKET_UNKNOWN_KIND: &str = "unknown";

enum ApiRequestErrorDetail<'a> {
    Message(&'a str),
    Http(&'a HttpError),
}

impl<'a> ApiRequestErrorDetail<'a> {
    fn message(&self) -> Cow<'a, str> {
        match self {
            Self::Message(message) => Cow::Borrowed(message),
            Self::Http(error) => Cow::Owned(error.to_string()),
        }
    }
}

impl SessionTelemetry {
    pub fn record_responses(&self, handle_responses_span: &Span, event: &ResponseEvent) {
        if handle_responses_span.is_disabled() {
            return;
        }
        handle_responses_span.record(
            "otel.name",
            SessionTelemetry::responses_type(event).as_ref(),
        );

        match event {
            ResponseEvent::OutputItemDone(item) => {
                handle_responses_span.record("from", "output_item_done");
                if let ResponseItem::FunctionCall { name, .. } = item {
                    handle_responses_span.record("tool_name", name.as_str());
                }
            }
            ResponseEvent::OutputItemAdded(item) => {
                handle_responses_span.record("from", "output_item_added");
                if let ResponseItem::FunctionCall { name, .. } = item {
                    handle_responses_span.record("tool_name", name.as_str());
                }
            }
            ResponseEvent::Completed {
                token_usage: Some(token_usage),
                ..
            } => {
                for (field, value) in completed_usage_span_fields(token_usage) {
                    // An unreported receipt component stays Empty (unknown),
                    // never a measured zero such as a 0% cache hit.
                    if let Some(value) = value {
                        handle_responses_span.record(field, value);
                    }
                }
            }
            _ => {}
        }
    }

    pub async fn log_request<F, Fut>(&self, attempt: u64, f: F) -> Result<HttpResponse, HttpError>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<HttpResponse, HttpError>>,
    {
        let observation = PendingObservation::new(|duration| {
            self.record_count_and_duration(
                API_CALL_COUNT_METRIC,
                API_CALL_DURATION_METRIC,
                1,
                duration,
                &[("outcome", "abandoned"), ("success", "unknown")],
            );
        });
        let response = f().await;
        let duration = observation.finish();

        let (status, error) = match &response {
            Ok(response) => (Some(response.status().as_u16()), None),
            Err(error) => (
                error.status().map(|s| s.as_u16()),
                Some(ApiRequestErrorDetail::Http(error)),
            ),
        };
        self.record_api_request_with_error(
            attempt,
            status,
            error,
            duration,
            /*auth_header_attached*/ false,
            /*auth_header_name*/ None,
            /*retry_after_unauthorized*/ false,
            /*recovery_mode*/ None,
            /*recovery_phase*/ None,
            "unknown",
            /*request_id*/ None,
            /*cf_ray*/ None,
            /*auth_error*/ None,
            /*auth_error_code*/ None,
        );

        response
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_api_request(
        &self,
        attempt: u64,
        status: Option<u16>,
        error: Option<&str>,
        duration: Duration,
        auth_header_attached: bool,
        auth_header_name: Option<&str>,
        retry_after_unauthorized: bool,
        recovery_mode: Option<&str>,
        recovery_phase: Option<&str>,
        endpoint: &str,
        request_id: Option<&str>,
        cf_ray: Option<&str>,
        auth_error: Option<&str>,
        auth_error_code: Option<&str>,
    ) {
        self.record_api_request_with_error(
            attempt,
            status,
            error.map(ApiRequestErrorDetail::Message),
            duration,
            auth_header_attached,
            auth_header_name,
            retry_after_unauthorized,
            recovery_mode,
            recovery_phase,
            endpoint,
            request_id,
            cf_ray,
            auth_error,
            auth_error_code,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_api_request_with_error(
        &self,
        attempt: u64,
        status: Option<u16>,
        error: Option<ApiRequestErrorDetail<'_>>,
        duration: Duration,
        auth_header_attached: bool,
        auth_header_name: Option<&str>,
        retry_after_unauthorized: bool,
        recovery_mode: Option<&str>,
        recovery_phase: Option<&str>,
        endpoint: &str,
        request_id: Option<&str>,
        cf_ray: Option<&str>,
        auth_error: Option<&str>,
        auth_error_code: Option<&str>,
    ) {
        if self.metrics.is_some() {
            let success = status.is_some_and(|code| (200..=299).contains(&code)) && error.is_none();
            let success_str = if success { "true" } else { "false" };
            let status_str = status.map_or(Cow::Borrowed("none"), |code| Cow::Owned(code.to_string()));
            self.record_count_and_duration(
                API_CALL_COUNT_METRIC,
                API_CALL_DURATION_METRIC,
                /*inc*/ 1,
                duration,
                &[("status", status_str.as_ref()), ("success", success_str)],
            );
        }
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.api_request",
                duration_ms = %duration.as_millis(),
                http.response.status_code = status,
                attempt = attempt,
                auth.header_attached = auth_header_attached,
                auth.header_name = auth_header_name,
                auth.retry_after_unauthorized = retry_after_unauthorized,
                auth.recovery_mode = recovery_mode,
                auth.recovery_phase = recovery_phase,
                auth.env_refresh_token_url_override_present = self.metadata.auth_env.refresh_token_url_override_present,
                auth.request_id = request_id,
                auth.cf_ray = cf_ray,
            },
            log: {
                // Only this enabled log callsite evaluates HTTP error Display.
                error.message = error.as_ref().map(ApiRequestErrorDetail::message).as_deref(),
                endpoint = endpoint,
                auth.error = auth_error,
                auth.error_code = auth_error_code,
            },
            trace: {
                error.present = error.is_some(),
                auth.error_present = auth_error.is_some() || auth_error_code.is_some(),
            },
        );
    }

    /// Content-free join exported under the same filters as phase records.
    /// A connection/warmup has no generating request identity.
    pub fn record_model_transport_identity(
        &self,
        logical_request_id: &str,
        sampling_request_id: Option<&str>,
        physical_attempt_id: Option<&str>,
        operation: &str,
        duration: Option<Duration>,
    ) {
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.model_transport_identity",
                logical_request_id = logical_request_id,
                sampling_request_id = sampling_request_id,
                physical_attempt_id = physical_attempt_id,
                operation = operation,
                generating = physical_attempt_id.is_some(),
                duration_ms = duration.map(|value| value.as_millis()),
            },
            log: {},
            trace: {},
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_websocket_connect(
        &self,
        duration: Duration,
        status: Option<u16>,
        error: Option<&str>,
        auth_header_attached: bool,
        auth_header_name: Option<&str>,
        retry_after_unauthorized: bool,
        recovery_mode: Option<&str>,
        recovery_phase: Option<&str>,
        endpoint: &str,
        connection_reused: bool,
        request_id: Option<&str>,
        cf_ray: Option<&str>,
        auth_error: Option<&str>,
        auth_error_code: Option<&str>,
    ) {
        let success = error.is_none()
            && status
                .map(|code| code == 101 || (200..=299).contains(&code))
                .unwrap_or(true);
        let success_str = if success { "true" } else { "false" };
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.websocket_connect",
                duration_ms = %duration.as_millis(),
                http.response.status_code = status,
                success = success_str,
                auth.header_attached = auth_header_attached,
                auth.header_name = auth_header_name,
                auth.retry_after_unauthorized = retry_after_unauthorized,
                auth.recovery_mode = recovery_mode,
                auth.recovery_phase = recovery_phase,
                auth.env_refresh_token_url_override_present = self.metadata.auth_env.refresh_token_url_override_present,
                auth.connection_reused = connection_reused,
                auth.request_id = request_id,
                auth.cf_ray = cf_ray,
            },
            log: {
                error.message = error,
                endpoint = endpoint,
                auth.error = auth_error,
                auth.error_code = auth_error_code,
            },
            trace: {
                error.present = error.is_some(),
                auth.error_present = auth_error.is_some() || auth_error_code.is_some(),
            },
        );
    }

    pub fn record_websocket_request(
        &self,
        duration: Duration,
        error: Option<&str>,
        connection_reused: bool,
    ) {
        let success_str = if error.is_none() { "true" } else { "false" };
        self.record_count_and_duration(
            WEBSOCKET_REQUEST_COUNT_METRIC,
            WEBSOCKET_REQUEST_DURATION_METRIC,
            /*inc*/ 1,
            duration,
            &[("success", success_str)],
        );
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.websocket_request",
                duration_ms = %duration.as_millis(),
                success = success_str,
                auth.env_refresh_token_url_override_present = self.metadata.auth_env.refresh_token_url_override_present,
                auth.connection_reused = connection_reused,
            },
            log: {
                error.message = error,
            },
            trace: {
                error.present = error.is_some(),
            },
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_auth_recovery(
        &self,
        mode: &str,
        step: &str,
        outcome: &str,
        request_id: Option<&str>,
        cf_ray: Option<&str>,
        auth_error: Option<&str>,
        auth_error_code: Option<&str>,
        recovery_reason: Option<&str>,
        auth_state_changed: Option<bool>,
    ) {
        log_and_trace_event!(
            self,
            common: {
                event.name = "codex.auth_recovery",
                auth.mode = mode,
                auth.step = step,
                auth.outcome = outcome,
                auth.request_id = request_id,
                auth.cf_ray = cf_ray,
                auth.recovery_reason = recovery_reason,
                auth.state_changed = auth_state_changed,
            },
            log: {
                auth.error = auth_error,
                auth.error_code = auth_error_code,
            },
            trace: {
                auth.error_present = auth_error.is_some() || auth_error_code.is_some(),
            },
        );
    }


    /// Connection-correlated provider observations do not establish the
    /// generating attempt of a timing frame without provider identity.
    /// The Responses request observes only up to completion; idle cleanup and
    /// the handshake probe are not response polls.
    pub fn record_websocket_event_with_transport(
        &self,
        result: &Result<
            Option<
                Result<
                    tokio_tungstenite::tungstenite::Message,
                    tokio_tungstenite::tungstenite::Error,
                >,
            >,
            ApiError,
        >,
        duration: Duration,
        logical_request_id: Option<&str>,
    ) {
        if self.metrics.is_none()
            && !tracing::enabled!(target: crate::targets::OTEL_LOG_ONLY_TARGET, tracing::Level::INFO)
            && !tracing::enabled!(target: crate::targets::OTEL_TRACE_SAFE_TARGET, tracing::Level::INFO)
        {
            return;
        }
        let record = |tags: &[(&str, &str)]| {
            self.record_count_and_duration(
                WEBSOCKET_EVENT_COUNT_METRIC,
                WEBSOCKET_EVENT_DURATION_METRIC,
                /*inc*/ 1,
                duration,
                tags,
            );
        };
        let record_termination = |termination| {
            record(&[
                ("kind", WEBSOCKET_UNKNOWN_KIND),
                ("success", "false"),
                ("premature_termination", termination),
            ]);
        };
        let mut kind = WEBSOCKET_UNKNOWN_KIND;
        let success;

        match result {
            Ok(Some(Ok(message))) => match message {
                tokio_tungstenite::tungstenite::Message::Text(text) => {
                    match crate::events::websocket_telemetry::parse(text) {
                        Ok(frame) => {
                            kind = frame.kind.tag();
                            success = frame.kind.succeeded();
                            if matches!(frame.kind, EventKind::ServerTiming) {
                                self.record_responses_websocket_timing_receipt(
                                    frame.timing.as_ref(),
                                    logical_request_id,
                                );
                                self.record_responses_websocket_timing_metrics(frame.timing.as_ref());
                            }
                        }
                        Err(_) => {
                            kind = "parse_error";
                            success = false;
                        }
                    }
                }
                tokio_tungstenite::tungstenite::Message::Ping(_)
                | tokio_tungstenite::tungstenite::Message::Pong(_) => {
                    return;
                }
                tokio_tungstenite::tungstenite::Message::Close(frame) => {
                    // A normal wire close still terminates an unfinished response.
                    // Keep the failure sample without recording raw reasons or codes.
                    let termination = match frame.as_ref().map(|frame| u16::from(frame.code)) {
                        Some(1000) => "normal_close",
                        Some(1001) => "going_away",
                        Some(_) => "other_close",
                        None => "close_without_code",
                    };
                    record_termination(termination);
                    return;
                }
                tokio_tungstenite::tungstenite::Message::Binary(_)
                | tokio_tungstenite::tungstenite::Message::Frame(_) => {
                    success = false;
                }
            },
            Ok(None) => {
                record_termination("eof");
                return;
            }
            Ok(Some(Err(_))) | Err(_) => {
                success = false;
            }
        }

        let success_str = if success { "true" } else { "false" };
        record(&[("kind", kind), ("success", success_str)]);
    }

    fn responses_type(event: &ResponseEvent) -> Cow<'static, str> {
        match event {
            ResponseEvent::Created { .. } => "created".into(),
            ResponseEvent::OutputItemDone(item) | ResponseEvent::OutputItemAdded(item) => {
                SessionTelemetry::responses_item_type(item)
            }
            ResponseEvent::Completed { .. } => "completed".into(),
            ResponseEvent::OutputTextDelta(_) => "text_delta".into(),
            ResponseEvent::ToolCallInputDelta { .. } => "tool_input_delta".into(),
            ResponseEvent::ReasoningSummaryDelta { .. } => "reasoning_summary_delta".into(),
            ResponseEvent::ReasoningSummaryDone { .. } => "reasoning_summary_done".into(),
            ResponseEvent::ReasoningContentDelta { .. } => "reasoning_content_delta".into(),
            ResponseEvent::ReasoningSummaryPartAdded { .. } => {
                "reasoning_summary_part_added".into()
            }
            ResponseEvent::ServerModel(_) => "server_model".into(),
            ResponseEvent::ModelVerifications(_) => "model_verifications".into(),
            ResponseEvent::TurnModerationMetadata(_) => "turn_moderation_metadata".into(),
            ResponseEvent::SafetyBuffering(_) => "safety_buffering".into(),
            ResponseEvent::ServerReasoningIncluded(_) => "server_reasoning_included".into(),
            ResponseEvent::RateLimits(_) => "rate_limits".into(),
        }
    }

    fn responses_item_type(item: &ResponseItem) -> Cow<'static, str> {
        match item {
            ResponseItem::AdditionalTools { .. } => "additional_tools".into(),
            ResponseItem::Message { role, .. } => format!("message_from_{role}").into(),
            ResponseItem::AgentMessage { .. } => "agent_message".into(),
            ResponseItem::Reasoning { .. } => "reasoning".into(),
            ResponseItem::FunctionCall { .. } => "function_call".into(),
            ResponseItem::ToolSearchCall { .. } => "tool_search_call".into(),
            ResponseItem::FunctionCallOutput { .. } => "function_call_output".into(),
            ResponseItem::ToolSearchOutput { .. } => "tool_search_output".into(),
            ResponseItem::CustomToolCall { .. } => "custom_tool_call".into(),
            ResponseItem::CustomToolCallOutput { .. } => "custom_tool_call_output".into(),
            ResponseItem::ImageGenerationCall { .. } => "image_generation_call".into(),
            ResponseItem::Compaction { .. } => "compaction".into(),
            ResponseItem::ConfigurationUpdate { .. } => "configuration_update".into(),
            ResponseItem::CompactionTrigger { .. } => "compaction_trigger".into(),
            ResponseItem::Other => "other".into(),
        }
    }
}

/// `handle_responses` span attributes for a completed response. Only receipt
/// components the provider reported are known; `None` leaves the span field
/// unrecorded, matching the attempt event and turn metrics.
fn completed_usage_span_fields(
    token_usage: &codex_protocol::protocol::TokenUsage,
) -> [(&'static str, Option<i64>); 5] {
    [
        ("gen_ai.usage.input_tokens", token_usage.known_input()),
        (
            "gen_ai.usage.cache_read.input_tokens",
            token_usage.known_cached_input(),
        ),
        ("gen_ai.usage.output_tokens", token_usage.known_output()),
        (
            "codex.usage.reasoning_output_tokens",
            token_usage.known_reasoning_output(),
        ),
        ("codex.usage.total_tokens", token_usage.known_total()),
    ]
}
