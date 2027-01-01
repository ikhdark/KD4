//! Bounded staging and writer handoff shared by all external transports.

mod output_pacing;
mod queued_text;
mod shown_state;
mod superseded;
mod text_order;

use self::output_pacing::OutputPacer;
use self::queued_text::QueuedText;
use self::queued_text::TextAdmission;
use self::queued_text::queued_item;
use self::shown_state::ShownState;
use self::superseded::QueuedSnapshots;
use self::text_order::streamed_text;
use super::ConnectionId;
use super::OutgoingMessage;
use super::QueuedOutgoingMessage;
use super::StdioOutboundDrain;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::overloaded_error;
use codex_app_server_transport::OutgoingError;
use codex_app_server_transport::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

struct StdioStagedMessage {
    message: QueuedOutgoingMessage,
    credit: tokio::sync::OwnedSemaphorePermit,
    single_frame: bool,
    /// The credit only holds the place of a second oversized frame. The consumer
    /// exchanges it once the first one is written.
    waits_for_frame_reserve: bool,
}

/// Emptied by the consumer, or by staging when the message became unnecessary.
type QueuedNode = Mutex<Option<StdioStagedMessage>>;

pub(super) struct StdioDelivery {
    sender: mpsc::Sender<Arc<Mutex<Option<StdioStagedMessage>>>>,
    tail: Weak<Mutex<Option<StdioStagedMessage>>>,
    bytes: Arc<tokio::sync::Semaphore>,
    frame_reserve: Arc<tokio::sync::Semaphore>,
    /// One oversized frame may wait for the reserve of a local connection.
    waiting_frame: Arc<tokio::sync::Semaphore>,
    shown: ShownState,
    snapshots: QueuedSnapshots,
    text: QueuedText,
}

const STDIO_DELIVERY_BYTES: usize = 16 * 1024 * 1024;
const STDIO_COALESCED_TEXT_BYTES: usize = 64 * 1024;
// Live assistant text stops using the last part of a connection's staging,
// so turn ends, questions and completed items still fit.
const TEXT_HEADROOM_BYTES: usize = STDIO_DELIVERY_BYTES / 4;
// Account for each handoff node as well as its payload. A small-message burst
// must not retire the entire stdio session at 128 frames while bytes are free.
const STDIO_STAGED_MESSAGE_BYTES: usize = 1024;
const LOCAL_WRITER_FRAMES: usize = 16;
const REMOTE_PREPARED_JSON_BYTES: usize = 16 * 1024;

impl StdioDelivery {
    pub(super) fn start(
        connection_id: ConnectionId,
        writer: mpsc::Sender<QueuedOutgoingMessage>,
        shutdown: &CancellationToken,
        drain: Option<StdioOutboundDrain>,
        remote: bool,
        delivery_tasks: &mut tokio::task::JoinSet<()>,
    ) -> Self {
        let (sender, mut receiver) = mpsc::channel::<Arc<Mutex<Option<StdioStagedMessage>>>>(
            // A withdrawn snapshot returns its credit but keeps its slot until
            // the consumer passes it, so slots must outnumber credited nodes.
            2 * STDIO_DELIVERY_BYTES / STDIO_STAGED_MESSAGE_BYTES + 1,
        );
        let bytes = Arc::new(tokio::sync::Semaphore::new(STDIO_DELIVERY_BYTES));
        // Native transports retain one indivisible oversized-frame slot.
        // Remote can split the same one-message byte allowance across a
        // reconnect burst without increasing the queue or wire limits.
        let reserve_limit = if remote { REMOTE_CONTROL_REASSEMBLED_MAX_BYTES } else { 1 };
        let frame_reserve = Arc::new(tokio::sync::Semaphore::new(reserve_limit));
        let drained_bytes = Arc::clone(&bytes);
        let drained_reserve = Arc::clone(&frame_reserve);
        let waiting_frame = Arc::new(tokio::sync::Semaphore::new(1));
        let drained_waiting = Arc::clone(&waiting_frame);
        let shutdown = shutdown.clone();
        let encode_limit = if remote {
            REMOTE_PREPARED_JSON_BYTES
        } else {
            STDIO_DELIVERY_BYTES
        };
        // What the writer holds can no longer be joined or withdrawn, so a local
        // client that stops reading must not fill its whole channel.
        let free_slots = if remote {
            1
        } else {
            writer.max_capacity().saturating_sub(LOCAL_WRITER_FRAMES).max(1)
        };
        delivery_tasks.spawn(async move {
            // The lease also covers dequeued frames and frames already
            // handed to the native writer, not just this channel's length.
            let idle = || {
                drained_bytes.available_permits() == STDIO_DELIVERY_BYTES
                    && drained_reserve.available_permits() == reserve_limit
                    && drained_waiting.available_permits() == 1
            };
            let mut pacer = OutputPacer::default();
            let mut ready = VecDeque::new();
            let complete = loop {
                let staged = if let Some(staged) = ready.pop_front() {
                    staged
                } else {
                    let next = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => {
                            if drain.is_some() {
                                receiver.close();
                            }
                            break idle();
                        }
                        _ = pacer.due() => {
                            pacer.release_due(tokio::time::Instant::now(), &mut ready);
                            continue;
                        }
                        next = receiver.recv() => next,
                    };
                    let Some(queued) = next else {
                        pacer.release_all(tokio::time::Instant::now(), &mut ready);
                        if ready.is_empty() {
                            break true;
                        }
                        continue;
                    };
                    let staged = match queued.lock() {
                        Ok(mut queued) => queued.take(),
                        Err(_) => { shutdown.cancel(); break false; }
                    };
                    // Withdrawn in favor of a newer snapshot further back.
                    let Some(staged) = staged else { continue };
                    if remote {
                        pacer.push(staged, tokio::time::Instant::now(), &mut ready);
                        continue;
                    }
                    staged
                };
                let StdioStagedMessage { mut message, mut credit, waits_for_frame_reserve, .. } = staged;
                if waits_for_frame_reserve {
                    credit = tokio::select! {
                        biased;
                        _ = shutdown.cancelled() => break false,
                        reserve = Arc::clone(&drained_reserve).acquire_owned() => match reserve {
                            Ok(reserve) => reserve,
                            Err(_) => { shutdown.cancel(); break false; }
                        },
                    };
                }
                if remote {
                    codex_app_server_transport::observe_remote_response(
                        "mobile_response_staging_dequeued", connection_id.0, &message.message,
                    );
                }
                // Remote framing reuses prepared small JSON messages; larger
                // messages retain only their wire length until replay admission.
                let encoded_bytes = match message.prepare_stdio_json(encode_limit) {
                    Ok(encoded_bytes) => encoded_bytes,
                    Err(error) => {
                        warn!(
                            target: super::TRANSPORT_TARGET,
                            ?connection_id,
                            %error,
                            "failed to encode bounded stdio output"
                        );
                        shutdown.cancel();
                        break false;
                    }
                };
                if encoded_bytes > STDIO_DELIVERY_BYTES {
                    let (message_kind, request_id) = frame_identity(&message.message);
                    warn!(
                        target: super::TRANSPORT_TARGET,
                        ?connection_id,
                        message_kind,
                        ?request_id,
                        encoded_bytes,
                        "streaming stdio output larger than the staging budget"
                    );
                }
                // Carry staging credit into the writer rather than releasing
                // it on dequeue. This includes validated oversized frames.
                if let Some(encoded) = &mut message.encoded_json {
                    encoded.delivery_credit = Some(credit);
                }
                if remote {
                    codex_app_server_transport::observe_remote_response(
                        "mobile_response_writer_offered", connection_id.0, &message.message,
                    );
                }
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break false,
                    result = writer.reserve_many(free_slots) => {
                        let Some(slot) = result.ok().and_then(|mut slots| slots.next()) else {
                            shutdown.cancel();
                            break false;
                        };
                        if remote {
                            codex_app_server_transport::observe_remote_response(
                                "mobile_response_writer_admitted", connection_id.0, &message.message,
                            );
                        }
                        slot.send(message);
                    }
                }
            };
            // Closing staging is not a physical-delivery barrier. Wait for
            // the writer-held credits before reporting this owner retired.
            let drained = tokio::select! {
                biased;
                _ = shutdown.cancelled() => false,
                _ = async {
                    let _bytes = drained_bytes.acquire_many(STDIO_DELIVERY_BYTES as u32).await;
                    let _reserve = drained_reserve.acquire_many(reserve_limit as u32).await;
                } => true,
            };
            if let Some(drain) = drain
                && !(complete && (drained || idle()))
            {
                drain.mark_incomplete();
            }
        });
        StdioDelivery {
            sender,
            tail: Weak::new(),
            bytes,
            frame_reserve,
            waiting_frame,
            shown: ShownState::default(),
            snapshots: QueuedSnapshots::default(),
            text: QueuedText::default(),
        }
    }

    fn try_reserve_essential(
        &self,
        remote_preview: bool,
        message: &OutgoingMessage,
        size: usize,
        error: tokio::sync::TryAcquireError,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        if !matches!(error, tokio::sync::TryAcquireError::NoPermits) || !is_essential(message) {
            return None;
        }
        let reserve = Arc::clone(&self.frame_reserve);
        if remote_preview {
            // Charge the whole node, including when the primary budget
            // covered its payload but not the bookkeeping minimum.
            reserve.try_acquire_many_owned(size.max(STDIO_STAGED_MESSAGE_BYTES) as u32).ok()
        } else if self.waiting_frame.available_permits() > 0 {
            // A local connection has one place beyond its budget. A frame that already
            // waits for it comes first.
            reserve.try_acquire_owned().ok()
        } else {
            None
        }
    }

    pub(super) fn try_send(
        &mut self,
        connection_id: ConnectionId,
        is_stdio: bool,
        remote_preview: bool,
        mut message: QueuedOutgoingMessage,
    ) -> bool {
        if remote_preview && self.shown.is_repeat(&message) {
            return true;
        }
        let join = match self.text.admit(&message.message) {
            TextAdmission::Queue { join } => join,
            TextAdmission::LeaveToCompletion => return true,
            TextAdmission::Unrecoverable => {
                warn!(
                    target: super::TRANSPORT_TARGET,
                    ?connection_id,
                    "turn ended without completing a message that was cut short"
                );
                return false;
            }
        };
        let snapshot = self.snapshots.withdraw_older(&message);
        let text = queued_item(&message.message);
        // Size remote frames up to the actual wire limit so concurrent
        // replies can share the reserve without undercharging large values.
        let probe_limit = if remote_preview {
            REMOTE_CONTROL_REASSEMBLED_MAX_BYTES
        } else {
            STDIO_DELIVERY_BYTES
        };
        let mut size = codex_app_server_transport::serialized_request_bytes_up_to(
            &message.message,
            probe_limit,
        );
        let short = |bytes: &tokio::sync::Semaphore| {
            bytes.available_permits() < size.saturating_add(TEXT_HEADROOM_BYTES)
        };
        if short(&self.bytes) {
            self.text.withdraw_repeated();
        }
        if short(&self.bytes) && self.text.cut_short(&message.message) {
            return true;
        }
        let mut waits_for_frame_reserve = false;
        let oversized_credit = if size > STDIO_DELIVERY_BYTES {
            let charge = if remote_preview {
                if size > probe_limit {
                    warn_stdio_rejected_frame(connection_id, &message.message, size, probe_limit, FrameRejection::RemoteFrameLimit);
                    return false;
                }
                size as u32
            } else {
                1
            };
            // A frame behind the waiting one must not take the reserve first:
            // the consumer would wait for a frame that it has not reached.
            let reserve = if self.waiting_frame.available_permits() == 0 {
                Err(tokio::sync::TryAcquireError::NoPermits)
            } else {
                Arc::clone(&self.frame_reserve).try_acquire_many_owned(charge)
            };
            let reserve = match reserve {
                Err(error) if !remote_preview => {
                    let place = Arc::clone(&self.waiting_frame).try_acquire_owned();
                    waits_for_frame_reserve = place.is_ok();
                    place.map_err(|_| error)
                }
                reserve => reserve,
            };
            match reserve {
                Ok(credit) => Some(credit),
                Err(error) => {
                    warn_stdio_rejected_frame(
                        connection_id,
                        &message.message,
                        size,
                        probe_limit,
                        FrameRejection::OversizedFrameCredit,
                    );
                    let OutgoingMessage::Response(response) = message.message else {
                        return false;
                    };
                    if !is_stdio
                        || !matches!(error, tokio::sync::TryAcquireError::NoPermits)
                        || !response.retryable_history_page
                        || message.write_complete_tx.is_some()
                    {
                        return false;
                    }
                    // Keep the admitted frame and its physical-flush credit.
                    // Discard only the unadmitted read-only value; the caller
                    // gets an ordinary, same-ID retryable error in wire order.
                    message = QueuedOutgoingMessage::new(OutgoingMessage::Error(OutgoingError {
                        id: response.id,
                        error: overloaded_error(
                            OverloadReason::TransportEgress,
                            "Another large response is being delivered; retry the history page.",
                        ),
                    }));
                    size = codex_app_server_transport::serialized_request_bytes_up_to(
                        &message.message,
                        STDIO_DELIVERY_BYTES,
                    );
                    // Even the error is bounded; a client ID can be large.
                    if size > STDIO_DELIVERY_BYTES {
                        return false;
                    }
                    None
                }
            }
        } else {
            None
        };
        let (mut credit, mut single_frame) = if let Some(credit) = oversized_credit {
            (credit, true)
        } else {
            match Arc::clone(&self.bytes).try_acquire_many_owned(size.max(1) as u32) {
                Ok(credit) => (credit, false),
                Err(error) => {
                    let Some(credit) =
                        self.try_reserve_essential(remote_preview, &message.message, size, error)
                    else {
                        warn_stdio_rejected_frame(
                            connection_id,
                            &message.message,
                            size,
                            probe_limit,
                            FrameRejection::PayloadByteCredit,
                        );
                        return false;
                    };
                    (credit, true)
                }
            }
        };
        // mpsc does not expose a mutable queued tail. The handoff node permits
        // adjacent text to append only until the existing consumer takes it.
        // No lock survives encoding, a capacity wait or a physical write.
        // Remote text also joins its own item behind other threads' messages.
        if let Some(open) = if remote_preview { join } else { self.tail.upgrade() } {
            let Ok(mut queued) = open.lock() else {
                return false;
            };
            if let Some(queued) = queued.as_mut()
                && !single_frame
                && !queued.single_frame
                && coalesce_stdio_text(&mut queued.message, &message, remote_preview)
            {
                // The joined text shares one envelope. Escaping expands a byte
                // of it to six at most.
                let appended = streamed_text(&message.message)
                    .map_or(size, |(_, delta)| delta.len().saturating_mul(6).min(size));
                drop(credit.split(size.saturating_sub(appended)));
                queued.credit.merge(credit);
                return true;
            }
        }
        // Coalesced fragments share their existing node; charge this minimum
        // only for a new node, retaining the physical-flush credit lifetime.
        if !single_frame && size < STDIO_STAGED_MESSAGE_BYTES {
            match Arc::clone(&self.bytes)
                .try_acquire_many_owned((STDIO_STAGED_MESSAGE_BYTES - size.max(1)) as u32)
            {
                Ok(overhead) => credit.merge(overhead),
                Err(error) => {
                    let Some(reserve) =
                        self.try_reserve_essential(remote_preview, &message.message, size, error)
                    else {
                        warn_stdio_rejected_frame(
                            connection_id,
                            &message.message,
                            size,
                            probe_limit,
                            FrameRejection::NodeByteCredit,
                        );
                        return false;
                    };
                    credit = reserve;
                    single_frame = true;
                }
            }
        }
        let Ok(slot) = self.sender.try_reserve() else {
            return false;
        };
        if remote_preview {
            codex_app_server_transport::observe_remote_response(
                "mobile_response_staging_admitted",
                connection_id.0,
                &message.message,
            );
        }
        let queued = Arc::new(Mutex::new(Some(StdioStagedMessage {
            message,
            credit,
            single_frame,
            waits_for_frame_reserve,
        })));
        slot.send(Arc::clone(&queued));
        if let Some(key) = snapshot {
            self.snapshots.note_queued(key, &queued);
        }
        if let Some((item, message_piece)) = text {
            self.text.note_queued(item, message_piece, &queued);
        }
        self.tail = Arc::downgrade(&queued);
        true
    }
}

/// What a client cannot recover from a later message, or is waiting for.
fn is_essential(message: &OutgoingMessage) -> bool {
    use codex_app_server_protocol_types::ServerNotification;

    match message {
        OutgoingMessage::Response(_) | OutgoingMessage::Error(_) | OutgoingMessage::Request(_) => true,
        OutgoingMessage::AppServerNotification(notification) => match notification {
            ServerNotification::TurnCompleted(_)
            | ServerNotification::ThreadStatusChanged(_)
            | ServerNotification::Error(_) => true,
            // The full text of a reply whose live text may have been cut short.
            ServerNotification::ItemCompleted(notice) => {
                matches!(notice.item, ThreadItem::AgentMessage { .. })
            }
            _ => false,
        },
    }
}

fn frame_identity(message: &OutgoingMessage) -> (&'static str, Option<&RequestId>) {
    match message {
        OutgoingMessage::Response(response) => ("response", Some(&response.id)),
        OutgoingMessage::Error(error) => ("error", Some(&error.id)),
        OutgoingMessage::Request(_) => ("request", None),
        OutgoingMessage::AppServerNotification(_) => ("notification", None),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameRejection {
    RemoteFrameLimit,
    OversizedFrameCredit,
    PayloadByteCredit,
    NodeByteCredit,
}

impl FrameRejection {
    fn as_str(self) -> &'static str {
        match self {
            Self::RemoteFrameLimit => "remote_frame_limit",
            Self::OversizedFrameCredit => "oversized_frame_credit",
            Self::PayloadByteCredit => "payload_byte_credit",
            Self::NodeByteCredit => "node_byte_credit",
        }
    }
}

fn warn_stdio_rejected_frame(
    connection_id: ConnectionId,
    message: &OutgoingMessage,
    size_probe: usize,
    size_probe_limit: usize,
    reason: FrameRejection,
) {
    let (message_kind, request_id) = frame_identity(message);
    let request_id = request_id.filter(|id| match id {
        RequestId::Integer(_) => true,
        RequestId::String(id) => id.len() <= 128 && id.bytes().all(|byte| byte.is_ascii_graphic()),
    });
    warn!(
        target: super::TRANSPORT_TARGET,
        ?connection_id,
        message_kind,
        ?request_id,
        measured_bytes = ?(size_probe != usize::MAX).then_some(size_probe),
        size_probe_limit,
        reason = reason.as_str(),
        "stdio staging credit refused outgoing frame"
    );
}

fn coalesce_stdio_text(
    left: &mut QueuedOutgoingMessage,
    right: &QueuedOutgoingMessage,
    remote_preview: bool,
) -> bool {
    // Receipts and all non-text/lifecycle messages remain exact wire boundaries.
    // Canonical publication and output recovery remain with upstream owners.
    if left.write_complete_tx.is_some()
        || right.write_complete_tx.is_some()
        || left.encoded_json.is_some()
        || right.encoded_json.is_some()
    {
        return false;
    }
    let (
        OutgoingMessage::AppServerNotification(left),
        OutgoingMessage::AppServerNotification(right),
    ) = (&mut left.message, &right.message)
    else {
        return false;
    };
    macro_rules! append {
        ($a:ident, $b:ident $(, $part:ident)?) => {{
            if $a.thread_id != $b.thread_id || $a.turn_id != $b.turn_id
                || $a.item_id != $b.item_id $(|| $a.$part != $b.$part)?
                || $b.delta.len() > STDIO_COALESCED_TEXT_BYTES.saturating_sub($a.delta.len())
            {
                false
            } else {
                $a.delta.push_str(&$b.delta);
                true
            }
        }};
    }
    use codex_app_server_protocol_types::ServerNotification;
    match (left, right) {
        (ServerNotification::AgentMessageDelta(a), ServerNotification::AgentMessageDelta(b))
            if a.source_occurrence.is_none()
                && b.source_occurrence.is_none()
                && a.replayed == b.replayed =>
        {
            append!(a, b)
        }
        (
            ServerNotification::ReasoningSummaryTextDelta(a),
            ServerNotification::ReasoningSummaryTextDelta(b),
        ) => append!(a, b, summary_index),
        (ServerNotification::ReasoningTextDelta(a), ServerNotification::ReasoningTextDelta(b)) => {
            append!(a, b, content_index)
        }
        (
            ServerNotification::CommandExecutionOutputDelta(a),
            ServerNotification::CommandExecutionOutputDelta(b),
        ) if a.stream == b.stream
            && a.decoding_lossy == b.decoding_lossy
            && match (&a.display, &b.display) {
                (None, None) => true,
                (Some(left), Some(right)) => {
                    left.incarnation == right.incarnation
                        && left.replayed == right.replayed
                        && !right.gap
                        && !right.truncated
                        && (left.sequence as usize + a.delta.len()) == right.sequence as usize
                }
                _ => false,
            }
            && (!remote_preview
                || b.delta.len()
                    <= codex_app_server_transport::REMOTE_PREVIEW_FIELD_BYTES
                        .saturating_sub(a.delta.len())) =>
        {
            append!(a, b)
        }
        _ => false,
    }
}
