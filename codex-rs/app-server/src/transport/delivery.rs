//! Bounded staging and writer handoff shared by all external transports.

use super::ConnectionId;
use super::OutgoingMessage;
use super::QueuedOutgoingMessage;
use super::StdioOutboundDrain;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::overloaded_error;
use codex_app_server_transport::OutgoingError;
use codex_app_server_transport::REMOTE_CONTROL_REASSEMBLED_MAX_BYTES;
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
}

pub(super) struct StdioDelivery {
    sender: mpsc::Sender<Arc<Mutex<Option<StdioStagedMessage>>>>,
    tail: Weak<Mutex<Option<StdioStagedMessage>>>,
    bytes: Arc<tokio::sync::Semaphore>,
    frame_reserve: Arc<tokio::sync::Semaphore>,
}

const STDIO_DELIVERY_BYTES: usize = 16 * 1024 * 1024;
const STDIO_COALESCED_TEXT_BYTES: usize = 64 * 1024;
// Account for each handoff node as well as its payload. A small-message burst
// must not retire the entire stdio session at 128 frames while bytes are free.
const STDIO_STAGED_MESSAGE_BYTES: usize = 1024;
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
            STDIO_DELIVERY_BYTES / STDIO_STAGED_MESSAGE_BYTES + 1,
        );
        let bytes = Arc::new(tokio::sync::Semaphore::new(STDIO_DELIVERY_BYTES));
        // Native transports retain one indivisible oversized-frame slot.
        // Remote can split the same one-message byte allowance across a
        // reconnect burst without increasing the queue or wire limits.
        let reserve_limit = if remote { REMOTE_CONTROL_REASSEMBLED_MAX_BYTES } else { 1 };
        let frame_reserve = Arc::new(tokio::sync::Semaphore::new(reserve_limit));
        let drained_bytes = Arc::clone(&bytes);
        let drained_reserve = Arc::clone(&frame_reserve);
        let shutdown = shutdown.clone();
        let encode_limit = if remote {
            REMOTE_PREPARED_JSON_BYTES
        } else {
            STDIO_DELIVERY_BYTES
        };
        delivery_tasks.spawn(async move {
            // The lease also covers dequeued frames and frames already
            // handed to the native writer, not just this channel's length.
            let idle = || {
                drained_bytes.available_permits() == STDIO_DELIVERY_BYTES
                    && drained_reserve.available_permits() == reserve_limit
            };
            let complete = loop {
                let next = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => {
                        if drain.is_some() {
                            receiver.close();
                        }
                        break idle();
                    }
                    next = receiver.recv() => next,
                };
                let Some(queued) = next else {
                    break true;
                };
                let message = match queued.lock() {
                    Ok(mut queued) => queued.take(),
                    Err(_) => { shutdown.cancel(); break false; }
                };
                let Some(StdioStagedMessage { mut message, credit, .. }) = message else {
                    shutdown.cancel();
                    break false;
                };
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
                    result = writer.reserve() => {
                        let Ok(slot) = result else { shutdown.cancel(); break false };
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
        }
    }

    fn try_reserve_remote_response(
        &self,
        remote_preview: bool,
        message: &OutgoingMessage,
        size: usize,
        error: tokio::sync::TryAcquireError,
    ) -> Option<tokio::sync::OwnedSemaphorePermit> {
        if remote_preview
            && matches!(error, tokio::sync::TryAcquireError::NoPermits)
            && matches!(message, OutgoingMessage::Response(_))
        {
            // Charge the whole node, including when the primary budget
            // covered its payload but not the bookkeeping minimum.
            Arc::clone(&self.frame_reserve)
                .try_acquire_many_owned(size.max(STDIO_STAGED_MESSAGE_BYTES) as u32)
                .ok()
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
        // Harness phases are current state, not a log. Only supersede an
        // adjacent, still-queued Remote snapshot with the same active flags.
        // Its node already holds at least this much credit, even at saturation.
        if remote_preview
            && size <= STDIO_STAGED_MESSAGE_BYTES
            && let Some(key) = active_snapshot_key(&message)
            && let Some(tail) = self.tail.upgrade()
        {
            let Ok(mut queued) = tail.lock() else {
                return false;
            };
            if let Some(queued) = queued.as_mut()
                && !queued.single_frame
                && active_snapshot_key(&queued.message) == Some(key)
            {
                queued.message = message;
                return true;
            }
        }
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
            match Arc::clone(&self.frame_reserve).try_acquire_many_owned(charge) {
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
                        self.try_reserve_remote_response(remote_preview, &message.message, size, error)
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
        if let Some(tail) = self.tail.upgrade() {
            let Ok(mut queued) = tail.lock() else {
                return false;
            };
            if let Some(queued) = queued.as_mut()
                && !single_frame
                && !queued.single_frame
                && coalesce_stdio_text(&mut queued.message, &message, remote_preview)
            {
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
                        self.try_reserve_remote_response(remote_preview, &message.message, size, error)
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
        })));
        slot.send(Arc::clone(&queued));
        self.tail = Arc::downgrade(&queued);
        true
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

fn active_snapshot_key(
    message: &QueuedOutgoingMessage,
) -> Option<(&str, &[codex_app_server_protocol_types::ThreadActiveFlag])> {
    use codex_app_server_protocol_types::ServerNotification;
    use codex_app_server_protocol_types::ThreadStatus;

    if message.write_complete_tx.is_some() || message.encoded_json.is_some() {
        return None;
    }
    let OutgoingMessage::AppServerNotification(ServerNotification::ThreadStatusChanged(notice)) =
        &message.message
    else {
        return None;
    };
    let ThreadStatus::Active { active_flags, .. } = &notice.status else {
        return None;
    };
    Some((&notice.thread_id, active_flags))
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
