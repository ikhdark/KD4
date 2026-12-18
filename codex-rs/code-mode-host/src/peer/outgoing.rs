//! Frame admission, encoding and delivery for the host peer.

use std::sync::Arc;

use codex_code_mode_protocol::host::DelegateRequest;
use codex_code_mode_protocol::host::EncodedFrame;
use codex_code_mode_protocol::host::HostResponse;
use codex_code_mode_protocol::host::HostToClient;
use codex_code_mode_protocol::host::RequestId;
use codex_code_mode_protocol::host::WireContentItem;
use codex_code_mode_protocol::host::WireResult;
use codex_code_mode_protocol::host::WireRuntimeResponse;
use codex_code_mode_protocol::host::WireWaitOutcome;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;

use super::HostPeer;
use super::OutgoingFrame;
use super::PeerSendError;

const INLINE_DATA_STRING_BYTES: usize = 4 * 1024;
const INLINE_DATA_ITEMS: usize = 16;

impl HostPeer {
    pub(crate) fn send(&self, message: HostToClient) -> Result<(), PeerSendError> {
        let frame = self.prepare_frame(&message)?;
        self.send_frame(frame)
    }

    /// Timing evidence can be dropped under pressure; it cannot close the
    /// connection, consume mandatory-control reserves, or stall a cell.
    pub(crate) fn send_optional_observation(&self, message: HostToClient) {
        if let Ok(frame) = self.prepare_frame(&message) {
            let _ = self.outgoing_tx.try_send(frame);
        }
    }

    pub(super) fn send_mandatory_control(&self, message: HostToClient, reservation: OwnedSemaphorePermit) {
        if self.is_disconnected() {
            return;
        }
        let result = self.prepare_frame(&message).and_then(|mut frame| {
            // Admission is reusable only once its control obligation leaves
            // the queue/writer, not merely once the producer enqueues it.
            frame._slot = Some(reservation);
            self.send_frame(frame)
        });
        if let Err(error) = result {
            self.fail(format!("code-mode mandatory control delivery failed: {error}"));
        }
    }

    fn prepare_frame(&self, message: &HostToClient) -> Result<OutgoingFrame, PeerSendError> {
        let control = matches!(
            message,
            HostToClient::CancelDelegateRequest { .. } | HostToClient::CellClosed { .. }
        );
        self.prepare_frame_with_budget(
            message,
            if control { &self.control_bytes } else { self.data_budget(message) },
            !control,
        )
    }

    fn data_budget(&self, message: &HostToClient) -> &Arc<Semaphore> {
        // Overload receipts have a separate small byte budget, but still use
        // ordinary frame slots. They cannot exhaust reserved delivery room.
        match message {
            HostToClient::Response { result: WireResult::Err { .. }, .. }
            | HostToClient::InitialResponse { result: WireResult::Err { .. }, .. } => &self.failure_bytes,
            _ => &self.outgoing_bytes,
        }
    }

    fn acquire_data_slot(&self) -> Result<OwnedSemaphorePermit, PeerSendError> {
        Arc::clone(&self.outgoing_slots)
            .try_acquire_owned()
            .map_err(|_| PeerSendError::Payload("outgoing IPC data slots exhausted".into()))
    }

    pub(super) fn prepare_frame_with_budget(
        &self,
        message: &HostToClient,
        budget: &Arc<Semaphore>,
        uses_data_slot: bool,
    ) -> Result<OutgoingFrame, PeerSendError> {
        let slot = uses_data_slot.then(|| self.acquire_data_slot()).transpose()?;
        Self::encode_frame(message, budget, slot)
    }

    pub(super) async fn prepare_data_frame(
        &self,
        mut message: HostToClient,
    ) -> Result<OutgoingFrame, PeerSendError> {
        let slot = self.acquire_data_slot()?;
        if !self.output_attribution {
            match &mut message {
                HostToClient::InitialResponse {
                    result: WireResult::Ok { value },
                    ..
                }
                | HostToClient::Response {
                    result: WireResult::Ok {
                        value: HostResponse::WaitCompleted {
                            outcome:
                                WireWaitOutcome::LiveCell(value)
                                | WireWaitOutcome::MissingCell(value),
                        },
                    },
                    ..
                } => value.discard_output_attribution(),
                _ => {}
            }
        }
        let budget = self.data_budget(&message);
        if is_small_data_frame(&message) {
            return Self::encode_frame(&message, budget, Some(slot));
        }
        let budget = Arc::clone(budget);
        let job = tokio::select! {
            _ = self.disconnected.cancelled() => return Err(PeerSendError::Unavailable("code-mode client connection closed".into())),
            result = Arc::clone(&self.encode_jobs).acquire_owned() => result
                .map_err(|err| PeerSendError::Unavailable(err.to_string()))?,
        };
        let encoding = tokio::task::spawn_blocking(move || {
            let _job = job;
            let message = message;
            Self::encode_frame(&message, &budget, Some(slot))
        });
        // If the observer goes away, the real worker still owns its job and
        // data slot. Encoded byte charges then survive through queue delivery.
        tokio::select! {
            _ = self.disconnected.cancelled() => Err(PeerSendError::Unavailable("code-mode client connection closed".into())),
            result = encoding => match result {
                Ok(frame) => frame,
                Err(err) => {
                    self.fail(format!("code-mode frame encoder failed: {err}"));
                    Err(PeerSendError::Unavailable(err.to_string()))
                }
            },
        }
    }

    fn encode_frame(
        message: &HostToClient,
        budget: &Arc<Semaphore>,
        slot: Option<OwnedSemaphorePermit>,
    ) -> Result<OutgoingFrame, PeerSendError> {
        // Admit capacity before every allocation. Charge twice the capacity
        // during reallocation and hold it through delivery of the frame.
        let mut permit = Arc::clone(budget)
            .try_acquire_many_owned(0)
            .map_err(|err| PeerSendError::Payload(err.to_string()))?;
        let frame = EncodedFrame::encode_with_admission(message, |capacity| {
            let additional = capacity
                .saturating_mul(2)
                .max(256)
                .saturating_sub(permit.num_permits());
            let additional = u32::try_from(additional).map_err(std::io::Error::other)?;
            let extra = Arc::clone(budget)
                .try_acquire_many_owned(additional)
                .map_err(|_| {
                    std::io::Error::other(
                        "outgoing IPC byte budget exhausted; result was not delivered",
                    )
                })?;
            permit.merge(extra);
            Ok(())
        })
        .map_err(|err| PeerSendError::Payload(err.to_string()))?;
        Ok(OutgoingFrame {
            frame,
            _bytes: permit,
            _slot: slot,
        })
    }

    pub(crate) fn respond(&self, id: RequestId, result: Result<HostResponse, String>) {
        let sent = self.send(HostToClient::Response { id, result: WireResult::from_result(result) });
        self.handle_response_delivery(id, sent);
    }

    pub(crate) async fn respond_data(&self, id: RequestId, result: Result<HostResponse, String>) {
        let sent = self.prepare_data_frame(HostToClient::Response {
            id,
            result: WireResult::from_result(result),
        }).await.and_then(|frame| self.send_frame(frame));
        self.handle_response_delivery(id, sent);
    }

    fn handle_response_delivery(&self, id: RequestId, sent: Result<(), PeerSendError>) {
        if let Err(PeerSendError::Payload(err)) = sent
            && let Err(error) = self.send(HostToClient::Response {
                id,
                result: WireResult::Err {
                    message: format!("code-mode host response exceeds the IPC frame limit: {err}"),
                },
            })
        {
            self.fail(format!("cannot deliver code-mode response failure: {error}"));
        }
    }

    pub(super) async fn initial_response(
        &self,
        id: RequestId,
        result: Result<codex_code_mode_protocol::host::WireRuntimeResponse, String>,
    ) {
        let sent = self.prepare_data_frame(HostToClient::InitialResponse {
            id,
            result: WireResult::from_result(result),
        }).await.and_then(|frame| self.send_frame(frame));
        if let Err(PeerSendError::Payload(err)) = sent
            && let Err(error) = self.send(HostToClient::InitialResponse {
                id,
                result: WireResult::Err {
                    message: format!(
                        "code-mode initial response exceeds the IPC frame limit: {err}"
                    ),
                },
            })
        {
            self.fail(format!("cannot deliver code-mode initial response failure: {error}"));
        }
    }

    pub(super) fn send_frame(&self, frame: OutgoingFrame) -> Result<(), PeerSendError> {
        match self.outgoing_tx.try_send(frame) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.fail("code-mode host outgoing queue is full".to_string());
                Err(PeerSendError::Unavailable(
                    "code-mode host outgoing queue is full".to_string(),
                ))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.disconnect();
                Err(PeerSendError::Unavailable(
                    "code-mode client connection closed".to_string(),
                ))
            }
        }
    }
}

// Check only accessible lengths, never scan a large string or recurse into a
// nested argument to decide whether it should be encoded by a worker.
fn is_small_data_frame(message: &HostToClient) -> bool {
    let response = match message {
        HostToClient::Response { result: WireResult::Err { message }, .. }
        | HostToClient::InitialResponse { result: WireResult::Err { message }, .. } => {
            return message.len() <= INLINE_DATA_STRING_BYTES;
        }
        HostToClient::DelegateRequest {
            session_id,
            request: DelegateRequest::Notify { call_id, cell_id, text },
            ..
        } => {
            return session_id.as_str().len()
                .saturating_add(call_id.len())
                .saturating_add(cell_id.as_str().len())
                .saturating_add(text.len()) <= INLINE_DATA_STRING_BYTES;
        }
        HostToClient::InitialResponse { result: WireResult::Ok { value }, .. }
        | HostToClient::Response {
            result: WireResult::Ok { value: HostResponse::WaitCompleted {
                outcome: WireWaitOutcome::LiveCell(value) | WireWaitOutcome::MissingCell(value),
            } },
            ..
        } => value,
        _ => return false,
    };
    let (cell_id, items, error_text) = match response {
        WireRuntimeResponse::Yielded { cell_id, content_items }
        | WireRuntimeResponse::ExplicitYield { cell_id, content_items }
        | WireRuntimeResponse::Terminated { cell_id, content_items } => (cell_id, content_items, None),
        WireRuntimeResponse::Result { cell_id, content_items, error_text, .. } =>
            (cell_id, content_items, error_text.as_deref()),
    };
    if items.len() > INLINE_DATA_ITEMS {
        return false;
    }
    items.iter().fold(
        cell_id.as_str().len().saturating_add(error_text.map_or(0, str::len)),
        |total, item| total.saturating_add(match item {
            WireContentItem::InputText { text } => text.len(),
            // A short text may carry extensive producer records. Let the
            // worker encode and charge the full item instead of scanning them here.
            WireContentItem::AttributedText { .. } => usize::MAX,
            WireContentItem::InputImage { image_url, .. } => image_url.len(),
        }),
    ) <= INLINE_DATA_STRING_BYTES
}
