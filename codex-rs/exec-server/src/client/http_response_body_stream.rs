//! Shared HTTP response-body stream plumbing for local and remote execution.
//!
//! This module owns the byte-stream type exposed by the `HttpClient`
//! capability plus the remote-side routing table used to turn
//! `http/request/bodyDelta` notifications back into per-request streams.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use codex_http_client::HttpError;
use codex_http_client::HttpResponse;
use futures::StreamExt;
use serde_json::Value;
use serde_json::from_value;
use tokio::runtime::Handle;
use tokio::sync::Notify;

use crate::client::ExecServerError;
use crate::client::Inner;
use crate::protocol::HTTP_REQUEST_BODY_DELTA_METHOD;
use crate::protocol::HttpRequestBodyDeltaNotification;
use crate::rpc::RpcNotificationSender;

/// Maximum raw data in a new sender's body-delta notification and the target size
/// for coalescing backlogged fragments from any peer.
pub(super) const HTTP_BODY_FRAGMENT_BYTES: usize = 64 * 1024;
const HTTP_BODY_QUEUE_CHUNKS: usize = 256;
// Permit any one valid legacy data frame, but not a queue full of such frames.
// The transport bounds one optional terminal payload separately so EOF and prior
// bytes remain deliverable even when the data queue is full.
const HTTP_BODY_QUEUE_BYTES: usize = crate::connection::MAX_JSONRPC_MESSAGE_LEN / 4 * 3;

type HttpBodyResult = Result<Option<Vec<u8>>, String>;

#[derive(Default)]
struct HttpBodyQueueState {
    chunks: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    last_seq: u64,
    terminal: Option<HttpBodyResult>,
}

#[derive(Default)]
pub(crate) struct HttpBodyQueue {
    state: Mutex<HttpBodyQueueState>,
    ready: Notify,
}

enum HttpBodyAdmission {
    Keep,
    Close,
    Cancel,
}

enum HttpBodyRead {
    Chunk(Vec<u8>),
    Terminal(HttpBodyResult),
}

impl HttpBodyQueue {
    /// Admit deltas in wire order without waiting for the body consumer.
    fn push(&self, params: HttpRequestBodyDeltaNotification) -> HttpBodyAdmission {
        let request_id = params.request_id;
        let admission = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let expected = state.last_seq + 1;
            if params.seq != expected {
                state.terminal = Some(Err(format!(
                    "http response stream `{request_id}` received seq {}, expected {expected}",
                    params.seq
                )));
                HttpBodyAdmission::Cancel
            } else if let Some(error) = params.error {
                state.terminal = Some(Err(format!(
                    "http response stream `{request_id}` failed: {error}"
                )));
                HttpBodyAdmission::Close
            } else if params.done {
                let chunk = params.delta.into_inner();
                state.terminal = Some(Ok((!chunk.is_empty()).then_some(chunk)));
                HttpBodyAdmission::Close
            } else if params.seq == u64::MAX {
                state.terminal = Some(Err(format!(
                    "http response stream `{request_id}` ran out of sequence numbers"
                )));
                HttpBodyAdmission::Cancel
            } else if state.push_chunk(params.delta.into_inner()) {
                state.last_seq = params.seq;
                HttpBodyAdmission::Keep
            } else {
                state.terminal = Some(Err(format!(
                    "http response stream `{request_id}` failed: HTTP body delivery capacity exceeded; stream cancelled without replay"
                )));
                HttpBodyAdmission::Cancel
            }
        };
        self.ready.notify_one();
        admission
    }

    fn fail(&self, request_id: &str, message: &str) {
        let outcome = Err(format!("http response stream `{request_id}` failed: {message}"));
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .terminal = Some(outcome);
        self.ready.notify_one();
    }

    async fn recv(&self) -> HttpBodyRead {
        loop {
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(chunk) = state.chunks.pop_front() {
                    state.queued_bytes -= chunk.len();
                    return HttpBodyRead::Chunk(chunk);
                }
                if let Some(outcome) = state.terminal.take() {
                    return HttpBodyRead::Terminal(outcome);
                }
            }
            // Each queue has one consumer. notify_one retains a permit when a
            // producer publishes between the state check and this wait.
            self.ready.notified().await;
        }
    }
}

impl HttpBodyQueueState {
    fn push_chunk(&mut self, chunk: Vec<u8>) -> bool {
        let len = chunk.len();
        if len > HTTP_BODY_QUEUE_BYTES - self.queued_bytes {
            return false;
        }
        if let Some(tail) = self
            .chunks
            .back_mut()
            .filter(|tail| tail.len().saturating_add(len) <= HTTP_BODY_FRAGMENT_BYTES)
        {
            tail.extend_from_slice(&chunk);
        } else if self.chunks.len() < HTTP_BODY_QUEUE_CHUNKS {
            self.chunks.push_back(chunk);
        } else {
            return false;
        }
        self.queued_bytes += len;
        true
    }
}

pub(super) struct HttpBodyStreamRegistration {
    inner: Arc<Inner>,
    request_id: String,
    active: bool,
    runtime: Handle,
}

type LocalBodyStream = Pin<Box<dyn futures::Stream<Item = Result<Bytes, HttpError>> + Send>>;

enum HttpResponseBodyStreamInner {
    Local {
        body: LocalBodyStream,
    },
    Remote {
        inner: Arc<Inner>,
        request_id: String,
        queue: Arc<HttpBodyQueue>,
        closed: bool,
        runtime: Handle,
    },
}

/// Request-scoped stream of body chunks for an HTTP response.
///
/// The initial `http/request` call returns status and headers. This stream then
/// receives the ordered `http/request/bodyDelta` notifications for that request
/// id until EOF or a terminal error.
pub struct HttpResponseBodyStream {
    inner: HttpResponseBodyStreamInner,
}

impl HttpResponseBodyStream {
    /// Adapt a local response without consuming its body before the caller
    /// can inspect the status and headers.
    pub fn local(response: HttpResponse) -> Self {
        Self {
            inner: HttpResponseBodyStreamInner::Local {
                body: Box::pin(response.bytes_stream()),
            },
        }
    }

    pub(super) fn remote(
        inner: Arc<Inner>,
        request_id: String,
        queue: Arc<HttpBodyQueue>,
    ) -> Self {
        Self {
            inner: HttpResponseBodyStreamInner::Remote {
                inner,
                request_id,
                queue,
                closed: false,
                runtime: Handle::current(),
            },
        }
    }

    /// Like [Self::recv], retaining the transport's byte storage where possible.
    pub async fn recv_bytes(&mut self) -> Result<Option<Bytes>, ExecServerError> {
        if let HttpResponseBodyStreamInner::Local { body } = &mut self.inner {
            return Self::recv_local(body).await;
        }
        self.recv().await.map(|chunk| chunk.map(Bytes::from))
    }

    async fn recv_local(body: &mut LocalBodyStream) -> Result<Option<Bytes>, ExecServerError> {
        match body.next().await {
            Some(Ok(bytes)) => Ok(Some(bytes)),
            Some(Err(error)) => Err(ExecServerError::HttpRequest(error.to_string())),
            None => Ok(None),
        }
    }

    /// Receives the next response-body chunk, which may combine consecutive
    /// wire fragments. Returns `Ok(None)` at EOF; remote sequence gaps or
    /// stream-side errors are reported as protocol errors.
    pub async fn recv(&mut self) -> Result<Option<Vec<u8>>, ExecServerError> {
        match &mut self.inner {
            HttpResponseBodyStreamInner::Local { body } => {
                Self::recv_local(body).await.map(|chunk| chunk.map(Vec::from))
            }
            HttpResponseBodyStreamInner::Remote { queue, closed, .. } => {
                if *closed {
                    return Ok(None);
                }
                match queue.recv().await {
                    HttpBodyRead::Chunk(chunk) => Ok(Some(chunk)),
                    HttpBodyRead::Terminal(outcome) => {
                        // Route retirement is producer-owned. No await after consuming
                        // the outcome, so cancellation cannot lose the terminal.
                        *closed = true;
                        outcome.map_err(ExecServerError::Protocol)
                    }
                }
            }
        }
    }
}

impl Drop for HttpResponseBodyStream {
    /// Schedules stream-route removal if the consumer drops before EOF.
    fn drop(&mut self) {
        if let HttpResponseBodyStreamInner::Remote {
            inner,
            request_id,
            closed,
            runtime,
            ..
        } = &mut self.inner
        {
            if *closed {
                return;
            }
            *closed = true;
            spawn_remove_http_body_stream(runtime, Arc::clone(inner), request_id.clone());
        }
    }
}

impl HttpBodyStreamRegistration {
    pub(super) fn new(inner: Arc<Inner>, request_id: String) -> Self {
        Self {
            inner,
            request_id,
            active: true,
            runtime: Handle::current(),
        }
    }

    pub(super) fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for HttpBodyStreamRegistration {
    /// Removes the route if the stream request future is cancelled before headers return.
    fn drop(&mut self) {
        if self.active {
            spawn_remove_http_body_stream(
                &self.runtime,
                Arc::clone(&self.inner),
                self.request_id.clone(),
            );
        }
    }
}

/// Schedules HTTP body route removal from synchronous drop paths.
fn spawn_remove_http_body_stream(runtime: &Handle, inner: Arc<Inner>, request_id: String) {
    runtime.spawn(async move {
        inner.abandon_http_body_stream(&request_id).await;
    });
}

pub(super) async fn send_body_delta(
    notifications: &RpcNotificationSender,
    delta: HttpRequestBodyDeltaNotification,
) -> bool {
    notifications
        .notify(HTTP_REQUEST_BODY_DELTA_METHOD, &delta)
        .await
        .is_ok()
}

impl Inner {
    /// Routes one streamed HTTP body notification into its request-local receiver.
    pub(crate) async fn handle_http_body_delta_notification(
        &self,
        params: Option<Value>,
    ) -> Result<(), ExecServerError> {
        let value = params.unwrap_or(Value::Null);
        let unregistered = if let Some(id) = value.get("requestId").and_then(Value::as_str) {
            !self.http_body_streams.lock().await.streams.contains_key(id)
        } else { false };
        let (mut params, deferred): (HttpRequestBodyDeltaNotification, _) = if unregistered {
            crate::client::deferred_notification::parse_without_chunk(value, "deltaBase64")?
        } else {
            (from_value(value)?, None)
        };
        if let Some(encoded) = deferred {
            if !self.http_body_streams.lock().await.streams.contains_key(&params.request_id) {
                return Ok(());
            }
            params.delta = from_value(Value::String(encoded))?;
        }
        // Unknown request ids are ignored intentionally: a stream may have already
        // reached EOF and released its route.
        let request_id = params.request_id.clone();
        let admission = {
            let mut state = self.http_body_streams.lock().await;
            let Some(queue) = state.streams.get(&request_id) else {
                return Ok(());
            };
            let admission = queue.push(params);
            if !matches!(admission, HttpBodyAdmission::Keep) {
                state.streams.remove(&request_id);
            }
            admission
        };
        if matches!(admission, HttpBodyAdmission::Cancel) {
            self.cancel_remote_http_body(&request_id);
        }
        Ok(())
    }

    /// Fails active streamed HTTP bodies so callers do not wait forever after a
    /// transport disconnect or notification handling failure.
    pub(crate) async fn fail_all_http_body_streams(&self, message: String) {
        let mut state = self.http_body_streams.lock().await;
        for (request_id, queue) in state.streams.drain() {
            queue.fail(&request_id, &message);
        }
    }

    /// Allocates a connection-local streamed HTTP response id.
    pub(super) fn next_http_body_stream_request_id(&self) -> String {
        let id = self
            .http_body_stream_next_id
            .fetch_add(1, Ordering::Relaxed);
        format!("http-{id}")
    }

    /// Registers a request id before issuing a streaming HTTP call.
    pub(super) async fn insert_http_body_stream(
        &self,
        request_id: String,
        queue: Arc<HttpBodyQueue>,
    ) -> Result<(), ExecServerError> {
        let mut state = self.http_body_streams.lock().await;
        if state.streams.contains_key(&request_id) {
            return Err(ExecServerError::Protocol(format!(
                "http response stream already registered for request {request_id}"
            )));
        }
        state.streams.insert(request_id, queue);
        Ok(())
    }

    /// Consumer abandonment clears data admission for this request only.
    pub(super) async fn abandon_http_body_stream(&self, request_id: &str) {
        let active = self
            .http_body_streams
            .lock()
            .await
            .streams
            .remove(request_id)
            .is_some();
        if active {
            self.cancel_remote_http_body(request_id);
        }
    }

    fn cancel_remote_http_body(&self, request_id: &str) {
        let rpc_client = {
            let state = self
                .connection
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &state.status {
                crate::client::ConnectionStatus::Connected(client) => Arc::clone(client),
                _ => return,
            }
        };
        let params = crate::protocol::HttpRequestCancelParams {
            request_id: request_id.to_string(),
        };
        // A request, rather than an unknown notification, keeps older peers compatible.
        // Do not recover or replay a connection just to cancel obsolete work.
        tokio::spawn(async move {
            let _: Result<(), _> = rpc_client
                .call_for_cleanup(
                    crate::protocol::HTTP_REQUEST_CANCEL_METHOD,
                    &params,
                    std::time::Duration::from_secs(5),
                )
                .await;
        });
    }
}

