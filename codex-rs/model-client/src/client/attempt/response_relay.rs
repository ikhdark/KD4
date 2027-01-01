//! Relay charged API events to the turn, publishing attempt and ancestry receipts
//! in the same order as the corresponding terminal events.

use std::collections::HashMap;
use std::time::Instant;

use codex_api::ApiError;
use codex_api::map_api_error;
use codex_api::response_event_channel::EVENT_EXCEEDS_PAYLOAD_LIMIT;
use codex_otel::ModelAttemptOutcome;
use codex_otel::SessionTelemetry;
use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::STREAM_CLOSED_BEFORE_COMPLETION;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use codex_turn_timing::ResponseQueueStage;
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
use super::finish_with_deferred_diagnostics;
use crate::client::CacheComparisonCompletion;
use crate::client::CacheReceipt;
use crate::client::LastResponse;
use crate::client::request_measurements::SelectedOutputTools;
use crate::client_common::ResponseEvent;
use crate::client_common::ResponseStream;

const RESPONSE_STREAM_CHANNEL_CAPACITY: usize = 1600;

pub(in crate::client) fn map_response_stream(
    api_stream: codex_api::ResponseStream,
    session_telemetry: SessionTelemetry,
    attempt: ModelAttemptState,
    delivery: ModelStreamDeliveryObserver,
    cache_comparison: Option<CacheComparisonCompletion>,
    retain_ancestry: bool,
) -> (ResponseStream, Option<oneshot::Receiver<LastResponse>>) {
    let codex_api::ResponseStream { mut rx_event, .. } = api_stream;
    attempt.observe_response_queue(&mut rx_event, ResponseQueueStage::ApiToMapper);
    let api_stream = futures::stream::poll_fn(move |cx| rx_event.poll_recv_charged(cx))
    .inspect(move |event| {
        // Publish only admitted completions. This brief existing-owner lock has
        // no awaits/nested locks and does not wait for optional diagnostics.
        if let Ok(ResponseEvent::Completed { response_id, token_usage, .. }) = event.event()
            && codex_api::valid_receipt_identity(response_id)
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
        api_stream,
        session_telemetry,
        attempt,
        delivery,
        retain_ancestry,
    )
}

fn map_response_events<S>(
    api_stream: S,
    session_telemetry: SessionTelemetry,
    mut attempt: ModelAttemptState,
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
    let attempt_identity = attempt.response_identity();
    let attempt_clock = attempt.clock();
    let (tx_event, mut rx_event) =
        codex_api::response_event_channel::response_event_channel(RESPONSE_STREAM_CHANNEL_CAPACITY);
    attempt.observe_response_queue(&mut rx_event, ResponseQueueStage::MapperToTurn);
    let (tx_last_response, rx_last_response) = if retain_ancestry {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let measure_selected_tools = session_telemetry.model_attempt_telemetry_enabled();
    let consumer_dropped = CancellationToken::new();
    let consumer_dropped_for_stream = consumer_dropped.clone();
    let terminal_delivery_identity = attempt_identity.clone();
    let delivery_turn_timing = attempt.essential.turn_timing.clone();
    let text_delivery = delivery_turn_timing
        .as_ref()
        .filter(|timing| timing.begin_text_delivery_stream())
        .cloned();
    let producer_text_delivery = text_delivery.clone();
    delivery.awaiting_stream = false;

    tokio::spawn(
        async move {
            // Publish partial delivery before the captured attempt guards
            // finalize their clock and telemetry on a cancelled relay.
            let mut delivery = delivery;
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
            let mut output_started = false;
            let mut api_stream = api_stream;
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
                if let Ok(event) = event.event() {
                    output_started |= event.advances_model_response();
                    response_accepted = response_accepted || event.confirms_request_acceptance();
                }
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
                        EVENT_EXCEEDS_PAYLOAD_LIMIT,
                    )).into();
                }
                if let Some(timing) = &producer_text_delivery
                    && let Ok(ResponseEvent::OutputTextDelta(text)) = event.event()
                    && !text.is_empty()
                    && let Some(tag) = timing.record_text_produced(text)
                {
                    event.set_delivery_tag(tag);
                }
                if let Ok(response_event) = event.event() {
                    if !first_model_output_recorded && response_event_records_model_output(response_event) {
                        attempt_clock.mark_first_model_output();
                        first_model_output_recorded = true;
                    }
                    delivery.observe(response_event);
                    if !first_actionable_output_recorded
                        && response_event_records_actionable_output(response_event)
                    {
                        attempt_clock.mark_first_actionable_output();
                        first_actionable_output_recorded = true;
                    }
                }
                let records_visible_output = !first_visible_output_recorded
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
                    Ok(ResponseEvent::Completed {
                        response_id,
                        token_usage,
                        ..
                    }) => {
                        let response_id = response_id.clone();
                        let token_usage = token_usage.clone();
                        attempt_clock.mark_completed();
                        // Provider truth must exist before optional trace IO or
                        // a backpressured relay can suspend this task. Pending
                        // diagnostics enrich it; they do not own its existence.
                        attempt.record_success_before_relay(&response_id, token_usage.as_ref());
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
                            tracing::info!(target: "codex_core::client",
                                { event.name = "codex.model_terminal_delivery",
                                sampling_request_id = %terminal_delivery_identity.sampling_request_id,
                                physical_attempt_id = %terminal_delivery_identity.physical_attempt_id,
                                provider_completed = true,
                                delivery = "abandoned" },
                                "completed provider response was not delivered"
                            );
                            finish_with_deferred_diagnostics(
                                attempt,
                                selected_tools,
                                Some(response_id),
                                token_usage,
                                ModelAttemptOutcome::Cancelled,
                            );
                            return;
                        }
                        drop(tx_event);
                        drop(api_stream);
                        attempt.finish(
                            ModelAttemptOutcome::Success,
                            Some(response_id),
                            token_usage,
                            selected_tools,
                        ).await;
                        // Completion is terminal. Dropping the upstream stream here
                        // releases it without recording a second, failed terminal state.
                        return;
                    }
                    Ok(response_event) => {
                        if let ResponseEvent::OutputItemDone(item) = response_event {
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
                        }
                        if tx_event.send_charged(event.map_err(map_api_error)).await.is_err() {
                            return;
                        }
                        if records_visible_output {
                            attempt_clock.mark_first_visible_output();
                            first_visible_output_recorded = true;
                        }
                    }
                    Err(_) => {
                        delivery.publish(false);
                        let Err(err) = event.into_event() else { unreachable!() };
                        attempt_clock.mark_completed();
                        let mut mapped = map_api_error(err);
                        // A throttling frame before any response began refuses the
                        // request. After acceptance the generation's outcome is unknown.
                        if !response_accepted
                            && let CodexErr::UnexpectedStatus(error) = &mut mapped
                            && error.status == http::StatusCode::TOO_MANY_REQUESTS
                        {
                            error.refused_before_acceptance = true;
                        }
                        if !output_started {
                            mark_refused_before_output(&mut mapped);
                        }
                        finish_with_deferred_diagnostics(
                            attempt,
                            selected_tools,
                            mapped.terminal_response_id().map(str::to_owned),
                            mapped.terminal_usage().and_then(Clone::clone),
                            ModelAttemptOutcome::Failed,
                        );
                        if tx_event.send(Err(mapped)).await.is_err() {
                            return;
                        }
                        drop(tx_event);
                        return;
                    }
                }
            }
            attempt_clock.mark_completed();
            delivery.publish(false);
            let mapped = map_api_error(ApiError::Stream(
                STREAM_CLOSED_BEFORE_COMPLETION.to_string(),
            ));
            let _ = tx_event.send(Err(mapped)).await;
            drop(tx_event);
            finish_failed_model_attempt(attempt, selected_tools);
        }
        .in_current_span(),
    );

    (
        ResponseStream {
            rx_event,
            attempt_identity: Some(attempt_identity),
            consumer_dropped: consumer_dropped_for_stream,
            text_delivery,
            received_nonempty_text: false,
            pending_capture: None,
            capture_failed: false,
        },
        rx_last_response,
    )
}

/// Capacity refusals are safe to repeat only while the response has produced
/// nothing. Provider-reported usage proves work even without output.
fn mark_refused_before_output(error: &mut CodexErr) {
    let refusal = match error {
        CodexErr::TerminalResponse { source, token_usage: None, .. } => source.as_mut(),
        other => other,
    };
    if let CodexErr::ServerOverloaded { refused_before_output, .. } = refusal {
        *refused_before_output = true;
    }
}
