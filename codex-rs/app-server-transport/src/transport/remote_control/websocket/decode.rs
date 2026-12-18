use super::observe_socket;
use crate::transport::remote_control::protocol::ClientEnvelope;
use crate::transport::remote_control::protocol::ClientEvent;
use crate::transport::remote_control::segment::CompletedClientSegment;
use crate::transport::remote_control::segment::client_routing_fits;
use codex_app_server_protocol_types::JSONRPCMessage;
use std::io;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite;

pub(super) type InboundReceipt = Option<(uuid::Uuid, u128)>;

pub(super) struct InboundEnvelope {
    pub(super) envelope: serde_json::Result<ClientEnvelope>,
    pub(super) bytes: usize,
    pub(super) received: InboundReceipt,
    pub(super) completed: Option<CompletedClientSegment>,
    pub(super) message_bytes: Option<usize>,
}

pub(super) fn count_client_message(envelope: &ClientEnvelope) -> Option<usize> {
    match &envelope.event {
        ClientEvent::ClientMessage { message } => Some(crate::transport::count_ingress_message_bytes(message)),
        _ => None,
    }
}

pub(super) enum InboundDecodeInput {
    Direct(tungstenite::Utf8Bytes),
    Reassembled {
        envelope: Box<ClientEnvelope>,
        completed: CompletedClientSegment,
    },
}

#[derive(Clone)]
enum InboundDecodePayload {
    Direct(tungstenite::Utf8Bytes),
    Reassembled(Arc<Vec<u8>>),
}

impl InboundDecodePayload {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Direct(left), Self::Direct(right)) => left == right,
            (Self::Reassembled(left), Self::Reassembled(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Direct(text) => text.len(),
            Self::Reassembled(raw) => raw.len(),
        }
    }
}

enum InboundDecodedPayload {
    Direct(serde_json::Result<ClientEnvelope>),
    Reassembled(serde_json::Result<JSONRPCMessage>),
}

struct DecodedInbound {
    payload: InboundDecodedPayload,
    message_bytes: Option<usize>,
}

pub(super) struct InboundDecodeOwner {
    job: std::sync::Mutex<Option<InboundDecodeJob>>,
    access: Semaphore,
    running: Arc<Semaphore>,
}

impl Default for InboundDecodeOwner {
    fn default() -> Self {
        Self {
            job: std::sync::Mutex::new(None),
            access: Semaphore::new(1),
            running: Arc::new(Semaphore::new(1)),
        }
    }
}

// Return even a partially observed job before admitting the next reader.
pub(super) struct DecodeLease<'a> {
    owner: &'a InboundDecodeOwner,
    pub(super) job: Option<InboundDecodeJob>,
    _turn: tokio::sync::SemaphorePermit<'a>,
}

impl Drop for DecodeLease<'_> {
    fn drop(&mut self) {
        *self.owner.job.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = self.job.take();
    }
}

impl InboundDecodeOwner {
    pub(super) async fn lease(&self) -> DecodeLease<'_> {
        let Ok(turn) = self.access.acquire().await else {
            unreachable!("decode access is never closed");
        };
        let job = self.job.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        DecodeLease { owner: self, job, _turn: turn }
    }

    pub(super) async fn retire(&self) {
        if let Some(job) = self.lease().await.job.take() {
            // Cancel queued work; a running parse retains only its permit
            // and own input until its detached result is dropped.
            job.result.abort();
        }
    }
}

pub(super) struct InboundDecodeJob {
    payload: InboundDecodePayload,
    attempt_id: uuid::Uuid,
    result: tokio::task::JoinHandle<DecodedInbound>,
    finished: Option<Result<DecodedInbound, tokio::task::JoinError>>,
}

impl InboundDecodeJob {
    pub(super) async fn quiesce(&mut self) {
        if self.finished.is_none() {
            self.finished = Some((&mut self.result).await);
        }
    }
}

pub(super) struct InboundDecode {
    pub(super) attempt_id: Arc<std::sync::OnceLock<uuid::Uuid>>,
    pub(super) result: futures::future::BoxFuture<'static, io::Result<InboundEnvelope>>,
}

impl InboundDecode {
    pub(super) fn start(
        owner: Arc<InboundDecodeOwner>,
        input: InboundDecodeInput,
        received: InboundReceipt,
        socket_generation: Option<uuid::Uuid>,
    ) -> Self {
        let attempt_id = Arc::new(std::sync::OnceLock::new());
        let observed_attempt_id = Arc::clone(&attempt_id);
        let result = Box::pin(async move {
            let (payload, reassembled) = match input {
                InboundDecodeInput::Direct(text) => (InboundDecodePayload::Direct(text), None),
                InboundDecodeInput::Reassembled { envelope, completed } =>
                    (InboundDecodePayload::Reassembled(Arc::clone(&completed.raw)), Some((envelope, completed))),
            };
            let bytes = payload.len();
            let seq_id = reassembled.as_ref().and_then(|(envelope, _)| envelope.seq_id);
            let mut lease = owner.lease().await;
            let owned_job = &mut lease.job;
            if let Some(job) = owned_job.as_mut()
                && !job.payload.matches(&payload)
            {
                // A dropped connection cancels only its wait. Never submit a
                // second blocking parse while the transport still owns one.
                job.quiesce().await;
                *owned_job = None;
            }
            if owned_job.is_none() {
                let permit = Arc::clone(&owner.running).acquire_owned().await.map_err(io::Error::other)?;
                let decode_attempt = uuid::Uuid::now_v7();
                let worker_payload = payload.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let started_ns = codex_protocol::timing::process_monotonic_ns();
                    let (decoded, event, success) = match worker_payload {
                        InboundDecodePayload::Direct(text) => {
                            let result = serde_json::from_str(&text);
                            let success = result.is_ok();
                            (InboundDecodedPayload::Direct(result), "mobile_direct_decode_finished", success)
                        }
                        InboundDecodePayload::Reassembled(raw) => {
                            let result = serde_json::from_slice(&raw);
                            let success = result.is_ok();
                            (InboundDecodedPayload::Reassembled(result), "mobile_reassembled_decode_finished", success)
                        }
                    };
                    observe_socket(socket_generation, event, serde_json::json!({
                        "decode_attempt": decode_attempt, "inbound_seq_id": seq_id, "bytes": bytes,
                        "final_fragment_ns": received.map(|(_, ns)| ns), "started_ns": started_ns,
                        "finished_ns": codex_protocol::timing::process_monotonic_ns(), "decoded": success,
                    }));
                    let message_bytes = match &decoded {
                        InboundDecodedPayload::Direct(Ok(envelope))
                            if client_routing_fits(&envelope.client_id, envelope.stream_id.as_ref()) =>
                        {
                            count_client_message(envelope)
                        }
                        InboundDecodedPayload::Reassembled(Ok(message)) =>
                            Some(crate::transport::count_ingress_message_bytes(message)),
                        _ => None,
                    };
                    DecodedInbound { payload: decoded, message_bytes }
                });
                *owned_job = Some(InboundDecodeJob { payload, attempt_id: decode_attempt, result, finished: None });
            }
            let job = owned_job.as_mut().ok_or_else(|| io::Error::other("missing remote control decode owner"))?;
            let _ = observed_attempt_id.set(job.attempt_id);
            job.quiesce().await;
            let decoded = job.finished.take().ok_or_else(|| io::Error::other("missing remote control decode result"))?;
            *owned_job = None;
            let DecodedInbound { payload, message_bytes } = decoded.map_err(io::Error::other)?;
            let (envelope, completed) = match (payload, reassembled) {
                (InboundDecodedPayload::Direct(envelope), None) => (envelope, None),
                (InboundDecodedPayload::Reassembled(decoded), Some((envelope, completed))) => (
                    decoded.map(|message| ClientEnvelope { event: ClientEvent::ClientMessage { message }, ..*envelope }),
                    Some(completed),
                ),
                _ => return Err(io::Error::other("remote control decode result did not match its input")),
            };
            Ok(InboundEnvelope { envelope, bytes, received, completed, message_bytes })
        });
        Self { attempt_id, result }
    }
}
