//! Retained request capture: marker durability, publication ordering and receipt ownership.

use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_api::ResponsesApiRequest;
use codex_api::ResponsesWsRequest;
use codex_protocol::error::Result;
use codex_turn_timing::TurnLocalPhase;
use codex_turn_timing::TurnTimingState;
use tokio::sync::oneshot;

use super::ModelClient;
use crate::client_common::ResponseAttemptIdentity;

/// Identity shared by the durable marker and full local replay capture.
#[derive(Clone, Debug)]
pub struct RetainedRequestIdentity {
    pub attempt: ResponseAttemptIdentity,
    pub turn_id: Option<String>,
    pub selected_representation: &'static str,
    pub has_sampling_boundary: bool,
}

/// The marker deliberately cannot hold request or replay data. The full
/// evidence remains local and excludes transport headers and authentication.
#[derive(Debug)]
pub enum RetainedRequestEvidence {
    PreSendMarker {
        identity: RetainedRequestIdentity,
        model: String,
    },
    Full(Box<RetainedRequestCapture>),
}

#[derive(Debug)]
pub struct RetainedRequestCapture {
    pub identity: RetainedRequestIdentity,
    pub logical_request: ResponsesApiRequest,
    pub transport_request: ResponsesWsRequest,
    pub replay_snapshot: Option<codex_conversation::context_manager::SamplingReplaySnapshot>,
    /// Whether dispatch proceeded while this capture was being retained.
    pub dispatch_overlapped: bool,
    /// Preparation may run before the marker, but the body can only publish after it.
    pub publication_gate: Option<oneshot::Receiver<()>>,
    /// Only the transport callback may publish this attempt's witness.
    pub dispatch_witness: Option<DispatchWitness>,
}

type DispatchWitness = (
    Arc<OnceLock<Arc<AtomicBool>>>,
    oneshot::Receiver<(bytes::Bytes, Option<bool>)>,
);

/// Transport end of a capture's `dispatch_witness`.
pub(super) struct DispatchWitnessSender {
    election: Arc<OnceLock<Arc<AtomicBool>>>,
    tx: oneshot::Sender<(bytes::Bytes, Option<bool>)>,
}

impl DispatchWitnessSender {
    /// Pair a witness with its capture, only for a sampling request whose
    /// replayed history holds a compaction.
    pub(super) fn for_capture(
        replay_snapshot: Option<&codex_conversation::context_manager::SamplingReplaySnapshot>,
        has_sampling_boundary: bool,
    ) -> Option<(Self, DispatchWitness)> {
        let snapshot = replay_snapshot?;
        if !has_sampling_boundary || !snapshot.canonical_history.iter()
            .any(|item| matches!(item, codex_protocol::models::ResponseItem::Compaction { .. }))
        {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        let election = Arc::new(OnceLock::<Arc<AtomicBool>>::new());
        Some((Self { election: Arc::clone(&election), tx }, (election, rx)))
    }

    pub(super) fn publish(self, bytes: &bytes::Bytes) {
        let first = self.election.get().map(|sent| !sent.swap(true, Ordering::AcqRel));
        let _ = self.tx.send((bytes.clone(), first));
    }
}

pub type RetainedRequestCaptureCallback = Arc<
    dyn Fn(RetainedRequestEvidence) -> futures::future::BoxFuture<'static, Result<()>> + Send + Sync,
>;

#[derive(Default)]
pub(super) struct RetainedRequestCaptureSink(Option<RetainedRequestCaptureCallback>);

impl std::fmt::Debug for RetainedRequestCaptureSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetainedRequestCaptureSink").field("enabled", &self.0.is_some()).finish()
    }
}

impl ModelClient {
    /// Install the persistent-session capture owner, shared by normal and auxiliary requests.
    pub fn set_retained_request_capture(&self, callback: RetainedRequestCaptureCallback) {
        self.state.retained_capture.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).0 = Some(callback);
    }

    async fn retain_request_capture(&self, evidence: RetainedRequestEvidence) -> Result<()> {
        let callback = self.state.retained_capture.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).0.clone();
        // No client/session lock survives this await. Core uses a weak Session
        // reference, so retained captures cannot keep a session/task alive.
        if let Some(callback) = callback {
            callback(evidence).await?;
        }
        Ok(())
    }

    /// Start a retained capture through the session owner. This future is the
    /// receipt waiter; dropping it must not revoke post-dispatch persistence.
    fn spawn_request_capture(&self, capture: RetainedRequestCapture) -> Option<PendingRequestCapture> {
        let callback = self.state.retained_capture.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).0.clone()?;
        Some(callback(RetainedRequestEvidence::Full(Box::new(capture))))
    }

    /// Retain an immutable prepared capture concurrently with dispatch; keep
    /// a live-history capture ahead of transport so its snapshot basis holds.
    pub(super) async fn retain_or_overlap_request_capture(
        &self,
        mut capture: RetainedRequestCapture,
        turn_timing: Option<&Arc<TurnTimingState>>,
    ) -> Result<Option<PendingRequestCapture>> {
        if capture.replay_snapshot.is_some() {
            // The full capture overlaps dispatch, so a storage failure on its
            // own could surface only after the request was sent. Commit a small
            // typed pre-send marker first, durable before the transport is
            // touched: if even that cannot commit, the error returns here and
            // nothing is sent. The full capture still follows concurrently and
            // its failure stays fatal.
            let pre_send_marker_guard =
                turn_timing.map(|timing| timing.begin_local_phase(TurnLocalPhase::Persistence));
            let marker = RetainedRequestEvidence::PreSendMarker {
                identity: capture.identity.clone(),
                model: capture.logical_request.model.clone(),
            };
            let (permit, publication_gate) = oneshot::channel();
            capture.dispatch_overlapped = true;
            capture.publication_gate = Some(publication_gate);
            let pending = self.spawn_request_capture(capture);
            self.retain_request_capture(marker).await?;
            drop(pre_send_marker_guard);
            // A failed preparation may already have dropped the receiver;
            // its original error remains owned by the pending capture.
            let _ = permit.send(());
            return Ok(pending);
        }
        let retained_capture_guard =
            turn_timing.map(|timing| timing.begin_local_phase(TurnLocalPhase::Persistence));
        self.retain_request_capture(RetainedRequestEvidence::Full(Box::new(capture)))
            .await?;
        drop(retained_capture_guard);
        Ok(None)
    }
}

pub(crate) type PendingRequestCapture = futures::future::BoxFuture<'static, Result<()>>;

/// Join an overlapped capture on paths that deliver no stream. A capture
/// failure wins: on the sequential path it would have prevented dispatch.
pub(super) async fn join_request_capture(capture: Option<PendingRequestCapture>) -> Result<()> {
    match capture {
        Some(capture) => capture.await,
        None => Ok(()),
    }
}
