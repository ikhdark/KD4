//! Relay charged API events to the turn, publishing attempt and ancestry receipts
//! in the same order as the corresponding terminal events.

use std::collections::HashMap;
use std::time::Instant;

use codex_api::ApiError;
use codex_api::map_api_error;
use codex_otel::ModelAttemptOutcome;
use codex_otel::SessionTelemetry;
use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use codex_response_debug_context::extract_response_debug_context_from_api_error;
use codex_turn_timing::response_event_records_actionable_output;
use codex_turn_timing::response_event_records_model_output;
use codex_turn_timing::response_event_records_visible_output;
use futures::StreamExt;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use super::ModelAttemptState;
use super::ModelStreamDeliveryObserver;
use super::finish_failed_model_attempt;
use super::finish_failed_model_attempt_with_usage;
use super::finish_model_attempt_with_usage;
use super::resolve_model_attempt;
use crate::client::CacheComparisonCompletion;
use crate::client::CacheReceipt;
use crate::client::LastResponse;
use crate::client::request_measurements::SelectedOutputTools;
use crate::client_common::ResponseEvent;
use crate::client_common::ResponseStream;
use crate::feedback_tags;

const RESPONSE_STREAM_CHANNEL_CAPACITY: usize = 1600;

pub(in crate::client) fn map_response_stream(
    api_stream: codex_api::ResponseStream,
    session_telemetry: SessionTelemetry,
    attempt: Option<ModelAttemptState>,
    delivery: ModelStreamDeliveryObserver,
    cache_comparison: Option<CacheComparisonCompletion>,
    retain_ancestry: bool,
) -> (ResponseStream, Option<oneshot::Receiver<LastResponse>>) {
    let codex_api::ResponseStream {
        mut rx_event,
        upstream_request_id,
    } = api_stream;
    if let Some(attempt) = attempt.as_ref() {
        attempt.observe_response_queue(&mut rx_event, "api_to_mapper");
    }
    let api_stream = futures::stream::poll_fn(move |cx| rx_event.poll_recv_charged(cx))
    .inspect(move |event| {
        // Publish only admitted completions. This brief existing-owner lock has
        // no awaits/nested locks and does not wait for optional diagnostics.
        if let Ok(ResponseEvent::Completed { response_id, token_usage, .. }) = event.event()
            && !response_id.is_empty() && response_id.len() <= 256
            && response_id.bytes().all(|byte| byte.is_ascii_alphanumeric()
                || matches!(byte, b'_' | b'-' | b'.'))
            && let Some(dispatch) = cache_comparison.as_ref()
        {
            let mut state = dispatch.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let responses = state.last_cache_receipt.as_ref()
                .filter(|last| last.connection == dispatch.connection)
                .map_or(1, |last| last.responses.saturating_add(1));
            state.latest_cache_comparison = Some((dispatch.scope, response_id.clone()));
            state.last_cache_receipt = Some(CacheReceipt {
                completed: Instant::now(), connection: dispatch.connection.clone(), responses,
                input: token_usage.as_ref().and_then(TokenUsage::known_input),
                cached: token_usage.as_ref().and_then(TokenUsage::known_cached_input),
                incremental: dispatch.incremental,
            });
        }
    });
    map_response_events(
        upstream_request_id,
        api_stream,
        session_telemetry,
        attempt,
        delivery,
        retain_ancestry,
    )
}

fn map_response_events<S>(
    upstream_request_id: Option<String>,
    api_stream: S,
    session_telemetry: SessionTelemetry,
    mut attempt: Option<ModelAttemptState>,
    mut delivery: ModelStreamDeliveryObserver,
    retain_ancestry: bool,
) -> (ResponseStream, Option<oneshot::Receiver<LastResponse>>)
where
    S: futures::Stream
        + Unpin
        + Send
        + 'static,
    S::Item: Into<codex_api::response_event_channel::ChargedResponseEvent<ApiError>> + Send + 'static,
{
    let attempt_identity = attempt.as_ref().map(ModelAttemptState::response_identity);
    let prepared_attempt_identity = attempt_identity.clone();
    let attempt_clock = attempt.as_ref().map(ModelAttemptState::clock);
    let (tx_event, mut rx_event) =
        codex_api::response_event_channel::response_event_channel(RESPONSE_STREAM_CHANNEL_CAPACITY);
    if let Some(attempt) = attempt.as_ref() {
        attempt.observe_response_queue(&mut rx_event, "mapper_to_turn");
    }
    let (tx_last_response, rx_last_response) = if retain_ancestry {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let measure_selected_tools = attempt.is_some() && session_telemetry.model_attempt_telemetry_enabled();
    let consumer_dropped = CancellationToken::new();
    let consumer_dropped_for_stream = consumer_dropped.clone();
    let terminal_delivery_identity = attempt_identity.clone();
    let delivery_turn_timing = attempt.as_ref().and_then(|attempt| {
        attempt.essential.turn_timing.clone()
    });
    let text_delivery = delivery_turn_timing
        .as_ref()
        .filter(|timing| timing.begin_text_delivery_stream())
        .cloned();
    let producer_text_delivery = text_delivery.clone();
    delivery.awaiting_stream = false;

    tokio::spawn(
        async move {
            let mut tx_last_response = tx_last_response;
            let mut items_added: Vec<ResponseItem> = Vec::new();
            let mut selected_tools = SelectedOutputTools::default();
            // Assign missing call item IDs before history and the turn receive
            // separate copies. Otherwise core's local ID breaks the next delta.
            let mut local_call_item_ids: HashMap<String, ResponseItemId> = HashMap::new();
            // First-event telemetry is one-shot. Once recorded, later deltas must
            // not reacquire the timing mutex or clone the clock's Arc.
            let mut first_model_output_recorded = false;
            let mut first_actionable_output_recorded = false;
            let mut first_visible_output_recorded = false;
            let mut response_accepted = false;
            let mut api_stream = api_stream;
            let upstream_request_id = upstream_request_id.as_deref();
            if let Some(upstream_request_id) = upstream_request_id {
                feedback_tags!(last_model_request_id = upstream_request_id);
            }
            loop {
                let event = tokio::select! {
                    _ = consumer_dropped.cancelled() => {
                        return;
                    }
                    event = api_stream.next() => event,
                };
                let Some(event) = event else {
                    break;
                };
                let mut event: codex_api::response_event_channel::ChargedResponseEvent<ApiError> = event.into();
                response_accepted |= event.event().as_ref().is_ok_and(|event| {
                    event.advances_model_response() || matches!(event, ResponseEvent::Created { .. })
                });
                if let Ok(ResponseEvent::OutputItemAdded(item)) = event.event()
                    && let ResponseItem::FunctionCall { call_id, .. }
                        | ResponseItem::CustomToolCall { call_id, .. } = item
                    && !call_id.is_empty()
                    && let Some(id) = item.id().filter(|id| !id.is_empty())
                {
                    local_call_item_ids.insert(call_id.clone(), id.clone());
                }
                if let Ok(ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item)) = event.event()
                    && !item.id().is_some_and(|id| !id.is_empty())
                    && let ResponseItem::FunctionCall { call_id, .. }
                        | ResponseItem::CustomToolCall { call_id, .. } = item
                    && !call_id.is_empty()
                {
                    let id = local_call_item_ids
                        .entry(call_id.clone())
                        .or_insert_with(|| ResponseItemId::new(item.id_prefix().unwrap_or("fc")))
                        .clone();
                    event = event.map(|mut event| {
                        if let Ok(ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item)) = &mut event {
                            item.set_id(Some(id));
                        }
                        event
                    });
                }
                if let Ok(
                    ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item),
                ) = event.event()
                    && codex_conversation::stable_context::provider_context_item_id_needs_normalization(item)
                {
                    event = event.map(|mut event| {
                        if let Ok(ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item)) = &mut event {
                            codex_conversation::stable_context::normalize_provider_context_item_id(item);
                        }
                        event
                    });
                }
                let queued_payload_bytes = event.payload_bytes();
                if queued_payload_bytes
                    > codex_api::response_event_channel::RESPONSE_EVENT_QUEUE_BYTES
                {
                    event = Err(ApiError::invalid_response(
                        "decoded response event exceeds the queue payload limit",
                    )).into();
                }
                if let Some(timing) = &producer_text_delivery
                    && let Ok(ResponseEvent::OutputTextDelta(text)) = event.event()
                    && !text.is_empty()
                    && let Some(tag) = timing.record_text_produced(text)
                {
                    event.set_delivery_tag(tag);
                }
                if let Ok(response_event) = event.event()
                    && let Some(clock) = attempt_clock.as_ref()
                {
                    if !first_model_output_recorded && response_event_records_model_output(response_event) {
                        clock.mark_first_model_output();
                        first_model_output_recorded = true;
                    }
                    delivery.observe(response_event);
                    if !first_actionable_output_recorded
                        && response_event_records_actionable_output(response_event)
                    {
                        clock.mark_first_actionable_output();
                        first_actionable_output_recorded = true;
                    }
                }
                let records_visible_output = !first_visible_output_recorded
                    && attempt_clock.is_some()
                    && event
                        .event()
                        .as_ref()
                        .is_ok_and(response_event_records_visible_output);
                // Preserve local backpressure in delivery diagnostics rather than
                // treating a stalled relay as provider silence.
                if !matches!(event.event(), Ok(ResponseEvent::Completed { .. }))
                    && tx_event.is_backpressured(queued_payload_bytes)
                {
                    delivery.summary.downstream_backpressured = true;
                }
                match event.event() {
                    Ok(ResponseEvent::OutputItemDone(item)) => {
                        if let Some(sender) = tx_last_response.as_ref() {
                            if sender.is_closed() {
                                tx_last_response = None;
                                items_added = Vec::new();
                            } else {
                                items_added.push(item.clone());
                            }
                        }
                        if measure_selected_tools {
                            selected_tools.record(item);
                        }
                        if tx_event
                            .send_charged(event.map_err(map_api_error))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if records_visible_output && let Some(clock) = attempt_clock.as_ref() {
                            clock.mark_first_visible_output();
                            first_visible_output_recorded = true;
                        }
                    }
                    Ok(ResponseEvent::Completed {
                        response_id,
                        token_usage,
                        ..
                    }) => {
                        let response_id = response_id.clone();
                        let token_usage = token_usage.clone();
                        feedback_tags!(last_model_response_id = &response_id);
                        if let Some(attempt) = attempt.as_ref() {
                            attempt.clock().mark_completed();
                        }
                        if let Some(attempt) = attempt.as_mut() {
                            // Provider truth must exist before optional trace IO or
                            // a backpressured relay can suspend this task. Pending
                            // diagnostics enrich it; they do not own its existence.
                            attempt.record_success_before_relay(&response_id, token_usage.as_ref());
                        }
                        // Publish authoritative WebSocket history before releasing
                        // the consumer. Diagnostics retain selected tool keys only.
                        if let Some(sender) =
                            tx_last_response.take().filter(|sender| !sender.is_closed())
                        {
                            let _ = sender.send(LastResponse {
                                response_id: response_id.clone(),
                                items_added: items_added.into(),
                            });
                        }
                        // Core can terminalize as soon as it receives completion.
                        // Record the attempt receipt before handing completion over.
                        delivery.publish(true);
                        if tx_event
                            .send_charged(event.map_err(map_api_error))
                            .await
                            .is_err()
                        {
                            if let Some(identity) = terminal_delivery_identity.as_ref() {
                                tracing::info!(target: "codex_core::client",
                                    { event.name = "codex.model_terminal_delivery",
                                    sampling_request_id = %identity.sampling_request_id,
                                    physical_attempt_id = %identity.physical_attempt_id,
                                    provider_completed = true,
                                    delivery = "abandoned" },
                                    "completed provider response was not delivered"
                                );
                            }
                            finish_model_attempt_with_usage(
                                &mut attempt,
                                selected_tools,
                                Some(response_id),
                                token_usage,
                                ModelAttemptOutcome::Cancelled,
                            );
                            return;
                        }
                        drop(tx_event);
                        drop(api_stream);
                        if let Some(attempt) = attempt.as_mut() {
                            attempt.finish_essential(
                                ModelAttemptOutcome::Success,
                                Some(&response_id),
                                token_usage.as_ref(),
                                &selected_tools,
                            );
                        }
                        let mut resolved_attempt = resolve_model_attempt(&mut attempt).await;
                        if let Some(attempt) = resolved_attempt.as_mut() {
                            attempt.provider_completed = true;
                            attempt.mark_fresh_response_id_established(&response_id);
                            attempt
                                .observe_terminal_usage(Some(&response_id), token_usage.as_ref());
                            attempt.finish(
                                ModelAttemptOutcome::Success,
                                token_usage.as_ref().and_then(TokenUsage::known_input),
                                token_usage
                                    .as_ref()
                                    .and_then(TokenUsage::known_cached_input),
                                &selected_tools,
                            );
                        }
                        // Completion is terminal. Dropping the upstream stream here
                        // releases it without recording a second, failed terminal state.
                        return;
                    }
                    Ok(_) => {
                        if tx_event.send_charged(event.map_err(map_api_error)).await.is_err() {
                            return;
                        }
                        if records_visible_output && let Some(clock) = attempt_clock.as_ref() {
                            clock.mark_first_visible_output();
                            first_visible_output_recorded = true;
                        }
                    }
                    Err(_) => {
                        delivery.publish(false);
                        let Err(err) = event.into_event() else { unreachable!() };
                        if let Some(attempt) = attempt.as_ref() {
                            attempt.clock().mark_completed();
                        }
                        let response_debug_context =
                            extract_response_debug_context_from_api_error(&err);
                        let upstream_request_id =
                            upstream_request_id.or(response_debug_context.request_id.as_deref());
                        if let Some(upstream_request_id) = upstream_request_id {
                            feedback_tags!(last_model_request_id = upstream_request_id);
                        }
                        let mut mapped = map_api_error(err);
                        // A throttling frame before any response began refuses the
                        // request. After acceptance the generation's outcome is unknown.
                        if !response_accepted
                            && let CodexErr::UnexpectedStatus(error) = &mut mapped
                            && error.status == http::StatusCode::TOO_MANY_REQUESTS
                        {
                            error.refused_before_acceptance = true;
                        }
                        if let Some(attempt) = attempt.as_mut() {
                            attempt.finish_essential(
                                ModelAttemptOutcome::Failed,
                                mapped.terminal_response_id(),
                                mapped.terminal_usage().and_then(Option::as_ref),
                                &selected_tools,
                            );
                        }
                        let terminal_usage = mapped.terminal_usage().and_then(Clone::clone);
                        let response_id = mapped.terminal_response_id().map(str::to_owned);
                        finish_failed_model_attempt_with_usage(
                            &mut attempt,
                            selected_tools,
                            response_id,
                            terminal_usage,
                        );
                        if tx_event.send(Err(mapped)).await.is_err() {
                            return;
                        }
                        drop(tx_event);
                        return;
                    }
                }
            }
            if let Some(attempt) = attempt.as_ref() {
                attempt.clock().mark_completed();
            }
            delivery.publish(false);
            let mapped = map_api_error(ApiError::Stream(
                "stream closed before response.completed".to_string(),
            ));
            let _ = tx_event.send(Err(mapped)).await;
            drop(tx_event);
            finish_failed_model_attempt(&mut attempt, selected_tools);
        }
        .in_current_span(),
    );

    (
        ResponseStream {
            rx_event,
            attempt_identity,
            prepared_attempt_identity,
            consumer_dropped: consumer_dropped_for_stream,
            text_delivery,
            received_nonempty_text: false,
            pending_capture: None,
            capture_failed: false,
        },
        rx_last_response,
    )
}
