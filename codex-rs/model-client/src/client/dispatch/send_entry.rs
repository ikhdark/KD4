//! Owns what is recorded at the moment a request enters the socket.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_turn_timing::TurnTimingState;
use codex_turn_timing::startup_timing::StartupTimingState;

use crate::client::PromptContextMeasurementDispatch;
use crate::client::PromptContextMeasurements;
use crate::client::attempt::ModelAttemptClock;
use crate::client_common::ResponseAttemptIdentity;

/// Encoded request bytes with their digest, held until the send is attempted.
pub(super) type PreparedPayload = Arc<StdMutex<Option<(bytes::Bytes, Option<String>)>>>;

/// What the transport callback proves to the dispatcher.
#[derive(Clone, Default)]
pub(super) struct SendEvidence {
    /// Conservative at send entry; the socket owner can prove non-dispatch.
    pub(super) possibly_sent: Arc<AtomicBool>,
    pub(super) dispatched_request: Arc<OnceLock<bytes::Bytes>>,
    pub(super) measurement_dispatch: Arc<StdMutex<Option<PromptContextMeasurementDispatch>>>,
}

pub(super) struct SendEntryRecorder {
    pub(super) evidence: SendEvidence,
    pub(super) prepared: PreparedPayload,
    pub(super) identity: ResponseAttemptIdentity,
    pub(super) clock: ModelAttemptClock,
    pub(super) timing: Option<Weak<TurnTimingState>>,
    pub(super) startup_timing: Option<Arc<StartupTimingState>>,
    pub(super) measurement_owner: Arc<StdMutex<PromptContextMeasurements>>,
    pub(super) logical_transport_id: Option<String>,
    pub(super) used_startup_dial: bool,
    pub(super) diagnostic_connection_id: Option<String>,
    pub(super) startup_connection_id: Option<String>,
    pub(super) connection_reused: bool,
}

impl SendEntryRecorder {
    pub(super) fn record(&self) {
        let identity = &self.identity;
        self.evidence.possibly_sent.store(true, Ordering::Release);
        let payload = self.prepared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some((request_bytes, digest)) = payload {
            let dispatch = self.measurement_owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .begin(identity.physical_attempt_id.clone());
            *self.evidence.measurement_dispatch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(dispatch);
            if let Some(timing) = self.timing.as_ref().and_then(Weak::upgrade)
                && let Some(digest) = digest
            {
                timing.record_model_request_payload_digest(
                    &identity.sampling_request_id,
                    &identity.physical_attempt_id,
                    digest,
                    request_bytes.len(),
                );
            }
            let _ = self.evidence.dispatched_request.set(request_bytes);
        }
        self.clock.mark_dispatch_ready();
        if let Some(timing) =
            self.timing.as_ref().and_then(Weak::upgrade)
        {
            timing.mark_model_attempt_dispatched(
                &identity.sampling_request_id,
                &identity.physical_attempt_id,
                false,
            );
            timing.record_startup_dial_transport_attempt(
                "websocket",
                self.used_startup_dial,
                self.diagnostic_connection_id.as_deref(),
                &identity.physical_attempt_id,
            );
        }
        tracing::info!(target: "codex_core::client",
            { event.name = "codex.model_transport_identity",
            transport = "websocket",
            logical_request_id = self.logical_transport_id.as_deref(),
            sampling_request_id = %identity.sampling_request_id,
            physical_attempt_id = %identity.physical_attempt_id,
            connection_reused = self.connection_reused },
            "model transport identity at send attempt"
        );
        if let Some(timing) = &self.startup_timing {
            timing.freeze_at_first_transport_attempt(
                self.startup_connection_id.as_deref(), "websocket",
                Some(identity.physical_attempt_id.as_str()),
            );
        }
    }
}
