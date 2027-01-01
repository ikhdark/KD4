use std::{marker::PhantomData, sync::Arc};

use futures::SinkExt;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, DeserializeSeed, Error as _, MapAccess, Visitor},
};
use thiserror::Error;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader},
    sync::Mutex,
};
use tokio_util::{
    bytes::{Buf, BufMut, BytesMut},
    codec::{Decoder, Encoder, FramedWrite},
};

use super::{IntoTransport, Transport, sink_stream::SendOrder};
use crate::{
    model::{ErrorData, RequestId},
    service::{RxJsonRpcMessage, ServiceRole, TxJsonRpcMessage},
};

#[non_exhaustive]
pub enum TransportAdapterAsyncRW {}

impl<Role, R, W> IntoTransport<Role, std::io::Error, TransportAdapterAsyncRW> for (R, W)
where
    Role: ServiceRole,
    R: AsyncRead + Send + 'static + Unpin,
    W: AsyncWrite + Send + 'static + Unpin,
{
    fn into_transport(self) -> impl Transport<Role, Error = std::io::Error> + 'static {
        AsyncRwTransport::new(self.0, self.1)
    }
}

#[non_exhaustive]
pub enum TransportAdapterAsyncCombinedRW {}
impl<Role, S> IntoTransport<Role, std::io::Error, TransportAdapterAsyncCombinedRW> for S
where
    Role: ServiceRole,
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    fn into_transport(self) -> impl Transport<Role, Error = std::io::Error> + 'static {
        IntoTransport::<Role, std::io::Error, TransportAdapterAsyncRW>::into_transport(
            tokio::io::split(self),
        )
    }
}

pub type TransportWriter<Role, W> = FramedWrite<W, JsonRpcMessageCodec<TxJsonRpcMessage<Role>>>;

/// Default cap on the size of a single incoming line (one JSON-RPC message) for
/// [`AsyncRwTransport`].
///
/// Without a cap, a peer that never sends a newline makes the read buffer grow
/// until the process runs out of memory. 16 MiB matches the streamable HTTP
/// client's `DEFAULT_MAX_SSE_EVENT_SIZE`, so a payload that is acceptable over
/// HTTP is also acceptable over stdio.
pub const DEFAULT_MAX_LINE_LENGTH: usize = 16 * 1024 * 1024;

/// Largest read or write buffer kept between messages. A larger one is released
/// once its message is done, not held until the transport closes.
const MAX_RETAINED_BUFFER_CAPACITY: usize = 64 * 1024;

/// Maximum prefix retained while draining an oversized line. A small prefix is
/// enough to recover the conventional early `id` and `method` fields without
/// undermining the line-length bound.
const OVERSIZED_LINE_PREFIX_LENGTH: usize = 8 * 1024;

pub struct AsyncRwTransport<Role: ServiceRole, R: AsyncRead, W: AsyncWrite> {
    read: BufReader<R>,
    line_buf: Vec<u8>,
    max_line_length: usize,
    /// Set once an oversized line has been rejected, until its terminating
    /// newline is seen. Lives on the struct rather than in `read_line` because
    /// `receive` is polled inside a `select!` and can be cancelled mid-discard.
    discarding: bool,
    /// Bounded prefix of the oversized line currently being discarded. This
    /// also lives across cancelled `receive` calls so a correlatable request
    /// can still receive an Invalid Request response after the line is drained.
    oversized_line_prefix: Vec<u8>,
    /// Finds the `id` of an oversized response, which can follow its `result`.
    oversized_response: OversizedResponseScanner,
    write: Arc<Mutex<Option<TransportWriter<Role, W>>>>,
    send_order: SendOrder,
    pending_error_response: Option<PendingErrorResponse>,
    legacy_unknown_error_id: bool,
    _role: PhantomData<fn() -> Role>,
}

enum PendingErrorResponse {
    Queue(Option<RequestId>),
    Flush,
}

/// Outcome of a single bounded line read.
enum LineRead {
    /// A whole `\n`-terminated line is in `line_buf`.
    Line,
    /// The line exceeded `max_line_length`; it has been dropped.
    Oversized(Option<OversizedMessage>),
    /// The peer closed the stream.
    Eof,
    Io(std::io::Error),
}

/// What a dropped oversized line was, if that could be recovered.
enum OversizedMessage {
    /// The peer waits for a reply.
    Request(RequestId),
    /// A local caller waits for this response.
    Response(RequestId),
}

impl<Role: ServiceRole, R, W> AsyncRwTransport<Role, R, W>
where
    R: Send + AsyncRead + Unpin,
    W: Send + AsyncWrite + Unpin + 'static,
{
    pub fn new(read: R, write: W) -> Self {
        let read = BufReader::new(read);
        let write = Arc::new(Mutex::new(Some(FramedWrite::new(
            write,
            JsonRpcMessageCodec::<TxJsonRpcMessage<Role>>::default(),
        ))));
        Self {
            read,
            line_buf: Vec::new(),
            max_line_length: DEFAULT_MAX_LINE_LENGTH,
            discarding: false,
            oversized_line_prefix: Vec::new(),
            oversized_response: OversizedResponseScanner::default(),
            write,
            send_order: SendOrder::default(),
            pending_error_response: None,
            legacy_unknown_error_id: false,
            _role: PhantomData,
        }
    }

    /// A ChildStdin is an independent pipe: dropping it sends EOF immediately,
    /// without waiting on a partial write to a child that is not reading.
    #[cfg(feature = "transport-child-process")]
    pub(super) async fn close_child_stdin(&mut self) {
        self.send_order.closed.cancel();
        self.write.lock().await.take();
    }

    /// Drain unparsed teardown output without waiting for a line delimiter or
    /// sending protocol errors while the child is closing its pipes.
    #[cfg(feature = "transport-child-process")]
    pub(super) async fn drain_child_stdout(&mut self) -> std::io::Result<u64> {
        tokio::io::copy(&mut self.read, &mut tokio::io::sink()).await
    }

    /// Override the maximum size of a single incoming line.
    ///
    /// Defaults to [`DEFAULT_MAX_LINE_LENGTH`]. Lines are logged as soon as they
    /// exceed this limit and the rest of the line is discarded without buffering.
    /// The connection stays open.
    /// `usize::MAX` restores the previous unbounded behaviour.
    pub fn with_max_line_length(mut self, max_line_length: usize) -> Self {
        self.max_line_length = max_line_length;
        self
    }

    /// Read one `\n`-terminated line into `self.line_buf` without ever letting
    /// it grow past `self.max_line_length`.
    ///
    /// This replaces `read_until`, which cannot be bounded: it does not return
    /// until it reaches a delimiter or EOF, so by the time its length could be
    /// inspected the memory has already been committed. Reading through
    /// `fill_buf`/`consume` lets the limit be checked before each append.
    ///
    /// Cancellation safety is preserved. `fill_buf` consumes nothing if the
    /// future is dropped, and the copy into `line_buf` and the matching
    /// `consume` are synchronous with no await between them, so a cancelled
    /// read leaves a partial line in `line_buf` for the next call to resume,
    /// exactly as `read_until` did.
    async fn read_line(&mut self) -> LineRead {
        loop {
            // The borrow of `self.read` taken by `fill_buf` has to end before
            // `consume` can be called, so the decision is made in this block
            // and applied after it.
            let (consumed, step) = {
                let available = match self.read.fill_buf().await {
                    Ok(available) => available,
                    Err(e) => return LineRead::Io(e),
                };
                if available.is_empty() {
                    return LineRead::Eof;
                }

                let newline = available.iter().position(|b| *b == b'\n');
                let take = newline.map_or(available.len(), |idx| idx + 1);

                if self.discarding {
                    // Still dropping the tail of a line already rejected.
                    self.oversized_response.feed(&available[..take]);
                    (
                        take,
                        newline.map(|_| Step::EndDiscard).unwrap_or(Step::More),
                    )
                } else if self.line_buf.len().saturating_add(take) > self.max_line_length {
                    tracing::error!(
                        max_line_length = self.max_line_length,
                        "Incoming message exceeded the maximum line length, discarding it"
                    );
                    let prefix_length = OVERSIZED_LINE_PREFIX_LENGTH.min(self.max_line_length);
                    self.oversized_line_prefix.clear();
                    self.oversized_line_prefix.extend_from_slice(
                        &self.line_buf[..self.line_buf.len().min(prefix_length)],
                    );
                    let remaining = prefix_length - self.oversized_line_prefix.len();
                    self.oversized_line_prefix
                        .extend_from_slice(&available[..take.min(remaining)]);
                    self.oversized_response = OversizedResponseScanner::default();
                    self.oversized_response.feed(&self.line_buf);
                    self.oversized_response.feed(&available[..take]);
                    self.line_buf.clear();
                    self.line_buf.shrink_to(MAX_RETAINED_BUFFER_CAPACITY);
                    (
                        take,
                        if newline.is_some() {
                            // The oversized line ends here, nothing left to skip.
                            Step::Oversized
                        } else {
                            Step::OversizedNeedsDiscard
                        },
                    )
                } else {
                    self.line_buf.extend_from_slice(&available[..take]);
                    (
                        take,
                        if newline.is_some() {
                            Step::Line
                        } else {
                            Step::More
                        },
                    )
                }
            };
            self.read.consume(consumed);

            match step {
                Step::Line => return LineRead::Line,
                Step::More => {}
                Step::EndDiscard => {
                    self.discarding = false;
                    return LineRead::Oversized(self.finish_oversized_line());
                }
                Step::Oversized => {
                    return LineRead::Oversized(self.finish_oversized_line());
                }
                Step::OversizedNeedsDiscard => {
                    self.discarding = true;
                }
            }
        }
    }

    fn finish_oversized_line(&mut self) -> Option<OversizedMessage> {
        let request_id = request_id_from_oversized_prefix(&self.oversized_line_prefix);
        self.oversized_line_prefix.clear();
        let response = std::mem::take(&mut self.oversized_response);
        match request_id {
            Some(id) => Some(OversizedMessage::Request(id)),
            None => response.finish().map(OversizedMessage::Response),
        }
    }
}

/// Recover a correlatable request id from a truncated top-level JSON object.
///
/// Check all retained bytes before using an ID. An expected cutoff can follow
/// complete, delimited `id` and string `method` fields. Definite syntax errors,
/// duplicate request fields, and visible response fields keep the line unanswered.
fn request_id_from_oversized_prefix(prefix: &[u8]) -> Option<RequestId> {
    let prefix = prefix.strip_prefix(UTF8_BOM.as_slice()).unwrap_or(prefix);
    // An incomplete final code point is consistent with a truncated prefix.
    if std::str::from_utf8(prefix).is_err_and(|error| error.error_len().is_some()) {
        return None;
    }

    let mut fields = RequestPrefixFields::default();
    let mut deserializer = serde_json::Deserializer::from_slice(prefix);
    match deserializer
        .deserialize_map(&mut fields)
        .and_then(|()| deserializer.end())
    {
        Ok(()) => {}
        Err(error) if error.is_eof() => {
            // A final comma confirms the pending field even if the prefix ends
            // before the next key begins.
            // The parser has already consumed the closing quote of any pending string.
            if prefix.trim_ascii_end().ends_with(b",") {
                fields.confirm_pending_field();
            }
        }
        Err(_) => return None,
    }

    if fields.has_method { fields.id } else { None }
}

#[derive(Default)]
struct RequestPrefixFields {
    id: Option<RequestId>,
    has_method: bool,
    pending: Option<RequestPrefixField>,
}

enum RequestPrefixField {
    Id(RequestId),
    Method,
}

impl RequestPrefixFields {
    fn confirm_pending_field(&mut self) {
        match self.pending.take() {
            Some(RequestPrefixField::Id(id)) => self.id = Some(id),
            Some(RequestPrefixField::Method) => self.has_method = true,
            None => {}
        }
    }
}

impl<'de> Visitor<'de> for &mut RequestPrefixFields {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON-RPC request object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key_seed(ConfirmFieldBeforeKey(self))? {
            match key.as_str() {
                "result" | "error" => return Err(A::Error::custom("JSON-RPC response field")),
                "id" if self.id.is_some() => return Err(A::Error::duplicate_field("id")),
                "method" if self.has_method => return Err(A::Error::duplicate_field("method")),
                "id" => self.pending = Some(RequestPrefixField::Id(map.next_value()?)),
                "method" => {
                    let _: String = map.next_value()?;
                    self.pending = Some(RequestPrefixField::Method);
                }
                _ => {
                    // Validate string encoding and escapes even inside fields we do not use.
                    let _: serde_json::Value = map.next_value()?;
                }
            }
        }
        self.confirm_pending_field();
        Ok(())
    }
}

struct ConfirmFieldBeforeKey<'a>(&'a mut RequestPrefixFields);

impl<'de> DeserializeSeed<'de> for ConfirmFieldBeforeKey<'_> {
    type Value = String;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        // A key after the first confirms the preceding comma. Without a
        // delimiter, a parsed number at EOF could still be part of a longer ID.
        self.0.confirm_pending_field();
        String::deserialize(deserializer)
    }
}

/// Follows an oversized line in constant memory to find the top-level `id` of
/// a response. Values other than the `id` are skipped, not validated.
#[derive(Default)]
struct OversizedResponseScanner {
    phase: ScannerPhase,
    depth: usize,
    in_string: bool,
    escape: bool,
    bom_matched: usize,
    /// The current top-level key, quoted, up to one byte past the limit.
    key: Vec<u8>,
    id: Vec<u8>,
    in_id: bool,
    seen_id: bool,
    seen_response_field: bool,
    /// Not a response, or not well formed.
    rejected: bool,
}

#[derive(Default, PartialEq, Eq)]
enum ScannerPhase {
    #[default]
    BeforeRoot,
    ExpectKey,
    Key,
    ExpectColon,
    Value,
    Closed,
}

impl OversizedResponseScanner {
    /// Longer than any spelling of a key that matters, escapes included.
    const MAX_KEY_BYTES: usize = 64;
    const MAX_ID_BYTES: usize = 256;

    fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.rejected {
                return;
            }
            self.step(byte);
        }
    }

    fn finish(self) -> Option<RequestId> {
        if self.rejected || self.phase != ScannerPhase::Closed || !self.seen_response_field {
            return None;
        }
        serde_json::from_slice(&self.id).ok()
    }

    fn step(&mut self, byte: u8) {
        if self.in_string {
            if self.in_id {
                self.push_id(byte);
            } else if self.phase == ScannerPhase::Key && self.key.len() <= Self::MAX_KEY_BYTES {
                self.key.push(byte);
            }
            if self.escape {
                self.escape = false;
            } else if byte == b'\\' {
                self.escape = true;
            } else if byte == b'"' {
                self.in_string = false;
                if self.phase == ScannerPhase::Key {
                    self.finish_key();
                }
            }
            return;
        }
        if byte.is_ascii_whitespace() {
            if self.in_id {
                self.push_id(byte);
            }
            return;
        }
        match self.phase {
            ScannerPhase::BeforeRoot => match byte {
                b'{' if matches!(self.bom_matched, 0 | 3) => {
                    self.depth = 1;
                    self.phase = ScannerPhase::ExpectKey;
                }
                _ if UTF8_BOM.get(self.bom_matched) == Some(&byte) => self.bom_matched += 1,
                _ => self.rejected = true,
            },
            ScannerPhase::ExpectKey => match byte {
                b'"' => {
                    self.in_string = true;
                    self.key.clear();
                    self.key.push(byte);
                    self.phase = ScannerPhase::Key;
                }
                _ => self.rejected = true,
            },
            ScannerPhase::ExpectColon if byte == b':' => self.phase = ScannerPhase::Value,
            ScannerPhase::ExpectColon | ScannerPhase::Key | ScannerPhase::Closed => {
                self.rejected = true;
            }
            ScannerPhase::Value => {
                match byte {
                    b',' | b'}' if self.depth == 1 => {
                        self.in_id = false;
                        self.phase = if byte == b',' {
                            ScannerPhase::ExpectKey
                        } else {
                            ScannerPhase::Closed
                        };
                        return;
                    }
                    b']' if self.depth == 1 => self.rejected = true,
                    b'"' => self.in_string = true,
                    b'{' | b'[' => self.depth += 1,
                    b'}' | b']' => self.depth -= 1,
                    _ => {}
                }
                if self.in_id {
                    self.push_id(byte);
                }
            }
        }
    }

    fn finish_key(&mut self) {
        self.phase = ScannerPhase::ExpectColon;
        if self.key.len() > Self::MAX_KEY_BYTES {
            return;
        }
        let seen_before = match serde_json::from_slice::<String>(&self.key).as_deref() {
            Ok("id") => {
                self.in_id = true;
                std::mem::replace(&mut self.seen_id, true)
            }
            Ok("result" | "error") => std::mem::replace(&mut self.seen_response_field, true),
            Ok("method") | Err(_) => true,
            Ok(_) => false,
        };
        self.rejected |= seen_before;
    }

    fn push_id(&mut self, byte: u8) {
        if self.id.len() < Self::MAX_ID_BYTES {
            self.id.push(byte);
        } else {
            self.rejected = true;
        }
    }
}

/// What to do once the `fill_buf` borrow has been released.
enum Step {
    Line,
    More,
    EndDiscard,
    Oversized,
    OversizedNeedsDiscard,
}

#[cfg(feature = "client")]
impl<R, W> AsyncRwTransport<crate::RoleClient, R, W>
where
    R: Send + AsyncRead + Unpin,
    W: Send + AsyncWrite + Unpin + 'static,
{
    pub fn new_client(read: R, write: W) -> Self {
        Self::new(read, write)
    }
}

#[cfg(feature = "server")]
impl<R, W> AsyncRwTransport<crate::RoleServer, R, W>
where
    R: Send + AsyncRead + Unpin,
    W: Send + AsyncWrite + Unpin + 'static,
{
    pub fn new_server(read: R, write: W) -> Self {
        Self::new(read, write)
    }
}

fn queue_legacy_error<W: AsyncWrite, T>(
    framed: &mut FramedWrite<W, JsonRpcMessageCodec<T>>,
    error: &crate::model::JsonRpcError,
) -> std::io::Result<()> {
    // Prepare a complete frame before changing the writer; an encoding error
    // cannot leave a partial JSON message in the output buffer.
    let mut bytes = serde_json::to_vec(&error.as_legacy_wire())?;
    bytes.push(b'\n');
    framed.write_buffer_mut().extend_from_slice(&bytes);
    Ok(())
}

impl<Role: ServiceRole, R, W> Transport<Role> for AsyncRwTransport<Role, R, W>
where
    R: Send + AsyncRead + Unpin,
    W: Send + AsyncWrite + Unpin + 'static,
{
    type Error = std::io::Error;

    fn set_peer_protocol_version(&mut self, version: &crate::model::ProtocolVersion) {
        self.legacy_unknown_error_id = version.has_initialize();
    }

    fn send(
        &mut self,
        item: TxJsonRpcMessage<Role>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let lock = self.write.clone();
        let legacy_unknown_error_id = self.legacy_unknown_error_id;
        let turn = self.send_order.enqueue();
        let closed = self.send_order.closed.clone();
        async move {
            tokio::select! {
                biased;
                _ = closed.cancelled() => Err(std::io::Error::new(
                    std::io::ErrorKind::NotConnected, "Transport is closed",
                )),
                result = async {
                    turn.wait().await;
                    let mut write = lock.lock().await;
                    let write = write.as_mut().ok_or_else(|| std::io::Error::new(
                        std::io::ErrorKind::NotConnected, "Transport is closed",
                    ))?;
                    if legacy_unknown_error_id
                        && let TxJsonRpcMessage::<Role>::Error(error) = &item
                        && error.id.is_none()
                    {
                        queue_legacy_error(write, error)?;
                        return write.flush().await.map_err(Into::into);
                    }
                    write.feed(item).await?;
                    // Read before the flush, which advances the buffer.
                    let oversized = write.write_buffer().capacity() > MAX_RETAINED_BUFFER_CAPACITY;
                    write.flush().await?;
                    if oversized {
                        *write.write_buffer_mut() = BytesMut::new();
                    }
                    Ok(())
                } => result,
            }
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<Role>> {
        loop {
            if let Some(state) = self.pending_error_response.as_mut() {
                let mut write = self.write.lock().await;
                let framed = write.as_mut()?;
                if let PendingErrorResponse::Queue(id) = state {
                    let response = TxJsonRpcMessage::<Role>::error(
                        ErrorData::invalid_request("Invalid request", None),
                        id.clone(),
                    );
                    if self.legacy_unknown_error_id && id.is_none() {
                        let TxJsonRpcMessage::<Role>::Error(error) = response else {
                            unreachable!("error constructor returned a non-error message");
                        };
                        if queue_legacy_error(framed, &error).is_err() {
                            return None;
                        }
                    } else if framed.feed(response).await.is_err() {
                        return None;
                    }
                    *state = PendingErrorResponse::Flush;
                }
                if framed.flush().await.is_err() {
                    return None;
                }
                self.pending_error_response = None;
            }
            // `receive` is polled inside a `select!` in the service loop, so an
            // in-progress line read is dropped whenever another branch (e.g. an
            // outgoing response) becomes ready. `read_line` appends into
            // `self.line_buf` and only reports a line once it hits a delimiter,
            // so a cancelled read leaves its partial bytes there and the next
            // call resumes the same line; the buffer is cleared only after a
            // whole line has been consumed. Clearing at the top of the loop (the
            // behaviour before #947) discarded the partial read and so dropped
            // incoming requests under concurrent response load.
            match self.read_line().await {
                LineRead::Line => {}
                LineRead::Oversized(Some(OversizedMessage::Request(id))) => {
                    self.pending_error_response = Some(PendingErrorResponse::Queue(Some(id)));
                    continue;
                }
                LineRead::Oversized(Some(OversizedMessage::Response(id))) => {
                    return Some(RxJsonRpcMessage::<Role>::error(
                        ErrorData::oversized_message(self.max_line_length),
                        Some(id),
                    ));
                }
                LineRead::Oversized(None) => continue,
                // EOF. Any bytes still in `line_buf` are an incomplete trailing
                // message with no delimiter, so there is nothing to deliver.
                LineRead::Eof => return None,
                LineRead::Io(e) => {
                    tracing::error!("Error reading from stream: {}", e);
                    return None;
                }
            }
            // A returned `read_line` means a full line is buffered. Parse it
            // (borrowing `line_buf`), then clear the buffer, keeping up to
            // `MAX_RETAINED_BUFFER_CAPACITY` for the next read, before handling
            // the parse result.
            let parsed = {
                let line = without_carriage_return(
                    self.line_buf.strip_suffix(b"\n").unwrap_or(&self.line_buf),
                );
                if line.is_empty() {
                    self.line_buf.clear();
                    continue;
                }
                try_parse_with_compatibility::<RxJsonRpcMessage<Role>>(line, "receive")
            };
            self.line_buf.clear();
            self.line_buf.shrink_to(MAX_RETAINED_BUFFER_CAPACITY);
            match parsed {
                Ok(Some(msg)) => return Some(msg),
                Ok(None) => continue,
                Err(JsonRpcMessageCodecError::Serde(e)) => {
                    match e.classify() {
                        serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
                            // The input isn't valid JSON, so there's no message id to correlate a
                            // response to, and replying to invalid data can trigger an error storm
                            // if the peer echoes the response back as more invalid data. This
                            // matches the other official MCP SDKs, which ignore unparsable input.
                            // See https://github.com/modelcontextprotocol/rust-sdk/issues/938
                        }
                        serde_json::error::Category::Data | serde_json::error::Category::Io => {
                            // Well-formed JSON that doesn't match the expected message shape is a
                            // real protocol error rather than unparsable input, so surface it with
                            // an Invalid Request response instead of silently dropping it.
                            self.pending_error_response = Some(PendingErrorResponse::Queue(None));
                        }
                    }
                }
                Err(e) => {
                    tracing::error!("Error reading from stream: {}", e);
                    return None;
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.send_order.closed.cancel();
        let mut write = self.write.lock().await;
        let Some(framed) = write.as_mut() else {
            return Ok(());
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), framed.close())
            .await
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::TimedOut, error));
        write.take();
        result?.map_err(Into::into)
    }
}

#[derive(Debug, Clone)]
pub struct JsonRpcMessageCodec<T> {
    _marker: PhantomData<fn() -> T>,
    next_index: usize,
    max_length: usize,
    is_discarding: bool,
}

impl<T> Default for JsonRpcMessageCodec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> JsonRpcMessageCodec<T> {
    /// Construct a newline-delimited codec with the standard MCP frame limit.
    /// Use `new_with_max_length(usize::MAX)` for trusted unbounded input.
    pub fn new() -> Self {
        Self {
            _marker: PhantomData,
            next_index: 0,
            max_length: DEFAULT_MAX_LINE_LENGTH,
            is_discarding: false,
        }
    }

    pub fn new_with_max_length(max_length: usize) -> Self {
        Self {
            max_length,
            ..Self::new()
        }
    }

    pub fn max_length(&self) -> usize {
        self.max_length
    }
}

fn without_carriage_return(s: &[u8]) -> &[u8] {
    s.strip_suffix(b"\r").unwrap_or(s)
}

/// UTF-8 byte order mark. RFC 8259 §8.1 allows JSON parsers to ignore a leading BOM.
const UTF8_BOM: &[u8; 3] = b"\xEF\xBB\xBF";

/// Check if a method is a standard MCP method (request, response, or notification).
/// This includes both requests and notifications defined in the MCP specification.
///
/// Based on MCP specification 2026-07-28: https://modelcontextprotocol.io/specification/2026-07-28
fn is_standard_method(method: &str) -> bool {
    matches!(
        method,
        "initialize"
            | "ping"
            | "server/discover"
            | "prompts/get"
            | "prompts/list"
            | "resources/list"
            | "resources/read"
            | "resources/subscribe"
            | "resources/unsubscribe"
            | "resources/templates/list"
            | "subscriptions/listen"
            | "tools/call"
            | "tools/list"
            | "completion/complete"
            | "elicitation/create"
            | "logging/setLevel"
            | "roots/list"
            | "sampling/createMessage"
    ) || is_standard_notification(method)
}

fn is_standard_notification(method: &str) -> bool {
    matches!(
        method,
        "notifications/cancelled"
            | "notifications/initialized"
            | "notifications/message"
            | "notifications/progress"
            | "notifications/prompts/list_changed"
            | "notifications/resources/list_changed"
            | "notifications/resources/updated"
            | "notifications/roots/list_changed"
            | "notifications/subscriptions/acknowledged"
            | "notifications/tools/list_changed"
    )
}

/// Determines if a notification should be ignored for compatibility.
fn should_ignore_notification(json_value: &serde_json::Value, method: &str) -> bool {
    if json_value.get("id").is_some() {
        return false;
    }

    // Ignore non-MCP notifications (like LSP messages) for compatibility.
    !is_standard_method(method)
}

/// Try to parse a message with compatibility handling for non-standard notifications
fn try_parse_with_compatibility<T: serde::de::DeserializeOwned>(
    line: &[u8],
    context: &str,
) -> Result<Option<T>, JsonRpcMessageCodecError> {
    let frame_bytes = line.len();
    let line = line.strip_prefix(UTF8_BOM.as_slice()).unwrap_or(line);
    let error = match serde_json::from_slice(line) {
        Ok(item) => return Ok(Some(item)),
        Err(error) => error,
    };

    // Only valid UTF-8 JSON can qualify for the compatibility exception.
    if let Ok(line_str) = std::str::from_utf8(line)
        && let Ok(json_value) = serde_json::from_str::<serde_json::Value>(line_str)
        && let Some(method) = json_value.get("method").and_then(serde_json::Value::as_str)
    {
        if should_ignore_notification(&json_value, method) {
            tracing::trace!(context, frame_bytes, "ignoring non-MCP notification");
            return Ok(None);
        }
        // An error here would make the transport reply, which MCP forbids for
        // notifications.
        if json_value.get("id").is_none() && is_standard_notification(method) {
            tracing::debug!(context, frame_bytes, "ignoring malformed notification");
            return Ok(None);
        }
    }

    // Neither the frame nor the serde error text (which may quote input) is
    // suitable for diagnostics. Report the rejection once, on either receive path.
    tracing::debug!(
        context,
        frame_bytes,
        category = ?error.classify(),
        line = error.line(),
        column = error.column(),
        "failed to decode JSON-RPC frame"
    );
    Err(JsonRpcMessageCodecError::Serde(error))
}

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum JsonRpcMessageCodecError {
    #[error("max line length exceeded")]
    MaxLineLengthExceeded,
    #[error("serde error {0}")]
    Serde(#[from] serde_json::Error),
    #[error("io error {0}")]
    Io(#[from] std::io::Error),
}

impl From<JsonRpcMessageCodecError> for std::io::Error {
    fn from(value: JsonRpcMessageCodecError) -> Self {
        match value {
            JsonRpcMessageCodecError::MaxLineLengthExceeded => {
                std::io::Error::new(std::io::ErrorKind::InvalidData, value)
            }
            JsonRpcMessageCodecError::Serde(e) => e.into(),
            JsonRpcMessageCodecError::Io(e) => e,
        }
    }
}

impl<T: DeserializeOwned> Decoder for JsonRpcMessageCodec<T> {
    type Item = T;

    type Error = JsonRpcMessageCodecError;

    fn decode(
        &mut self,
        buf: &mut BytesMut,
    ) -> Result<Option<Self::Item>, JsonRpcMessageCodecError> {
        loop {
            // Determine how far into the buffer we'll search for a newline. If
            // there's no max_length set, we'll read to the end of the buffer.
            let read_to = std::cmp::min(self.max_length.saturating_add(1), buf.len());

            let newline_offset = buf[self.next_index..read_to]
                .iter()
                .position(|b| *b == b'\n');

            match (self.is_discarding, newline_offset) {
                (true, Some(offset)) => {
                    // If we found a newline, discard up to that offset and
                    // then stop discarding. On the next iteration, we'll try
                    // to read a line normally.
                    buf.advance(offset + self.next_index + 1);
                    self.is_discarding = false;
                    self.next_index = 0;
                }
                (true, None) => {
                    // Otherwise, we didn't find a newline, so we'll discard
                    // everything we read. On the next iteration, we'll continue
                    // discarding up to max_len bytes unless we find a newline.
                    buf.advance(read_to);
                    self.next_index = 0;
                    if buf.is_empty() {
                        return Ok(None);
                    }
                }
                (false, Some(offset)) => {
                    // Found a line!
                    let newline_index = offset + self.next_index;
                    self.next_index = 0;
                    let line = buf.split_to(newline_index + 1);
                    let line = &line[..line.len() - 1];
                    let line = without_carriage_return(line);
                    // A blank line carries no message.
                    if line.is_empty() {
                        continue;
                    }

                    if let Some(item) = try_parse_with_compatibility(line, "decode")? {
                        return Ok(Some(item));
                    }
                    // A skipped notification does not ask FramedRead for more input.
                    // There may already be another complete frame in the buffer.
                }
                (false, None) if buf.len() > self.max_length => {
                    // Reached the maximum length without finding a
                    // newline, return an error and start discarding on the
                    // next call.
                    self.is_discarding = true;
                    return Err(JsonRpcMessageCodecError::MaxLineLengthExceeded);
                }
                (false, None) => {
                    // We didn't find a line or reach the length limit, so the next
                    // call will resume searching at the current offset.
                    self.next_index = read_to;
                    return Ok(None);
                }
            }
        }
    }

    fn decode_eof(&mut self, buf: &mut BytesMut) -> Result<Option<T>, JsonRpcMessageCodecError> {
        Ok(match self.decode(buf)? {
            Some(frame) => Some(frame),
            None => {
                self.next_index = 0;
                // No terminating newline - return remaining data, if any
                if buf.is_empty() || buf == &b"\r"[..] {
                    None
                } else {
                    let line = buf.split_to(buf.len());
                    let line = without_carriage_return(&line);

                    // Use compatibility handling function
                    let item = match try_parse_with_compatibility(line, "decode_eof")? {
                        Some(item) => item,
                        None => return Ok(None), // Skip non-standard message
                    };
                    Some(item)
                }
            }
        })
    }
}

impl<T: Serialize> Encoder<T> for JsonRpcMessageCodec<T> {
    type Error = JsonRpcMessageCodecError;

    fn encode(&mut self, item: T, buf: &mut BytesMut) -> Result<(), JsonRpcMessageCodecError> {
        let start = buf.len();
        if let Err(error) = serde_json::to_writer((&mut *buf).writer(), &item) {
            // A serializer can fail after writing a prefix. Keep previously
            // queued frames, but do not leave the partial frame in the buffer.
            buf.truncate(start);
            return Err(error.into());
        }
        buf.put_u8(b'\n');
        Ok(())
    }
}
