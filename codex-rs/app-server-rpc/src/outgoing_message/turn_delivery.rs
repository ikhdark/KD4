use super::ActiveConnection;
use super::NotificationEnqueue;
use super::OutgoingMessageSender;
use super::OutgoingWriteReceipt;
use super::RESOURCE_DELIVERY_TIMEOUT;
use super::ThreadScopedOutgoingMessageSender;
use super::clone_or_take_last;
use std::time::Duration;
use std::time::Instant;
use codex_analytics::TurnDeliveryFact;
use codex_analytics::TurnDeliveryStatus;
use codex_app_server_protocol_types::ServerNotification;
use codex_protocol::ThreadId;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use codex_app_server_transport::ConnectionId;
use codex_app_server_transport::OutgoingMessage;

const TURN_DELIVERY_RECEIPT_TIMEOUT: Duration = Duration::from_secs(30);

struct PendingTurnDeliveryReceipt {
    connection_id: ConnectionId,
    receiver: Option<oneshot::Receiver<Instant>>,
    filtered: Option<oneshot::Receiver<()>>,
    immediate_outcome: Option<TurnDeliveryOutcomeKind>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnDeliveryOutcomeKind {
    Success,
    Filtered,
    Failure,
    Timeout,
    ShutdownCancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TurnDeliveryOutcome {
    connection_id: ConnectionId,
    kind: TurnDeliveryOutcomeKind,
    successful_elapsed_ms: Option<u64>,
    post_core_delivery_latency_ms: Option<u64>,
}

impl NotificationEnqueue {
    fn turn_outcome(self) -> Option<TurnDeliveryOutcomeKind> {
        match self {
            Self::Enqueued => None,
            Self::Deadline => Some(TurnDeliveryOutcomeKind::Timeout),
            Self::Shutdown => Some(TurnDeliveryOutcomeKind::ShutdownCancelled),
            Self::RouteClosed | Self::Cancelled | Self::LaneClosed => Some(TurnDeliveryOutcomeKind::Failure),
        }
    }
}

impl ThreadScopedOutgoingMessageSender {
    /// Dispatches a terminal turn notification to one frozen target set and
    /// collects transport writer receipts without delaying core completion.
    pub async fn send_server_notification_with_receipts(
        &self,
        notification: ServerNotification,
        origin_connection_id: Option<ConnectionId>,
        end_inheritors: &[ConnectionId],
    ) {
        self.outgoing
            .analytics_events_client
            .track_notification(&notification);

        let ServerNotification::TurnCompleted(completed) = &notification else {
            if !self.connection_ids.is_empty() {
                self.outgoing
                    .send_thread_notification(self.connection_ids.as_slice(), notification)
                    .await;
            }
            return;
        };
        let turn_id = completed.turn.id.clone();
        let core_completed_at = completed
            .timing
            .as_ref()
            .and_then(|timing| timing.activity_timeline.as_ref())
            .and_then(codex_protocol::timing::TurnTimingTimeline::local_end_instant);
        // Coarse wall epochs cannot prove same-domain elapsed. Keep
        // that latency unknown; writer-relative elapsed remains observable.

        let mut target_connection_ids = self.connection_ids.as_ref().clone();
        if !end_inheritors.is_empty() {
            let active = self.outgoing.active_connections.lock().await;
            target_connection_ids.extend(end_inheritors.iter().filter(|id| active.contains_key(id)));
        }
        target_connection_ids.sort_unstable_by_key(|connection_id| connection_id.0);
        target_connection_ids.dedup();
        self.outgoing
            .dispatch_turn_completed_with_receipts(
                self.thread_id,
                turn_id,
                target_connection_ids,
                origin_connection_id,
                core_completed_at,
                notification,
            )
            .await;
    }
}

impl OutgoingMessageSender {
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_turn_completed_with_receipts(
        &self,
        thread_id: ThreadId,
        turn_id: String,
        target_connection_ids: Vec<ConnectionId>,
        origin_connection_id: Option<ConnectionId>,
        core_completed_at: Option<Instant>,
        notification: ServerNotification,
    ) {
        tracing::trace!(target: "codex_app_server_rpc::outgoing_message",
            targeted_connections = target_connection_ids.len(),
            "app-server terminal event: {notification}"
        );
        let dispatch_started = Instant::now();
        let emission = codex_protocol::timing::observations::enabled().then(|| {
            codex_protocol::timing::observations::Span::start(
                "terminal_emission",
                &thread_id.to_string(),
                &turn_id,
                &turn_id,
                serde_json::json!({
                    "scope":"one_terminal_dispatch_not_client_receipt",
                    "actual_targets":target_connection_ids.len(),
                    "targets":target_connection_ids.iter().take(8192).map(|id| id.0).collect::<Vec<_>>(),
                    "targets_complete":target_connection_ids.len() <= 8192,
                    "origin_connection":origin_connection_id.map(|id| id.0),
                    "status":match &notification {
                        ServerNotification::TurnCompleted(completed) => Some(&completed.turn.status),
                        _ => None,
                    },
                }),
            )
        });
        tracing::info!(target: "codex_task_observation", schema_version = 1,
            %thread_id, %turn_id, phase = "server_notification_dispatch_started",
            at_unix_ms = chrono::Utc::now().timestamp_millis(), clock = "unix_wall_ms",
            "task boundary observation");
        let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let receipt_deadline = tokio::time::Instant::now() + TURN_DELIVERY_RECEIPT_TIMEOUT;
        let targets = {
            let active = self.active_connections.lock().await;
            target_connection_ids.iter().map(|&id| {
                let route = active.get(&id).filter(|route| !route.delivery_failure.is_cancelled());
                (id, route.map(ActiveConnection::delivery_route))
            }).collect::<Vec<_>>()
        };
        let last_route = targets.iter().rposition(|(_, route)| route.is_some());
        let mut outgoing_message = Some(OutgoingMessage::AppServerNotification(notification));
        let mut receipts = Vec::with_capacity(targets.len());

        for (index, (connection_id, route)) in targets.into_iter().enumerate() {
            let (write_complete_tx, write_complete_rx) = oneshot::channel();
            let (filtered_tx, filtered_rx) = oneshot::channel();
            let outcome = if let Some(route) = route {
                self.enqueue_targeted_notification(
                    connection_id,
                    &route,
                    delivery_deadline,
                    None,
                    Some(OutgoingWriteReceipt {
                        writer: write_complete_tx,
                        filtered: Some(filtered_tx),
                    }),
                    || clone_or_take_last(&mut outgoing_message, Some(index) == last_route),
                ).await
            } else {
                NotificationEnqueue::RouteClosed
            };
            let immediate_outcome = outcome.turn_outcome();
            receipts.push(PendingTurnDeliveryReceipt {
                connection_id,
                receiver: immediate_outcome.is_none().then_some(write_complete_rx),
                filtered: immediate_outcome.is_none().then_some(filtered_rx),
                immediate_outcome,
            });
        }

        if receipts.is_empty() {
            if let Some(emission) = emission {
                emission.finish("no_targets", serde_json::Value::Null);
            }
            self.analytics_events_client
                .track_turn_delivery(aggregate_turn_delivery(
                    thread_id,
                    turn_id,
                    origin_connection_id,
                    Vec::new(),
                ));
            return;
        }

        let accepting = self.delivery_accepting.lock().await;
        if *accepting {
            let analytics_events_client = self.analytics_events_client.clone();
            let delivery_shutdown = self.delivery_shutdown.clone();
            self.delivery_tasks.spawn(async move {
                let outcomes = collect_turn_delivery_outcomes(
                    receipts,
                    dispatch_started,
                    receipt_deadline,
                    core_completed_at,
                    delivery_shutdown,
                )
                .await;
                if let Some(emission) = emission {
                    emission.finish(
                        "writer_observation_complete",
                        serde_json::json!({
                            "actual_outcomes":outcomes.len(),
                            "outcomes":outcomes.iter().take(8192).map(|outcome| serde_json::json!({
                                "connection_id":outcome.connection_id.0,
                                "outcome":format!("{:?}", outcome.kind)
                            })).collect::<Vec<_>>(),
                        }),
                    );
                }
                analytics_events_client.track_turn_delivery(aggregate_turn_delivery(
                    thread_id,
                    turn_id,
                    origin_connection_id,
                    outcomes,
                ));
            });
            return;
        }
        drop(accepting);

        if let Some(emission) = emission {
            emission.finish("shutdown_not_accepting_receipts", serde_json::Value::Null);
        }

        let outcomes = receipts
            .into_iter()
            .map(|receipt| TurnDeliveryOutcome {
                connection_id: receipt.connection_id,
                kind: receipt
                    .immediate_outcome
                    .unwrap_or(TurnDeliveryOutcomeKind::ShutdownCancelled),
                successful_elapsed_ms: None,
                post_core_delivery_latency_ms: None,
            })
            .collect();
        self.analytics_events_client
            .track_turn_delivery(aggregate_turn_delivery(
                thread_id,
                turn_id,
                origin_connection_id,
                outcomes,
            ));
    }
}

async fn collect_turn_delivery_outcomes(
    receipts: Vec<PendingTurnDeliveryReceipt>,
    dispatch_started: Instant,
    receipt_deadline: tokio::time::Instant,
    core_completed_at: Option<Instant>,
    delivery_shutdown: CancellationToken,
) -> Vec<TurnDeliveryOutcome> {
    let mut pending = FuturesUnordered::new();
    for receipt in receipts {
        let delivery_shutdown = delivery_shutdown.clone();
        pending.push(async move {
            if let Some(kind) = receipt.immediate_outcome {
                return TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                };
            }
            let Some(receiver) = receipt.receiver else {
                return TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::Failure,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                };
            };
            // A filter acknowledgement is distinct from a writer timestamp.
            // Dropping the optional filter sender on the ordinary write path
            // must not turn a still-pending physical write into a failure.
            let receiver = async move {
                let mut receiver = receiver;
                if let Some(filtered) = receipt.filtered {
                    tokio::select! {
                        biased;
                        result = filtered => {
                            if result.is_ok() {
                                return Ok(None);
                            }
                        }
                        result = &mut receiver => return result.map(Some),
                    }
                }
                receiver.await.map(Some)
            };
            let receipt_result = tokio::select! {
                biased;
                result = tokio::time::timeout_at(receipt_deadline, receiver) => Some(result),
                _ = delivery_shutdown.cancelled() => None,
            };
            match receipt_result {
                Some(Ok(Ok(Some(delivered_at)))) => {
                    let successful_elapsed_ms = u64::try_from(
                        delivered_at
                            .saturating_duration_since(dispatch_started)
                            .as_millis(),
                    )
                    .unwrap_or(u64::MAX);
                    TurnDeliveryOutcome {
                        connection_id: receipt.connection_id,
                        kind: TurnDeliveryOutcomeKind::Success,
                        successful_elapsed_ms: Some(successful_elapsed_ms),
                        post_core_delivery_latency_ms: core_completed_at
                            .and_then(|completed_at| {
                                delivered_at.checked_duration_since(completed_at)
                            })
                            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)),
                    }
                }
                Some(Ok(Ok(None))) => TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::Filtered,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                },
                Some(Ok(Err(_))) => TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::Failure,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                },
                Some(Err(_)) => TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::Timeout,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                },
                None => TurnDeliveryOutcome {
                    connection_id: receipt.connection_id,
                    kind: TurnDeliveryOutcomeKind::ShutdownCancelled,
                    successful_elapsed_ms: None,
                    post_core_delivery_latency_ms: None,
                },
            }
        });
    }

    let mut outcomes = Vec::with_capacity(pending.len());
    while let Some(outcome) = pending.next().await {
        outcomes.push(outcome);
    }
    outcomes
}

fn aggregate_turn_delivery(
    thread_id: ThreadId,
    turn_id: String,
    origin_connection_id: Option<ConnectionId>,
    outcomes: Vec<TurnDeliveryOutcome>,
) -> TurnDeliveryFact {
    if codex_protocol::timing::observations::enabled() {
        let _ = codex_protocol::timing::observations::record("terminal_writer_receipts",
            &thread_id.to_string(), &turn_id, &turn_id, serde_json::json!({
                "boundary":"transport_writer_flush_not_client_or_paint",
                "origin_connection":origin_connection_id.map(|id| id.0),
                "outcomes":outcomes.iter().map(|outcome| serde_json::json!({
                    "connection_id":outcome.connection_id.0, "outcome":format!("{:?}", outcome.kind),
                    "dispatch_elapsed_ms":outcome.successful_elapsed_ms,
                    "post_core_ms":outcome.post_core_delivery_latency_ms})).collect::<Vec<_>>()}));
    }
    let origin_outcome = origin_connection_id.and_then(|origin| {
        outcomes
            .iter()
            .find(|outcome| outcome.connection_id == origin)
    });
    let origin_target_present = origin_outcome.is_some();
    let origin_delivery_status = match origin_outcome.map(|outcome| outcome.kind) {
        None => TurnDeliveryStatus::NotTargeted,
        Some(TurnDeliveryOutcomeKind::Success) => TurnDeliveryStatus::Success,
        Some(TurnDeliveryOutcomeKind::Filtered) => TurnDeliveryStatus::Filtered,
        Some(TurnDeliveryOutcomeKind::Failure) => TurnDeliveryStatus::Failure,
        Some(TurnDeliveryOutcomeKind::Timeout) => TurnDeliveryStatus::Timeout,
        Some(TurnDeliveryOutcomeKind::ShutdownCancelled) => TurnDeliveryStatus::ShutdownCancelled,
    };
    let success_count = outcomes
        .iter()
        .filter(|outcome| outcome.kind == TurnDeliveryOutcomeKind::Success)
        .count();
    let failure_count = outcomes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome.kind,
                TurnDeliveryOutcomeKind::Failure | TurnDeliveryOutcomeKind::ShutdownCancelled
            )
        })
        .count();
    let filtered_count = outcomes
        .iter()
        .filter(|outcome| outcome.kind == TurnDeliveryOutcomeKind::Filtered)
        .count();
    let timeout_count = outcomes
        .iter()
        .filter(|outcome| outcome.kind == TurnDeliveryOutcomeKind::Timeout)
        .count();
    let shutdown_cancelled_count = outcomes
        .iter()
        .filter(|outcome| outcome.kind == TurnDeliveryOutcomeKind::ShutdownCancelled)
        .count();
    let first_successful_elapsed_ms = outcomes
        .iter()
        .filter_map(|outcome| outcome.successful_elapsed_ms)
        .min();
    let last_successful_elapsed_ms = outcomes
        .iter()
        .filter_map(|outcome| outcome.successful_elapsed_ms)
        .max();
    let first_post_core_delivery_latency_ms = outcomes
        .iter()
        .filter_map(|outcome| outcome.post_core_delivery_latency_ms)
        .min();
    let last_post_core_delivery_latency_ms = outcomes
        .iter()
        .filter_map(|outcome| outcome.post_core_delivery_latency_ms)
        .max();

    // These are transport-writer receipts, NOT acknowledgements from the
    // client or an independent correctness oracle. Success timestamps are
    // dispatch-relative, not the later receipt-collection wall time.
    tracing::info!(target: "codex_task_observation", schema_version = 1,
        %thread_id, %turn_id, phase = "server_notification_receipts_collected",
        endpoint = "transport_writer_flush", client_visible = false,
        origin_status = ?origin_delivery_status,
        origin_dispatch_elapsed_ms = origin_outcome.and_then(|outcome| outcome.successful_elapsed_ms),
        first_dispatch_elapsed_ms = first_successful_elapsed_ms,
        last_dispatch_elapsed_ms = last_successful_elapsed_ms,
        success_count, failure_count, timeout_count, filtered_count,
        "task boundary observation");

    TurnDeliveryFact {
        thread_id: thread_id.to_string(),
        turn_id,
        target_count: count_u32(outcomes.len()),
        success_count: count_u32(success_count),
        filtered_count: count_u32(filtered_count),
        failure_count: count_u32(failure_count),
        timeout_count: count_u32(timeout_count),
        shutdown_cancelled_count: count_u32(shutdown_cancelled_count),
        origin_target_present,
        origin_delivery_status,
        origin_successful_elapsed_ms: origin_outcome
            .and_then(|outcome| outcome.successful_elapsed_ms),
        first_successful_elapsed_ms,
        last_successful_elapsed_ms,
        first_post_core_delivery_latency_ms,
        last_post_core_delivery_latency_ms,
    }
}

fn count_u32(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}
