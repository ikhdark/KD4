use super::WebsocketState;
use crate::transport::remote_control::client_tracker::ClientStreamKey;
use crate::transport::remote_control::client_tracker::IngressEffect;
use crate::transport::remote_control::client_tracker::IngressTrackerEvent;
use crate::transport::remote_control::client_tracker::OpeningReservations;
use crate::transport::remote_control::client_tracker::PendingClientOpen;
use crate::transport::remote_control::client_tracker::Stopped;
use crate::transport::remote_control::protocol::ClientEnvelope;
use crate::transport::remote_control::protocol::ClientEvent;
use crate::transport::remote_control::protocol::ClientId;
use crate::transport::remote_control::protocol::StreamId;
use crate::transport::remote_control::client_tracker::ClientTracker;
use crate::transport::remote_control::client_tracker::REMOTE_CONTROL_IDLE_SWEEP_INTERVAL;
use futures::StreamExt;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

type ClientIngressWork = (
    ClientEnvelope,
    Option<Arc<str>>,
    Option<usize>,
    oneshot::Sender<Result<bool, super::super::client_tracker::Stopped>>,
    oneshot::Receiver<()>,
);

type IngressKey = (ClientId, Option<StreamId>);
type IngressReceipts = (
    oneshot::Sender<Result<bool, Stopped>>,
    oneshot::Receiver<()>,
    Option<Arc<AtomicBool>>,
);

fn ingress_keys_conflict(left: &IngressKey, right: &IngressKey) -> bool {
    left.0 == right.0 && (left.1.is_none() || right.1.is_none() || left.1 == right.1)
}

fn ingress_generation_boundary(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ClientClosed | ClientEvent::ReassemblyRejected) || ingress_is_initialize(event)
}

pub(super) fn ingress_is_initialize(event: &ClientEvent) -> bool {
    matches!(event, ClientEvent::ClientMessage {
            message: codex_app_server_protocol_types::JSONRPCMessage::Request(request),
        } if request.method == "initialize")
}

type IngressCommit = futures::future::BoxFuture<'static, (IngressKey, bool)>;
type IngressOpen = futures::future::BoxFuture<'static, (
    IngressKey, Box<PendingClientOpen>, IngressReceipts, Result<(), Stopped>,
)>;

fn complete_ingress(
    tracker: &ClientTracker,
    key: IngressKey,
    receipts: IngressReceipts,
    uncommitted: &mut HashMap<IngressKey, usize>,
    commits: &futures::stream::FuturesUnordered<IngressCommit>,
) {
    let (complete, committed, admitted) = receipts;
    if let Some(admitted) = admitted {
        // Linearize with application admission, not with the later reader receipt.
        admitted.store(true, Ordering::Release);
    }
    let _ = complete.send(Ok(tracker.contains_client_stream(&key.0, key.1.as_ref())));
    *uncommitted.entry(key.clone()).or_default() += 1;
    commits.push(Box::pin(async move { (key, committed.await.is_ok()) }));
}

async fn retire_ingress_stream(
    tracker: &mut ClientTracker,
    state: &Mutex<WebsocketState>,
    key: &ClientStreamKey,
    reason: &'static str,
) {
    let mut state = state.lock().await;
    state.client_segment_reassembler.invalidate_stream(&key.0, &key.1);
    state.invalidate_client_message_stream(&key.0, &key.1);
    tracker.close_client(key, reason);
}

#[expect(clippy::await_holding_invalid_type, reason = "one ingress owner serializes client lifecycle; transport waits are polled independently")]
pub(super) async fn run_client_ingress(
    tracker: Arc<Mutex<ClientTracker>>,
    state: Arc<Mutex<WebsocketState>>,
    mut ingress: mpsc::Receiver<ClientIngressWork>,
    ready: oneshot::Sender<()>,
    shutdown: CancellationToken,
) {
    let mut tracker = tracker.lock().await;
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        tracker.record_already_stopped_writers();
        let stopped = tracker.stopped_writers().iter().cloned().collect::<Vec<_>>();
        if stopped.is_empty() {
            break;
        }
        for key in stopped {
            retire_ingress_stream(&mut tracker, &state, &key, "outbound_stopped").await;
        }
        // The state lock may have yielded to other writers while we retired
        // this batch. Recheck before exposing the new reader to replay.
    }
    if ready.send(()).is_err() {
        return;
    }
    let mut idle_sweep = tokio::time::interval(REMOTE_CONTROL_IDLE_SWEEP_INTERVAL);
    idle_sweep.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut queued = VecDeque::<(IngressKey, ClientIngressWork)>::new();
    let mut waiting_to_open = Vec::<(IngressKey, Box<PendingClientOpen>, IngressReceipts)>::new();
    let mut opening = std::collections::HashSet::<IngressKey>::new();
    let mut closing = HashMap::<ClientStreamKey, (IngressKey, IngressReceipts)>::new();
    let mut opens = futures::stream::FuturesUnordered::<IngressOpen>::new();
    let mut commits = futures::stream::FuturesUnordered::<IngressCommit>::new();
    let mut uncommitted = HashMap::<IngressKey, usize>::new();
    let mut reservations = OpeningReservations::default();
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        loop {
            let stopped = tracker.stopped_writers().iter().find(|(client, stream)| {
                !uncommitted.keys().any(|(other, other_stream)| {
                    other == client && other_stream.as_ref().is_none_or(|current| current == stream)
                })
            }).cloned();
            let Some(key) = stopped else { break };
            // The tracker deletes the retirement only with the route, after
            // the state lock. Cancellation before that point leaves it intact.
            retire_ingress_stream(&mut tracker, &state, &key, "outbound_stopped").await;
        }
        let mut index = 0;
        while index < waiting_to_open.len() {
            let key = &waiting_to_open[index].1.key;
            if tracker.cleanup_pending(&key.0, Some(&key.1)) {
                index += 1;
                continue;
            }
            let (key, open, receipts) = waiting_to_open.swap_remove(index);
            opens.push(Box::pin(async move {
                let result = open.send_open().await;
                (key, open, receipts, result)
            }));
        }
        // Hold wire order only where work aliases the same logical stream.
        // Ordinary forwards use the transport's nonwaiting admission; a
        // blocked lifecycle send or cursor commit must not sit in their way.
        if let Some(index) = queued.iter().enumerate().position(|(index, (key, (envelope, _, _, _, _)))| {
            !opening.iter().any(|other| ingress_keys_conflict(key, other))
                && !tracker.cleanup_pending(&key.0, key.1.as_ref())
                && !tracker.stopped_writers().iter().any(|(client, stream)| {
                    &key.0 == client && key.1.as_ref().is_none_or(|current| current == stream)
                })
                && (!ingress_is_initialize(&envelope.event) || tracker.can_start_initialize())
                && (!ingress_generation_boundary(&envelope.event)
                    || !uncommitted.keys().any(|other| ingress_keys_conflict(key, other)))
                && !queued.iter().take(index).any(|(other, _)| ingress_keys_conflict(key, other))
        })
            && let Some((key, (envelope, initialize_cursor, message_bytes, completed, committed))) = queued.remove(index)
        {
            let closing_route = matches!(&envelope.event, ClientEvent::ClientClosed | ClientEvent::ReassemblyRejected);
            let boundary = ingress_generation_boundary(&envelope.event);
            let mut locked = if boundary || envelope.cursor.is_some() {
                Some(state.lock().await)
            } else {
                None
            };
            let admitted = locked.as_ref().and_then(|state| {
                envelope.cursor.as_deref().and_then(|cursor| state.client_segment_reassembler.replay.admission(cursor))
            });
            if closing_route && let Some(state) = locked.as_mut() {
                let stream = key.1.as_ref().or_else(|| tracker.legacy_stream_id(&key.0));
                // The reader can already have observed a later initialize. Only
                // retire identities bound by this serialized ingress owner.
                state.client_segment_reassembler.replay.retire_route(&key.0, stream);
                if key.1.is_none() && let Some(stream) = stream {
                    state.client_segment_reassembler.invalidate_stream(&key.0, stream);
                    state.invalidate_client_message_stream(&key.0, stream);
                }
            }
            if !boundary {
                locked = None;
            }
            let receipts = (completed, committed, admitted);
            let cursor = initialize_cursor.clone();
            let effect = tracker.handle_message(envelope, initialize_cursor, message_bytes, &reservations);
            if let Some(state) = locked.as_mut() {
                let replay = &mut state.client_segment_reassembler.replay;
                match &effect {
                    Ok(IngressEffect::Opening(open)) => {
                        if let Some(cursor) = cursor {
                            replay.bind_initialize(&cursor, &key.0, &open.key.1, key.1.is_none());
                        }
                    }
                    Ok(IngressEffect::Closing((client, stream))) if !closing_route => {
                        replay.retire_route(client, Some(stream));
                    }
                    _ => {}
                }
            }
            drop(locked);
            match effect {
                Ok(IngressEffect::Ready) =>
                    complete_ingress(&tracker, key, receipts, &mut uncommitted, &commits),
                Ok(IngressEffect::Closing(stream)) => { closing.insert(stream, (key, receipts)); }
                Ok(IngressEffect::Opening(open)) => {
                    reservations.streams += open.reservations.streams;
                    reservations.identities += open.reservations.identities;
                    reservations.bytes += open.reservations.bytes;
                    opening.insert(key.clone());
                    waiting_to_open.push((key, open, receipts));
                }
                Err(error) => {
                    let _ = receipts.0.send(Err(error));
                    return;
                }
            }
            continue;
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            next = ingress.recv() => {
                let Some((envelope, initialize_cursor, message_bytes, completed, committed)) = next else { return };
                let key = (envelope.client_id.clone(), envelope.stream_id.clone());
                queued.push_back((key, (envelope, initialize_cursor, message_bytes, completed, committed)));
            }
            result = tracker.bookkeep_ingress() => match result {
                Ok(IngressTrackerEvent::Closed(stream)) => {
                    if let Some((key, receipts)) = closing.remove(&stream) {
                        complete_ingress(&tracker, key, receipts, &mut uncommitted, &commits);
                    }
                }
                Ok(IngressTrackerEvent::WriterStopped) => {}
                Err(Stopped) => return,
            },
            Some((key, open, receipts, result)) = opens.next() => {
                opening.remove(&key);
                reservations.streams -= open.reservations.streams;
                reservations.identities -= open.reservations.identities;
                reservations.bytes -= open.reservations.bytes;
                let result = match result {
                    Ok(()) => tracker.finish_open(*open),
                    Err(error) => Err(error),
                };
                match result {
                    Ok(()) => complete_ingress(&tracker, key, receipts, &mut uncommitted, &commits),
                    Err(error) => {
                        let _ = receipts.0.send(Err(error));
                        return;
                    }
                }
            }
            Some((key, committed)) = commits.next() => {
                if !committed { return; }
                if let Some(count) = uncommitted.get_mut(&key) {
                    *count -= 1;
                    if *count == 0 { uncommitted.remove(&key); }
                }
            }
            _ = idle_sweep.tick() => {
                // Linearize ACK publication and expiry without asking the
                // reader to wait for backpressured stream lifecycle work.
                let mut state = state.lock().await;
                for (key, activity_at) in std::mem::take(&mut state.last_ack_activity_by_stream) {
                    tracker.record_ack_activity(&key, activity_at);
                }
                for key in tracker.expired_client_keys() {
                    if let Some(activity) = state.client_segment_reassembler.chunk_activity(&key) {
                        tracker.record_ack_activity(&key, activity);
                    }
                }
                for (client, stream) in tracker.expired_client_keys() {
                    let key = (client.clone(), Some(stream.clone()));
                    if uncommitted.keys().any(|other| ingress_keys_conflict(&key, other)) {
                        continue;
                    }
                    state.client_segment_reassembler.invalidate_stream(&client, &stream);
                    state.invalidate_client_message_stream(&client, &stream);
                    state.client_segment_reassembler.replay.retire_route(&client, Some(&stream));
                    tracker.close_client(&(client, stream), "idle_expired");
                }
            }
        }
    }
}
