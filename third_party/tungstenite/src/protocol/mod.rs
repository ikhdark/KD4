// KD4: production-only vendor; upstream revision in Cargo.toml. Handshake logging redacted.
//! Generic WebSocket message stream.

pub mod frame;

mod message;

pub use self::{frame::CloseFrame, message::Message};

use self::{
    frame::{
        coding::{CloseCode, Control as OpCtl, Data as OpData, OpCode},
        retry_interrupted, Fragment, Frame, FrameCodec,
    },
    message::{IncompleteMessage, MessageType},
};
use crate::{
    error::{CapacityError, Error, ProtocolError, Result},
    extensions::{compression::DecompressionError, Extensions, ExtensionsConfig},
    protocol::frame::Utf8Bytes,
};
use log::*;
use std::{
    io::{self, Read, Write},
    mem::replace,
};

/// Indicates a Client or Server role of the websocket
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// This socket is a server
    Server,
    /// This socket is a client
    Client,
}

/// The configuration for WebSocket connection.
///
/// # Example
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct WebSocketConfig {
    /// Read buffer capacity. This buffer is eagerly allocated and used for receiving
    /// messages.
    ///
    /// For high read load scenarios a larger buffer, e.g. 128 KiB, improves performance.
    ///
    /// For scenarios where you expect a lot of connections and don't need high read load
    /// performance a smaller buffer, e.g. 4 KiB, would be appropriate to lower total
    /// memory usage.
    ///
    /// The default value is 128 KiB.
    pub read_buffer_size: usize,
    /// The target minimum size of the write buffer to reach before writing the data
    /// to the underlying stream.
    /// The default value is 128 KiB.
    ///
    /// If set to `0` each message will be eagerly written to the underlying stream.
    /// It is often more optimal to allow them to buffer a little, hence the default value.
    ///
    /// Note: [`flush`](WebSocket::flush) will always fully write the buffer regardless.
    pub write_buffer_size: usize,
    /// The max size of the application write buffer in bytes. A bounded queued Pong or Close
    /// is flushed separately. Setting this can provide backpressure
    /// in the case the write buffer is filling up due to write errors.
    /// The default value is unlimited.
    ///
    /// Note: The write buffer only builds up past [`write_buffer_size`](Self::write_buffer_size)
    /// when writes to the underlying stream are failing. So the **write buffer can not
    /// fill up if you are not observing write errors even if not flushing**.
    ///
    /// Note: Should always be at least [`write_buffer_size + 1 message`](Self::write_buffer_size)
    /// and probably a little more depending on error handling strategy.
    pub max_write_buffer_size: usize,
    /// The maximum size of an incoming message. `None` means no size limit. The default value is 64 MiB
    /// which should be reasonably big for all normal use-cases but small enough to prevent
    /// memory eating by a malicious user.
    pub max_message_size: Option<usize>,
    /// The maximum size of a single incoming message frame. `None` means no size limit. The limit is for
    /// frame payload NOT including the frame header. The default value is 16 MiB which should
    /// be reasonably big for all normal use-cases but small enough to prevent memory eating
    /// by a malicious user.
    pub max_frame_size: Option<usize>,
    /// When set to `true`, the server will accept and handle unmasked frames
    /// from the client. According to the RFC 6455, the server must close the
    /// connection to the client in such cases, however it seems like there are
    /// some popular libraries that are sending unmasked frames, ignoring the RFC.
    /// By default this option is set to `false`, i.e. according to RFC 6455.
    pub accept_unmasked_frames: bool,
    /// Construction and negotiation configuration for optional extensions to the base websocket protocol.
    /// Extensions cannot be changed on an established connection.
    ///
    /// Some extensions may require optional features to be enabled at build
    /// time to be supported.
    pub extensions: ExtensionsConfig,
}

impl Default for WebSocketConfig {
    fn default() -> Self {
        Self {
            read_buffer_size: 128 * 1024,
            write_buffer_size: 128 * 1024,
            max_write_buffer_size: usize::MAX,
            max_message_size: Some(64 << 20),
            max_frame_size: Some(16 << 20),
            accept_unmasked_frames: false,
            extensions: ExtensionsConfig::default(),
        }
    }
}

impl WebSocketConfig {
    /// Set [`Self::read_buffer_size`].
    pub fn read_buffer_size(mut self, read_buffer_size: usize) -> Self {
        self.read_buffer_size = read_buffer_size;
        self
    }

    /// Set [`Self::write_buffer_size`].
    pub fn write_buffer_size(mut self, write_buffer_size: usize) -> Self {
        self.write_buffer_size = write_buffer_size;
        self
    }

    /// Set [`Self::max_write_buffer_size`].
    pub fn max_write_buffer_size(mut self, max_write_buffer_size: usize) -> Self {
        self.max_write_buffer_size = max_write_buffer_size;
        self
    }

    /// Set [`Self::max_message_size`].
    pub fn max_message_size(mut self, max_message_size: Option<usize>) -> Self {
        self.max_message_size = max_message_size;
        self
    }

    /// Set [`Self::max_frame_size`].
    pub fn max_frame_size(mut self, max_frame_size: Option<usize>) -> Self {
        self.max_frame_size = max_frame_size;
        self
    }

    /// Set [`Self::accept_unmasked_frames`].
    pub fn accept_unmasked_frames(mut self, accept_unmasked_frames: bool) -> Self {
        self.accept_unmasked_frames = accept_unmasked_frames;
        self
    }

    /// Panic if values are invalid.
    pub(crate) fn assert_valid(&self) {
        assert!(
            self.max_write_buffer_size > self.write_buffer_size,
            "WebSocketConfig::max_write_buffer_size must be greater than write_buffer_size, \
            see WebSocketConfig docs`"
        );
    }
}

/// WebSocket input-output stream.
///
/// This is THE structure you want to create to be able to speak the WebSocket protocol.
/// It may be created by calling `connect`, `accept` or `client` functions.
///
/// Use [`WebSocket::read`], [`WebSocket::send`] to received and send messages.
#[derive(Debug)]
pub struct WebSocket<Stream> {
    /// The underlying socket.
    socket: Stream,
    /// The context for managing a WebSocket.
    context: WebSocketContext,
}

impl<Stream> WebSocket<Stream> {
    /// Convert a raw socket into a WebSocket without performing a handshake.
    ///
    /// Call this function if you're using Tungstenite as a part of a web framework
    /// or together with an existing one. If you need an initial handshake, use
    /// `connect()` or `accept()` functions of the crate to construct a websocket.
    ///
    /// # Panics
    /// Panics if config is invalid e.g. `max_write_buffer_size <= write_buffer_size`.
    pub fn from_raw_socket(stream: Stream, role: Role, config: Option<WebSocketConfig>) -> Self {
        WebSocket { socket: stream, context: WebSocketContext::new(role, config) }
    }

    /// Convert a raw socket into a WebSocket without performing a handshake.
    pub fn from_raw_socket_with_extensions(
        stream: Stream,
        role: Role,
        config: Option<WebSocketConfig>,
        extensions: Extensions,
    ) -> Self {
        let conf = config.unwrap_or_default();
        let context =
            WebSocketContext::_new(role, FrameCodec::new(conf.read_buffer_size), conf, extensions);
        WebSocket { socket: stream, context }
    }

    /// Convert a raw socket into a WebSocket without performing a handshake.
    ///
    /// Call this function if you're using Tungstenite as a part of a web framework
    /// or together with an existing one. If you need an initial handshake, use
    /// `connect()` or `accept()` functions of the crate to construct a websocket.
    ///
    /// # Panics
    /// Panics if config is invalid e.g. `max_write_buffer_size <= write_buffer_size`.
    pub fn from_partially_read(
        stream: Stream,
        part: Vec<u8>,
        role: Role,
        config: Option<WebSocketConfig>,
    ) -> Self {
        WebSocket {
            socket: stream,
            context: WebSocketContext::from_partially_read(part, role, config),
        }
    }

    pub(crate) fn from_partially_read_with_extensions(
        stream: Stream,
        part: Vec<u8>,
        role: Role,
        config: Option<WebSocketConfig>,
        extensions: Extensions,
    ) -> Self {
        WebSocket {
            socket: stream,
            context: WebSocketContext::from_partially_read_with_extensions(
                part, role, config, extensions,
            ),
        }
    }

    /// Consumes the `WebSocket` and returns the underlying stream.
    pub fn into_inner(self) -> Stream {
        self.socket
    }

    /// Returns a shared reference to the inner stream.
    pub fn get_ref(&self) -> &Stream {
        &self.socket
    }
    /// Returns a mutable reference to the inner stream.
    pub fn get_mut(&mut self) -> &mut Stream {
        &mut self.socket
    }

    /// Change the configuration without changing negotiated extensions.
    /// A read-buffer size change applies to future transport reads; pending input is retained.
    ///
    /// # Panics
    /// Panics if the callback changes extension configuration or produces an invalid config
    /// (e.g. `max_write_buffer_size <= write_buffer_size`).
    pub fn set_config(&mut self, set_func: impl FnOnce(&mut WebSocketConfig)) {
        self.context.set_config(set_func);
    }

    /// Read the configuration.
    pub fn get_config(&self) -> &WebSocketConfig {
        self.context.get_config()
    }

    /// Check if it is possible to read messages.
    ///
    /// Reading is impossible after receiving `Message::Close`. It is still possible after
    /// sending close frame since the peer still may send some data before confirming close.
    pub fn can_read(&self) -> bool {
        self.context.can_read()
    }

    /// Check if it is possible to write messages.
    ///
    /// Writing gets impossible immediately after sending or receiving `Message::Close`.
    pub fn can_write(&self) -> bool {
        self.context.can_write()
    }
}

impl<Stream: Read + Write> WebSocket<Stream> {
    /// Read a message from stream, if possible.
    ///
    /// This will also queue responses to ping and close messages. These responses
    /// will be written and flushed on the next call to [`read`](Self::read),
    /// [`write`](Self::write) or [`flush`](Self::flush). A blocking transport
    /// may block while sending those responses.
    ///
    /// # Closing the connection
    /// When the remote endpoint decides to close the connection this will return
    /// the close message with an optional close frame.
    ///
    /// You should continue calling [`read`](Self::read), [`write`](Self::write) or
    /// [`flush`](Self::flush) to drive the reply to the close frame until [`Error::ConnectionClosed`]
    /// is returned. Once that happens it is safe to drop the underlying connection.
    pub fn read(&mut self) -> Result<Message> {
        self.context.read(&mut self.socket)
    }

    /// Read with a cooperative frame budget for asynchronous transport adapters.
    ///
    /// `Ok(None)` means the budget expired before a complete message arrived.
    /// The adapter must yield and schedule another poll. I/O readiness errors
    /// are reported separately, and any partial message is retained.
    #[doc(hidden)]
    pub fn read_with_frame_budget(
        &mut self,
        frames: std::num::NonZeroUsize,
    ) -> Result<Option<Message>> {
        self.context.read_internal(&mut self.socket, Some(frames.get()))
    }

    /// Writes and immediately flushes a message.
    /// Equivalent to calling [`write`](Self::write) then [`flush`](Self::flush).
    pub fn send(&mut self, message: Message) -> Result<()> {
        self.write(message)?;
        self.flush()
    }

    /// Write a message to the provided stream, if possible.
    ///
    /// A subsequent call should be made to [`flush`](Self::flush) to flush writes.
    ///
    /// In the event of stream write failure the message frame will be stored
    /// in the write buffer and will try again on the next call to [`write`](Self::write)
    /// or [`flush`](Self::flush).
    ///
    /// If the write buffer would exceed the configured [`WebSocketConfig::max_write_buffer_size`]
    /// [`Err(WriteBufferFull(msg_frame))`](Error::WriteBufferFull) is returned.
    ///
    /// This call will generally not flush. However, if there are queued automatic messages
    /// they will be written and eagerly flushed.
    ///
    /// For example, upon receiving ping messages tungstenite queues pong replies automatically.
    /// The next call to [`read`](Self::read), [`write`](Self::write) or [`flush`](Self::flush)
    /// will write & flush the pong reply. This means you should not respond to ping frames manually.
    ///
    /// You can however send pong frames manually in order to indicate a unidirectional heartbeat
    /// as described in [RFC 6455](https://tools.ietf.org/html/rfc6455#section-5.5.3). Note that
    /// if [`read`](Self::read) returns a ping, you should [`flush`](Self::flush) before passing
    /// a custom pong to [`write`](Self::write), otherwise the automatic queued response to the
    /// ping will not be sent as it will be replaced by your custom pong message.
    ///
    /// # Errors
    /// - If the WebSocket's write buffer is full, [`Error::WriteBufferFull`] will be returned
    ///   along with the equivalent passed message frame.
    /// - If the connection is closed and should be dropped, this will return [`Error::ConnectionClosed`].
    /// - If you try again after [`Error::ConnectionClosed`] was returned either from here or from
    ///   [`read`](Self::read), [`Error::AlreadyClosed`] will be returned. This indicates a program
    ///   error on your part.
    /// - [`Error::Io`] is returned if the underlying connection returns an error
    ///   (consider these fatal except for WouldBlock).
    /// The configured [`WebSocketConfig::max_message_size`] applies only to incoming messages.
    pub fn write(&mut self, message: Message) -> Result<()> {
        self.context.write(&mut self.socket, message)
    }

    /// Flush writes.
    ///
    /// Ensures all messages previously passed to [`write`](Self::write) and automatic
    /// queued pong responses are written & flushed into the underlying stream.
    pub fn flush(&mut self) -> Result<()> {
        self.context.flush(&mut self.socket)
    }

    /// Close the connection.
    ///
    /// This function guarantees that the close frame will be queued.
    /// There is no need to call it again. Calling this function is
    /// the same as calling `write(Message::Close(..))`.
    ///
    /// After queuing the close frame you should continue calling [`read`](Self::read) or
    /// [`flush`](Self::flush) to drive the close handshake to completion.
    ///
    /// The websocket RFC defines that the underlying connection should be closed
    /// by the server. Tungstenite takes care of this asymmetry for you.
    ///
    /// When the close handshake is finished (we have both sent and received
    /// a close message), [`read`](Self::read) or [`flush`](Self::flush) will return
    /// [Error::ConnectionClosed] if this endpoint is the server.
    ///
    /// If this endpoint is a client, [Error::ConnectionClosed] will only be
    /// returned after the server has closed the underlying connection.
    ///
    /// It is thus safe to drop the underlying connection as soon as [Error::ConnectionClosed]
    /// is returned from [`read`](Self::read) or [`flush`](Self::flush).
    pub fn close(&mut self, code: Option<CloseFrame>) -> Result<()> {
        self.context.close(&mut self.socket, code)
    }

    /// Old name for [`read`](Self::read).
    #[deprecated(note = "Use `read`")]
    pub fn read_message(&mut self) -> Result<Message> {
        self.read()
    }

    /// Old name for [`send`](Self::send).
    #[deprecated(note = "Use `send`")]
    pub fn write_message(&mut self, message: Message) -> Result<()> {
        self.send(message)
    }

    /// Old name for [`flush`](Self::flush).
    #[deprecated(note = "Use `flush`")]
    pub fn write_pending(&mut self) -> Result<()> {
        self.flush()
    }
}

/// A context for managing WebSocket stream.
#[derive(Debug)]
pub struct WebSocketContext {
    /// Server or client?
    role: Role,
    /// encoder/decoder of frame.
    frame: FrameCodec,
    /// The state of processing, either "active" or "closing".
    state: WebSocketState,
    /// Receive: an incomplete message being processed.
    incomplete: Option<IncompleteMessage>,
    /// Send in addition to regular messages E.g. "pong" or "close".
    additional_send: Option<Frame>,
    /// True indicates there is an additional message (like a pong)
    /// that failed to flush previously and we should try again.
    unflushed_additional: bool,
    /// Send: a message written in pieces whose frame is not queued yet.
    joined_send: Option<JoinedSend>,
    /// The configuration for the websocket session.
    config: WebSocketConfig,
    // Container for extensions.
    extensions: Extensions,
}

/// The pieces of one outgoing message accepted so far, after extension encoding.
#[derive(Debug)]
struct JoinedSend {
    opcode: OpData,
    payload: Vec<u8>,
}

impl WebSocketContext {
    /// Create a WebSocket context that manages a post-handshake stream.
    ///
    /// # Panics
    /// Panics if config is invalid e.g. `max_write_buffer_size <= write_buffer_size`.
    pub fn new(role: Role, config: Option<WebSocketConfig>) -> Self {
        let conf = config.unwrap_or_default();
        Self::_new(
            role,
            FrameCodec::new(conf.read_buffer_size),
            conf,
            conf.extensions.into_unnegotiated_context(role),
        )
    }

    /// Create a WebSocket context that manages an post-handshake stream.
    ///
    /// # Panics
    /// Panics if config is invalid e.g. `max_write_buffer_size <= write_buffer_size`.
    pub fn from_partially_read(part: Vec<u8>, role: Role, config: Option<WebSocketConfig>) -> Self {
        let conf = config.unwrap_or_default();
        let extensions = conf.extensions.into_unnegotiated_context(role);
        Self::_new(
            role,
            FrameCodec::from_partially_read(part, conf.read_buffer_size),
            conf,
            extensions,
        )
    }

    /// Create a WebSocket context for a post-handshake stream with the enabled extensions.
    ///
    /// Where [`WebSocketContext::from_partially_read`] infers the enabled
    /// extensions from the [`WebSocketConfig`], this allows the caller to
    /// explicitly sets the extensions in use for the connection.
    pub(crate) fn from_partially_read_with_extensions(
        part: Vec<u8>,
        role: Role,
        config: Option<WebSocketConfig>,
        extensions: Extensions,
    ) -> Self {
        let conf = config.unwrap_or_default();
        Self::_new(
            role,
            FrameCodec::from_partially_read(part, conf.read_buffer_size),
            conf,
            extensions,
        )
    }

    fn _new(
        role: Role,
        mut frame: FrameCodec,
        config: WebSocketConfig,
        extensions: Extensions,
    ) -> Self {
        config.assert_valid();
        frame.set_max_out_buffer_len(config.max_write_buffer_size);
        frame.set_out_buffer_write_len(config.write_buffer_size);
        Self {
            role,
            frame,
            state: WebSocketState::Active,
            incomplete: None,
            additional_send: None,
            unflushed_additional: false,
            joined_send: None,
            config,
            extensions,
        }
    }

    /// Change the configuration without changing negotiated extensions.
    /// A read-buffer size change applies to future transport reads; pending input is retained.
    ///
    /// # Panics
    /// Panics if the callback changes extension configuration or produces an invalid config
    /// (e.g. `max_write_buffer_size <= write_buffer_size`).
    pub fn set_config(&mut self, set_func: impl FnOnce(&mut WebSocketConfig)) {
        let mut config = self.config;
        set_func(&mut config);
        config.assert_valid();
        #[cfg(feature = "deflate")]
        assert_eq!(
            config.extensions.permessage_deflate, self.config.extensions.permessage_deflate,
            "extensions cannot change on an established WebSocket"
        );
        self.frame.set_in_buffer_read_len(config.read_buffer_size);
        self.frame.set_max_out_buffer_len(config.max_write_buffer_size);
        self.frame.set_out_buffer_write_len(config.write_buffer_size);
        self.config = config;
    }

    /// Read the configuration.
    pub fn get_config(&self) -> &WebSocketConfig {
        &self.config
    }

    /// Check if it is possible to read messages.
    ///
    /// Reading is impossible after receiving `Message::Close`. It is still possible after
    /// sending close frame since the peer still may send some data before confirming close.
    pub fn can_read(&self) -> bool {
        self.state.can_read()
    }

    /// Check if it is possible to write messages.
    ///
    /// Writing gets impossible immediately after sending or receiving `Message::Close`.
    pub fn can_write(&self) -> bool {
        self.state.is_active()
    }

    /// Read a message from the provided stream, if possible.
    ///
    /// This function can write and flush automatic pong or close responses.
    /// A blocking transport may block while sending those responses.
    pub fn read<Stream>(&mut self, stream: &mut Stream) -> Result<Message>
    where
        Stream: Read + Write,
    {
        self.read_internal(stream, None).map(|message| {
            message.expect("unlimited read can only return a message or an error")
        })
    }

    fn read_internal<Stream: Read + Write>(
        &mut self,
        stream: &mut Stream,
        mut remaining_frames: Option<usize>,
    ) -> Result<Option<Message>> {
        self.state.check_not_terminated()?;

        loop {
            if self.additional_send.is_some()
                || self.unflushed_additional
                || (self.role == Role::Server && !self.state.can_read())
            {
                // Since we may get ping or close, we need to reply to the messages even during read.
                match self.flush(stream) {
                    Ok(_) => {}
                    Err(Error::Io(err))
                        if err.kind() == io::ErrorKind::WouldBlock && self.state.can_read() =>
                    {
                        // If blocked continue reading, but try again later
                        self.unflushed_additional = true;
                    }
                    Err(err) => return Err(err),
                }
            }

            // If we get here, either write blocks or we have nothing to write.
            // Thus if read blocks, just let it return WouldBlock.
            if let Some(message) = self.read_message_frame(stream)? {
                trace!(
                    "received message: kind={}, payload_len={}",
                    match &message {
                        Message::Text(_) => "text",
                        Message::Binary(_) => "binary",
                        Message::Ping(_) => "ping",
                        Message::Pong(_) => "pong",
                        Message::Close(_) => "close",
                        Message::Frame(_) => "frame",
                    },
                    message.len()
                );
                return Ok(Some(message));
            }
            if let Some(remaining) = &mut remaining_frames {
                *remaining -= 1;
                if *remaining == 0 {
                    return Ok(None);
                }
            }
        }
    }

    /// Write a message to the provided stream.
    ///
    /// A subsequent call should be made to [`flush`](Self::flush) to flush writes.
    ///
    /// In the event of stream write failure the message frame will be stored
    /// in the write buffer and will try again on the next call to [`write`](Self::write)
    /// or [`flush`](Self::flush).
    ///
    /// If the write buffer would exceed the configured [`WebSocketConfig::max_write_buffer_size`]
    /// [`Err(WriteBufferFull(msg_frame))`](Error::WriteBufferFull) is returned.
    pub fn write<Stream>(&mut self, stream: &mut Stream, message: Message) -> Result<()>
    where
        Stream: Read + Write,
    {
        // When terminated, return AlreadyClosed.
        self.state.check_not_terminated()?;

        // Do not write after sending a close frame.
        if !self.state.is_active() {
            return Err(Error::Protocol(ProtocolError::SendAfterClosing));
        }

        let message = match message {
            Message::Frame(frame) if frame.is_joined_part() => {
                return self.write_joined_part(stream, frame);
            }
            message => message,
        };
        // Another data message replaces a joined one that never got its final piece.
        let is_data_message = match &message {
            Message::Text(_) | Message::Binary(_) => true,
            Message::Frame(frame) => matches!(frame.header().opcode, OpCode::Data(_)),
            _ => false,
        };
        if is_data_message {
            self.discard_joined_send();
        }

        let mut used_compressor = false;
        let mut prepare_data_frame = |data, opdata, fragment| -> Result<Frame, ProtocolError> {
            let is_final = fragment == Fragment::Final;
            if let Some(compressor) = self.extensions.per_message_compressor() {
                used_compressor = true;
                let compressed = compressor(&data, fragment)?;
                return Ok(Frame::compressed_message(compressed, opdata, is_final));
            }
            Ok(Frame::message(data, OpCode::Data(opdata), is_final))
        };

        let frame = match message {
            Message::Text(data) => prepare_data_frame(data.into(), OpData::Text, Fragment::Final)?,
            Message::Binary(data) => prepare_data_frame(data, OpData::Binary, Fragment::Final)?,
            Message::Ping(data) => {
                let frame = Frame::ping(data);
                Self::validate_control_frame(&frame)?;
                frame
            }
            Message::Pong(data) => {
                let frame = Frame::pong(data);
                Self::validate_control_frame(&frame)?;
                self.set_additional(frame);
                // Try to write this now, but don't eagerly flush a manual Pong.
                // Keep it pending if the write buffer is full.
                let pong = self.additional_send.take().expect("queued pong");
                return match self.buffer_frame(stream, pong) {
                    Err(Error::WriteBufferFull(message)) => {
                        let Message::Frame(pong) = *message else { unreachable!() };
                        self.set_additional(pong);
                        Ok(())
                    }
                    result => result,
                };
            }
            Message::Close(code) => return self.close(stream, code),
            Message::Frame(frame) => match frame.header().opcode {
                OpCode::Control(control) => {
                    Self::validate_control_frame(&frame)?;
                    if control == OpCtl::Close {
                        return self.close(stream, frame.into_close()?);
                    }
                    frame
                }
                OpCode::Data(OpData::Reserved(opcode)) => {
                    return Err(ProtocolError::UnknownDataFrameType(opcode).into());
                }
                OpCode::Data(opcode) if frame.should_encode_extensions() => {
                    let fragment =
                        if frame.header().is_final { Fragment::Final } else { Fragment::More };
                    prepare_data_frame(frame.into_payload(), opcode, fragment)?
                }
                _ => frame,
            },
        };

        if let Err(err) = self.buffer_frame(stream, frame) {
            if used_compressor && matches!(err, Error::WriteBufferFull(_)) {
                // The peer will not see these bytes unless the caller explicitly retries.
                // Each accepted fragment is byte-aligned by a sync flush, so starting from
                // an empty compressor history cannot introduce an invalid reference.
                self.extensions.reset_message_compressor();
            }
            return Err(err);
        }
        if self.additional_send.is_some() || self.unflushed_additional {
            self.flush(stream)?;
        }
        Ok(())
    }

    /// Accept one piece of a [`Frame::message_part`] message. Only the final
    /// piece queues a frame; until then the peer has been sent nothing.
    fn write_joined_part<Stream>(&mut self, stream: &mut Stream, part: Frame) -> Result<()>
    where
        Stream: Read + Write,
    {
        let is_final = part.header().is_final;
        match part.header().opcode {
            OpCode::Data(OpData::Continue) if self.joined_send.is_some() => {}
            OpCode::Data(opcode @ (OpData::Text | OpData::Binary)) => {
                self.discard_joined_send();
                self.joined_send = Some(JoinedSend { opcode, payload: Vec::new() });
            }
            OpCode::Data(OpData::Reserved(opcode)) => {
                return Err(ProtocolError::UnknownDataFrameType(opcode).into());
            }
            _ => return Err(ProtocolError::UnexpectedContinueFrame.into()),
        }
        let joined = self.joined_send.as_mut().expect("joined message in progress");
        let fragment = if is_final { Fragment::Final } else { Fragment::More };
        let compressed =
            match self.extensions.join_message_part(part.payload(), fragment, &mut joined.payload)
            {
                Ok(compressed) => compressed,
                Err(err) => {
                    // The failed compressor has already been reset.
                    self.joined_send = None;
                    return Err(ProtocolError::from(err).into());
                }
            };
        if !is_final {
            return Ok(());
        }

        let JoinedSend { opcode, payload } =
            self.joined_send.take().expect("joined message in progress");
        let frame = if compressed {
            Frame::compressed_message(payload.into(), opcode, true)
        } else {
            Frame::message(payload, OpCode::Data(opcode), true)
        };
        if let Err(err) = self.buffer_frame(stream, frame) {
            if compressed && matches!(err, Error::WriteBufferFull(_)) {
                // As in `write`: the peer will not see these bytes.
                self.extensions.reset_message_compressor();
            }
            return Err(err);
        }
        if self.additional_send.is_some() || self.unflushed_additional {
            self.flush(stream)?;
        }
        Ok(())
    }

    /// Drop a joined message that was never finished. Its pieces advanced the
    /// compressor without reaching the peer, so the compressor starts over; every
    /// message the peer did receive ended byte-aligned on a sync flush.
    fn discard_joined_send(&mut self) {
        if self.joined_send.take().is_some() {
            self.extensions.reset_message_compressor();
        }
    }

    /// Flush writes.
    ///
    /// Ensures all messages previously passed to [`write`](Self::write) and automatically
    /// queued pong responses are written & flushed into the `stream`.
    #[inline]
    pub fn flush<Stream>(&mut self, stream: &mut Stream) -> Result<()>
    where
        Stream: Read + Write,
    {
        self.state.check_not_terminated()?;
        // Drain older data first. Allow one bounded protocol control frame independently
        // of the user-data write cap, even when that cap is smaller than a Ping or Close.
        self.frame.write_out_buffer(stream)?;
        if let Some(additional) = self.additional_send.take() {
            self.unflushed_additional = true;
            let additional = self.prepare_frame_for_send(additional);
            self.frame.queue_frame(additional);
            self.frame.write_out_buffer(stream)?;
        }
        retry_interrupted(|| stream.flush())?;
        self.unflushed_additional = false;

        // RFC 6455: the server closes the transport once both close frames are exchanged.
        if self.role == Role::Server && !self.state.can_read() {
            self.state = WebSocketState::Terminated;
            return Err(Error::ConnectionClosed);
        }
        Ok(())
    }

    /// Close the connection, retaining the Close frame across transport backpressure.
    pub fn close<Stream>(&mut self, stream: &mut Stream, code: Option<CloseFrame>) -> Result<()>
    where
        Stream: Read + Write,
    {
        if let WebSocketState::Active = self.state {
            if code.as_ref().is_some_and(|close| !close.code.is_allowed()) {
                return Err(ProtocolError::InvalidCloseSequence.into());
            }
            let frame = Frame::close(code);
            Self::validate_control_frame(&frame)?;
            self.set_additional(frame);
            self.state = WebSocketState::ClosedByUs;
        }
        self.flush(stream)
    }

    fn validate_control_frame(frame: &Frame) -> Result<()> {
        let header = frame.header();
        if !header.is_final {
            return Err(ProtocolError::FragmentedControlFrame.into());
        }
        if frame.payload().len() > 125 {
            return Err(ProtocolError::ControlFrameTooBig.into());
        }
        if header.rsv1 || header.rsv2 || header.rsv3 {
            return Err(ProtocolError::NonZeroReservedBits.into());
        }
        if let OpCode::Control(OpCtl::Reserved(opcode)) = header.opcode {
            return Err(ProtocolError::UnknownControlFrameType(opcode).into());
        }
        Ok(())
    }

    /// Try to decode one message frame. May return None.
    fn read_message_frame(&mut self, stream: &mut impl Read) -> Result<Option<Message>> {
        let frame = match self
            .frame
            .read_frame(
                stream,
                self.config.max_frame_size,
                Some(self.role),
                self.config.accept_unmasked_frames,
            )
            .check_connection_reset(self.state)?
        {
            None => {
                // Connection closed by peer
                return match replace(&mut self.state, WebSocketState::Terminated) {
                    WebSocketState::ClosedByPeer | WebSocketState::CloseAcknowledged => {
                        Err(Error::ConnectionClosed)
                    }
                    _ => Err(Error::Protocol(ProtocolError::ResetWithoutClosingHandshake)),
                };
            }
            Some(frame) => frame,
        };

        if !self.state.can_read() {
            return Err(Error::Protocol(ProtocolError::ReceivedAfterClosing));
        }

        let (is_compressed, decompressor) = {
            let decompressor = self.extensions.per_message_decompressor();
            let hdr = frame.header();
            // Per RFC 6455, the RSV1, RSV2, and RSV3 bits
            //
            //   MUST be 0 unless an extension is negotiated that defines
            //   meanings for non-zero values.  If a nonzero value is
            //   received and none of the negotiated extensions defines the
            //   meaning of such a nonzero value, the receiving endpoint
            //   MUST _Fail the WebSocket Connection_.
            //
            // Per RFC 7692:
            //
            //   This document allocates the RSV1 bit of the WebSocket
            //   header for PMCEs and calls the bit the "Per-Message
            //   Compressed" bit.  On a WebSocket connection where a PMCE is
            //   in use, this bit indicates whether a message is compressed
            //   or not.
            if (hdr.rsv1 && decompressor.is_none()) || hdr.rsv2 || hdr.rsv3 {
                return Err(Error::Protocol(ProtocolError::NonZeroReservedBits));
            }

            let decompressor_with_size_limit = decompressor.map(|mut f| {
                let incomplete_len =
                    self.incomplete.as_ref().map(IncompleteMessage::len).unwrap_or(0);
                let message_max = self.config.max_message_size.unwrap_or(usize::MAX);

                move |bytes, is_final| {
                    check_max_size(incomplete_len, Some(message_max))?;
                    let decompress_limit = message_max - incomplete_len;

                    f(bytes, is_final, decompress_limit).map_err(|e| match e {
                        DecompressionError::SizeLimitReached => {
                            Error::Capacity(CapacityError::MessageTooLong {
                                size: message_max.saturating_add(1), // First byte over the limit.
                                max_size: message_max,
                            })
                        }
                        DecompressionError::Decompression(e) => {
                            Error::Protocol(ProtocolError::CompressionFailure(e))
                        }
                    })
                }
            });

            (hdr.rsv1, decompressor_with_size_limit)
        };

        match frame.header().opcode {
            OpCode::Control(ctl) => {
                drop(decompressor);
                match ctl {
                    // Per RFC 7692:
                    //
                    //   An endpoint MUST NOT set the "Per-Message
                    //   Compressed" bit of control frames and non-first
                    //   fragments of a data message.  An endpoint receiving
                    //   such a frame MUST _Fail the WebSocket Connection_.
                    _ if is_compressed => {
                        Err(Error::Protocol(ProtocolError::CompressedControlFrame))
                    }
                    OpCtl::Close => Ok(self.do_close(frame.into_close()?).map(Message::Close)),
                    OpCtl::Reserved(i) => {
                        Err(Error::Protocol(ProtocolError::UnknownControlFrameType(i)))
                    }
                    OpCtl::Ping => {
                        let data = frame.into_payload();
                        // No ping processing after we sent a close frame.
                        if self.state.is_active() {
                            self.set_additional(Frame::pong(data.clone()));
                        }
                        Ok(Some(Message::Ping(data)))
                    }
                    OpCtl::Pong => Ok(Some(Message::Pong(frame.into_payload()))),
                }
            }

            OpCode::Data(data) => {
                let fin = frame.header().is_final;
                let payload = frame.into_payload();

                match (data, self.incomplete.is_some()) {
                    (OpData::Continue, false) => {
                        return Err(ProtocolError::UnexpectedContinueFrame.into())
                    }
                    (OpData::Text | OpData::Binary, true) => {
                        return Err(ProtocolError::ExpectedFragment(data).into())
                    }
                    _ => {}
                }

                let decompressor = match data {
                    OpData::Continue => {
                        // Per RFC 7692:
                        //
                        //   An endpoint MUST NOT set the "Per-Message
                        //   Compressed" bit of control frames and non-first
                        //   fragments of a data message.  An endpoint receiving
                        //   such a frame MUST _Fail the WebSocket Connection_.
                        if is_compressed {
                            return Err(Error::Protocol(ProtocolError::CompressedContinueFrame));
                        }

                        let incomplete_compressed =
                            self.incomplete.as_ref().is_some_and(IncompleteMessage::compressed);
                        match (incomplete_compressed, &decompressor) {
                            (false, _) => None,
                            (true, Some(_)) => decompressor,
                            (true, None) => {
                                // This is a continuation frame that was
                                // received with compression disabled, but the
                                // initial frame of the message was received
                                // with compression *enabled* and RSV1 set.
                                //
                                // The only way to get here is to manually
                                // disable compression for a stream after it's
                                // been established, which is arguably operator
                                // error.  This is incorrect enough that it's
                                // not worth spending a lot of code on, but it's
                                // better to return an error here than crash.
                                log::debug!("compression was disabled between receiving frames");
                                return Err(Error::Protocol(
                                    ProtocolError::CompressedContinueFrame,
                                ));
                            }
                        }
                    }
                    OpData::Text | OpData::Binary => decompressor.filter(|_| is_compressed),
                    OpData::Reserved(_) => None,
                };
                let payload = decompressor
                    .map(|mut decompressor| decompressor(&payload, fin))
                    .transpose()?
                    .unwrap_or(payload);

                let payload = match (data, self.incomplete.as_mut()) {
                    (OpData::Continue, None) => Err(ProtocolError::UnexpectedContinueFrame),
                    (OpData::Continue, Some(incomplete)) => {
                        incomplete.extend(payload, self.config.max_message_size)?;
                        Ok(None)
                    }
                    (_, Some(_)) => Err(ProtocolError::ExpectedFragment(data)),
                    (OpData::Text, _) => Ok(Some((payload, MessageType::Text))),
                    (OpData::Binary, _) => Ok(Some((payload, MessageType::Binary))),
                    (OpData::Reserved(i), _) => Err(ProtocolError::UnknownDataFrameType(i)),
                }?;

                match (payload, fin) {
                    (None, true) => Ok(Some(self.incomplete.take().unwrap().complete()?)),
                    (None, false) => Ok(None),
                    (Some((payload, t)), true) => {
                        check_max_size(payload.len(), self.config.max_message_size)?;
                        match t {
                            MessageType::Text => Ok(Some(Message::Text(payload.try_into()?))),
                            MessageType::Binary => Ok(Some(Message::Binary(payload))),
                        }
                    }
                    (Some((payload, t)), false) => {
                        let mut incomplete = match is_compressed {
                            #[cfg(feature = "deflate")]
                            true => IncompleteMessage::new_compressed(t),
                            _ => IncompleteMessage::new(t),
                        };
                        incomplete.extend(payload, self.config.max_message_size)?;
                        self.incomplete = Some(incomplete);
                        Ok(None)
                    }
                }
            }
        } // match opcode
    }

    /// Received a close frame. Tells if we need to return a close frame to the user.
    #[allow(clippy::option_option)]
    fn do_close(&mut self, close: Option<CloseFrame>) -> Option<Option<CloseFrame>> {
        debug!(
            "received close frame: code={:?}",
            close.as_ref().map(|frame| u16::from(frame.code))
        );
        match self.state {
            WebSocketState::Active => {
                self.state = WebSocketState::ClosedByPeer;

                let close = close.map(|frame| {
                    if !frame.code.is_allowed() {
                        CloseFrame {
                            code: CloseCode::Protocol,
                            reason: Utf8Bytes::from_static("Protocol violation"),
                        }
                    } else {
                        frame
                    }
                });

                let reply = Frame::close(close.clone());
                debug!("queueing close reply");
                self.set_additional(reply);

                Some(close)
            }
            WebSocketState::ClosedByPeer | WebSocketState::CloseAcknowledged => {
                // It is already closed, just ignore.
                None
            }
            WebSocketState::ClosedByUs => {
                // We received a reply.
                self.state = WebSocketState::CloseAcknowledged;
                Some(close)
            }
            WebSocketState::Terminated => unreachable!(),
        }
    }

    /// Write a single frame into the write-buffer.
    fn buffer_frame<Stream>(&mut self, stream: &mut Stream, frame: Frame) -> Result<()>
    where
        Stream: Read + Write,
    {
        let frame = self.prepare_frame_for_send(frame);
        self.frame.buffer_frame(stream, frame).check_connection_reset(self.state)
    }

    fn prepare_frame_for_send(&self, mut frame: Frame) -> Frame {
        match self.role {
            Role::Server => {}
            Role::Client => {
                // 5.  If the data is being sent by the client, the frame(s) MUST be
                // masked as defined in Section 5.3. (RFC 6455)
                frame.set_random_mask();
            }
        }

        trace!(
            "Sending frame: opcode={}, final={}, payload_len={}",
            frame.header().opcode,
            frame.header().is_final,
            frame.payload().len()
        );
        frame
    }

    /// Replace `additional_send` if it is currently a `Pong` message.
    fn set_additional(&mut self, add: Frame) {
        let empty_or_pong = self
            .additional_send
            .as_ref()
            .is_none_or(|f| f.header().opcode == OpCode::Control(OpCtl::Pong));
        if empty_or_pong {
            self.additional_send.replace(add);
        }
    }
}

fn check_max_size(size: usize, max_size: Option<usize>) -> crate::Result<()> {
    if let Some(max_size) = max_size {
        if size > max_size {
            return Err(Error::Capacity(CapacityError::MessageTooLong { size, max_size }));
        }
    }
    Ok(())
}

/// The current connection state.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum WebSocketState {
    /// The connection is active.
    Active,
    /// We initiated a close handshake.
    ClosedByUs,
    /// The peer initiated a close handshake.
    ClosedByPeer,
    /// The peer replied to our close handshake.
    CloseAcknowledged,
    /// The connection does not exist anymore.
    Terminated,
}

impl WebSocketState {
    /// Tell if we're allowed to process normal messages.
    fn is_active(self) -> bool {
        matches!(self, WebSocketState::Active)
    }

    /// Tell if we should process incoming data. Note that if we send a close frame
    /// but the remote hasn't confirmed, they might have sent data before they receive our
    /// close frame, so we should still pass those to client code, hence ClosedByUs is valid.
    fn can_read(self) -> bool {
        matches!(self, WebSocketState::Active | WebSocketState::ClosedByUs)
    }

    /// Check if the state is active, return error if not.
    fn check_not_terminated(self) -> Result<()> {
        match self {
            WebSocketState::Terminated => Err(Error::AlreadyClosed),
            _ => Ok(()),
        }
    }
}

/// Translate "Connection reset by peer" into `ConnectionClosed` if appropriate.
trait CheckConnectionReset {
    fn check_connection_reset(self, state: WebSocketState) -> Self;
}

impl<T> CheckConnectionReset for Result<T> {
    fn check_connection_reset(self, state: WebSocketState) -> Self {
        match self {
            Err(Error::Io(io_error)) => Err({
                if !state.can_read() && io_error.kind() == io::ErrorKind::ConnectionReset {
                    Error::ConnectionClosed
                } else {
                    Error::Io(io_error)
                }
            }),
            x => x,
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[derive(Default)]
    struct Transport {
        incoming: Cursor<Vec<u8>>,
        written: Vec<u8>,
        flushed: Vec<u8>,
        block_write_once: bool,
        block_flush_once: bool,
    }

    impl Read for Transport {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.incoming.read(buf)
        }
    }

    impl Write for Transport {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if std::mem::take(&mut self.block_write_once) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.written.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            if std::mem::take(&mut self.block_flush_once) {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.flushed.append(&mut self.written);
            Ok(())
        }
    }

    #[test]
    fn automatic_close_survives_backpressure_and_reaches_the_transport() {
        // Generate the valid masked client Close through the actual codec.
        let mut client = WebSocket::from_raw_socket(Transport::default(), Role::Client, None);
        let close = CloseFrame {
            code: CloseCode::from(1014),
            reason: Utf8Bytes::from_static("gateway"),
        };
        client.close(Some(close.clone())).unwrap();
        let mut server = WebSocket::from_raw_socket(
            Transport {
                incoming: Cursor::new(client.get_ref().flushed.clone()),
                block_write_once: true,
                block_flush_once: true,
                ..Transport::default()
            },
            Role::Server,
            Some(WebSocketConfig::default().write_buffer_size(0).max_write_buffer_size(1)),
        );
        assert_eq!(server.read().unwrap(), Message::Close(Some(close.clone())));
        for _ in 0..2 {
            assert!(matches!(server.flush(), Err(Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock));
            assert!(server.get_ref().flushed.is_empty());
        }
        assert!(matches!(server.flush(), Err(Error::ConnectionClosed)));
        assert!(server.get_ref().written.is_empty());
        client.get_mut().incoming = Cursor::new(server.get_ref().flushed.clone());
        assert_eq!(client.read().unwrap(), Message::Close(Some(close)));
    }
}
