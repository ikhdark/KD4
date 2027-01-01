use std::fmt;

use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use serde::Serialize;
use serde_json::value::RawValue;
use tokio::sync::oneshot;

/// Stable identifier for a transport connection.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct ConnectionId(pub u64);

impl fmt::Display for ConnectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Outgoing message from the server to the client.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
// Keep the typed wire variants inline; boxing only this notification would add
// allocation and API churn at every transport consumer.
#[allow(clippy::large_enum_variant)]
pub enum OutgoingMessage {
    Request(ServerRequest),
    /// AppServerNotification is specific to the case where this is run as an
    /// "app server" as opposed to an MCP server.
    AppServerNotification(ServerNotification),
    Response(OutgoingResponse),
    Error(OutgoingError),
}

impl OutgoingMessage {
    /// Only streaming deltas may wait for later already-ready frames. Everything
    /// else (including new lifecycle/readiness events) ends the current batch.
    pub(crate) fn can_batch(&self) -> bool {
        matches!(
            self,
            Self::AppServerNotification(
                ServerNotification::AgentMessageDelta(_)
                    | ServerNotification::ReasoningSummaryTextDelta(_)
                    | ServerNotification::ReasoningTextDelta(_)
                    | ServerNotification::CommandExecutionOutputDelta(_)
                    | ServerNotification::CommandExecOutputDelta(_)
                    | ServerNotification::ProcessOutputDelta(_)
            )
        )
    }
}

/// The result of a response, in the form that its route needs.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ResponseBody {
    /// For embedded clients and for every path that inspects or changes the result.
    Parsed(Result),
    /// The wire JSON of a large read that goes to a local client unchanged, so
    /// counting and writing it copies bytes instead of serializing it again.
    Raw(Box<RawValue>),
}

impl ResponseBody {
    pub fn into_value(self) -> serde_json::Result<Result> {
        match self {
            Self::Parsed(value) => Ok(value),
            Self::Raw(json) => serde_json::from_str(json.get()),
        }
    }
}

impl OutgoingMessage {
    /// Whether the delivery journal follows this message frame by frame. A
    /// diagnosis joins these to one request or turn; other notifications are
    /// only ever counted, so their stream reports them per window instead.
    pub(crate) fn delivery_is_recorded_per_frame(&self) -> bool {
        match self {
            Self::Request(_) | Self::Response(_) | Self::Error(_) => true,
            Self::AppServerNotification(notification) => matches!(
                notification,
                ServerNotification::TurnStarted(_)
                    | ServerNotification::TurnCompleted(_)
                    | ServerNotification::ThreadNameUpdated(_)
            ),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct OutgoingResponse {
    pub id: RequestId,
    pub result: ResponseBody,
    /// The producer is a read-only history page, safe to request again.
    #[serde(skip)]
    pub retryable_history_page: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OutgoingError {
    pub error: JSONRPCErrorError,
    pub id: RequestId,
}

#[derive(Debug)]
pub struct EncodedJson {
    /// Complete JSON for buffered frames; empty when streamed_len is present.
    pub bytes: Vec<u8>,
    /// Validated wire length for a frame that must be serialized in bounded chunks.
    pub streamed_len: Option<usize>,
    /// Retain admission credit until the physical writer finishes this frame.
    pub delivery_credit: Option<tokio::sync::OwnedSemaphorePermit>,
}

#[derive(Debug)]
pub struct QueuedOutgoingMessage {
    pub message: OutgoingMessage,
    /// Private per-connection identity assigned before the remote writer queue.
    pub remote_observation_id: Option<uuid::Uuid>,
    /// When an observed message entered the remote writer queue.
    pub remote_offered_at: Option<std::time::Instant>,
    /// Buffered JSON or a validated streaming plan, without a trailing newline.
    /// The message must not be modified after this representation is prepared.
    pub encoded_json: Option<EncodedJson>,
    /// Signals successful completion of this transport's write/flush, not peer receipt
    /// or execution. Cancellation leaves delivery uncertain and does not establish safe replay.
    /// The monotonic timestamp is captured by the writer, not its scheduled observer.
    pub write_complete_tx: Option<oneshot::Sender<std::time::Instant>>,
}

impl QueuedOutgoingMessage {
    pub fn new(message: OutgoingMessage) -> Self {
        Self {
            message,
            remote_observation_id: None,
            remote_offered_at: None,
            encoded_json: None,
            write_complete_tx: None,
        }
    }

    /// Allocate only when private observations are enabled.
    pub fn mark_remote_observation(&mut self, connection_id: u64) {
        use codex_protocol::timing::observations;
        if observations::enabled() {
            self.remote_offered_at = Some(std::time::Instant::now());
            if !self.message.delivery_is_recorded_per_frame() {
                return;
            }
            let id = uuid::Uuid::now_v7();
            self.remote_observation_id = Some(id);
            let _ = observations::record("mobile_message_writer_queue_offered", "", "", "",
                serde_json::json!({"connection_id":connection_id,"message_observation_id":id}));
        }
    }

    /// Preserve large legal frames without retaining an unbounded encoded copy.
    /// Finish validation/counting before the writer can emit any part of the frame.
    pub fn prepare_stdio_json(&mut self, limit: usize) -> serde_json::Result<usize> {
        struct BoundedBuffer {
            bytes: Vec<u8>,
            limit: usize,
            len: usize,
        }
        impl std::io::Write for BoundedBuffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                let len = self.len.checked_add(bytes.len()).ok_or_else(|| {
                    std::io::Error::other("stdio message length overflow")
                })?;
                if len > self.limit {
                    // Once the frame exceeds the staging budget, keep only its
                    // exact length. The physical writer will stream the value.
                    self.bytes = Vec::new();
                } else {
                    self.bytes.extend_from_slice(bytes);
                }
                self.len = len;
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut buffer = BoundedBuffer {
            bytes: Vec::with_capacity(limit.min(16 * 1024)),
            limit,
            len: 0,
        };
        serde_json::to_writer(&mut buffer, &self.message)?;
        let len = buffer.len;
        self.encoded_json = Some(EncodedJson {
            bytes: buffer.bytes,
            streamed_len: (len > limit).then_some(len),
            delivery_credit: None,
        });
        Ok(len)
    }
}

