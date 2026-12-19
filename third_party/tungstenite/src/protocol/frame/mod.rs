// KD4: production-only vendor; upstream revision in Cargo.toml. Handshake logging redacted.
//! Utilities to work with raw WebSocket frames.

pub mod coding;

#[allow(clippy::module_inception)]
mod frame;
mod mask;
mod utf8;

pub use self::{
    frame::{CloseFrame, Fragment, Frame, FrameHeader},
    utf8::Utf8Bytes,
};

use crate::{
    error::{CapacityError, Error, ProtocolError, Result},
    protocol::frame::mask::apply_mask,
    protocol::Role,
    Message,
};
use bytes::{Buf, BytesMut};
use log::*;
use std::io::{self, Cursor, Error as IoError, ErrorKind as IoErrorKind, Read, Write};

/// Read buffer size used for `FrameSocket`.
const READ_BUF_LEN: usize = 128 * 1024;

/// A reader and writer for WebSocket frames.
#[derive(Debug)]
pub struct FrameSocket<Stream> {
    /// The underlying network stream.
    stream: Stream,
    /// Codec for reading/writing frames.
    codec: FrameCodec,
}

impl<Stream> FrameSocket<Stream> {
    /// Create a new frame socket.
    pub fn new(stream: Stream) -> Self {
        FrameSocket { stream, codec: FrameCodec::new(READ_BUF_LEN) }
    }

    /// Create a new frame socket from partially read data.
    pub fn from_partially_read(stream: Stream, part: Vec<u8>) -> Self {
        FrameSocket { stream, codec: FrameCodec::from_partially_read(part, READ_BUF_LEN) }
    }

    /// Extract the stream and unread input, including any partially read frame.
    ///
    /// Call [`flush`](Self::flush) beforehand to avoid discarding buffered output.
    pub fn into_inner(mut self) -> (Stream, BytesMut) {
        self.codec.in_buffer.truncate(self.codec.received_len);
        (self.stream, self.codec.in_buffer)
    }

    /// Returns a shared reference to the inner stream.
    pub fn get_ref(&self) -> &Stream {
        &self.stream
    }

    /// Returns a mutable reference to the inner stream.
    pub fn get_mut(&mut self) -> &mut Stream {
        &mut self.stream
    }
}

impl<Stream> FrameSocket<Stream>
where
    Stream: Read,
{
    /// Read a frame from the stream. Returns `None` only at a frame boundary.
    /// A masked frame retains its mask in the header, with its payload decoded.
    pub fn read(&mut self, max_size: Option<usize>) -> Result<Option<Frame>> {
        self.codec.read_frame(&mut self.stream, max_size, None, true)
    }
}

impl<Stream> FrameSocket<Stream>
where
    Stream: Write,
{
    /// Writes and immediately flushes a frame.
    /// Equivalent to calling [`write`](Self::write) then [`flush`](Self::flush).
    pub fn send(&mut self, frame: Frame) -> Result<()> {
        self.write(frame)?;
        self.flush()
    }

    /// Write a frame to stream.
    ///
    /// A subsequent call should be made to [`flush`](Self::flush) to flush writes.
    ///
    /// This function guarantees that the frame is queued unless [`Error::WriteBufferFull`]
    /// is returned.
    /// In order to handle WouldBlock or Incomplete, call [`flush`](Self::flush) afterwards.
    pub fn write(&mut self, frame: Frame) -> Result<()> {
        self.codec.buffer_frame(&mut self.stream, frame)
    }

    /// Flush writes.
    pub fn flush(&mut self) -> Result<()> {
        self.codec.write_out_buffer(&mut self.stream)?;
        Ok(retry_interrupted(|| self.stream.flush())?)
    }
}

pub(super) fn retry_interrupted<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match operation() {
            Err(error) if error.kind() == IoErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

/// A codec for WebSocket frames.
pub(super) struct FrameCodec {
    /// Prefix of received bytes followed by reusable initialized receive space.
    in_buffer: BytesMut,
    received_len: usize,
    in_buf_max_read: usize,
    /// Buffer to send packets to the network.
    out_buffer: BytesMut,
    /// Capacity limit for `out_buffer`.
    max_out_buffer_len: usize,
    /// Buffer target length to reach before writing to the stream
    /// on calls to `buffer_frame`.
    ///
    /// Setting this to non-zero will buffer small writes from hitting
    /// the stream.
    out_buffer_write_len: usize,
    /// Header, its encoded length, and its payload length, if already parsed.
    /// Keep the header bytes in `in_buffer` until the full frame can be consumed.
    header: Option<(FrameHeader, usize, u64)>,
}

impl std::fmt::Debug for FrameCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameCodec")
            .field("received_len", &self.received_len)
            .field("buffered_write_len", &self.out_buffer.len())
            .finish_non_exhaustive()
    }
}

impl FrameCodec {
    /// Create a new frame codec.
    pub(super) fn new(in_buf_len: usize) -> Self {
        let in_buf_max_read = in_buf_len.max(FrameHeader::MAX_SIZE);
        Self {
            in_buffer: BytesMut::zeroed(in_buf_max_read),
            received_len: 0,
            in_buf_max_read,
            out_buffer: <_>::default(),
            max_out_buffer_len: usize::MAX,
            out_buffer_write_len: 0,
            header: None,
        }
    }

    /// Create a new frame codec from partially read data.
    pub(super) fn from_partially_read(part: Vec<u8>, min_in_buf_len: usize) -> Self {
        let received_len = part.len();
        let in_buf_max_read = min_in_buf_len.max(FrameHeader::MAX_SIZE);
        let mut in_buffer = BytesMut::from_iter(part);
        if received_len < in_buf_max_read {
            in_buffer.resize(in_buf_max_read, 0);
        }
        Self {
            in_buffer,
            received_len,
            in_buf_max_read,
            out_buffer: BytesMut::new(),
            max_out_buffer_len: usize::MAX,
            out_buffer_write_len: 0,
            header: None,
        }
    }

    /// Change the maximum size of the next read without discarding pending input.
    pub(super) fn set_in_buffer_read_len(&mut self, len: usize) {
        self.in_buf_max_read = len.max(FrameHeader::MAX_SIZE);
    }

    /// Sets a maximum size for the out buffer.
    pub(super) fn set_max_out_buffer_len(&mut self, max: usize) {
        self.max_out_buffer_len = max;
    }

    /// Sets [`Self::buffer_frame`] buffer target length to reach before
    /// writing to the stream.
    pub(super) fn set_out_buffer_write_len(&mut self, len: usize) {
        self.out_buffer_write_len = len;
    }

    /// Read a frame from the provided stream.
    pub(super) fn read_frame(
        &mut self,
        stream: &mut impl Read,
        max_size: Option<usize>,
        role: Option<Role>,
        accept_unmasked: bool,
    ) -> Result<Option<Frame>> {
        // Leave room for the retained header, and respect Vec/Bytes allocation limits.
        let max_size =
            max_size.unwrap_or(usize::MAX).min(isize::MAX as usize - FrameHeader::MAX_SIZE);

        loop {
            if self.header.is_none() {
                let mut cursor = Cursor::new(&self.in_buffer[..self.received_len]);
                self.header = FrameHeader::parse(&mut cursor)?
                    .map(|(header, len)| (header, cursor.position() as usize, len));
            }

            if let Some((header, header_len, len)) = &self.header {
                let len = usize::try_from(*len).unwrap_or(usize::MAX);
                if len > max_size {
                    return Err(CapacityError::MessageTooLong { size: len, max_size }.into());
                }

                match role {
                    Some(Role::Server) if header.mask.is_none() && !accept_unmasked => {
                        return Err(ProtocolError::UnmaskedFrameFromClient.into());
                    }
                    Some(Role::Client) if header.mask.is_some() => {
                        return Err(ProtocolError::MaskedFrameFromServer.into());
                    }
                    _ => {}
                }

                if role.is_some() && matches!(header.opcode, coding::OpCode::Control(_)) {
                    if !header.is_final {
                        return Err(ProtocolError::FragmentedControlFrame.into());
                    }
                    if len > 125 {
                        return Err(ProtocolError::ControlFrameTooBig.into());
                    }
                }

                let frame_len = *header_len + len;
                if self.received_len >= frame_len {
                    let (mut header, header_len, _) = self.header.take().expect("parsed header");
                    let mut frame_bytes = self.in_buffer.split_to(frame_len);
                    self.received_len -= frame_len;
                    frame_bytes.advance(header_len);
                    if let Some(mask) = header.mask {
                        apply_mask(&mut frame_bytes, mask);
                        if role == Some(Role::Server) {
                            header.mask = None;
                        }
                    }
                    trace!(
                        "received frame: opcode={}, final={}, payload_len={}",
                        header.opcode,
                        header.is_final,
                        frame_bytes.len()
                    );
                    return Ok(Some(Frame::from_payload(header, frame_bytes.freeze())));
                }
            }

            if self.read_in(stream)? == 0 {
                return if self.received_len == 0 {
                    Ok(None)
                } else {
                    Err(ProtocolError::ResetWithoutClosingHandshake.into())
                };
            }
        }
    }

    fn read_in(&mut self, stream: &mut impl Read) -> io::Result<usize> {
        let start = self.received_len;
        // Read progressively rather than allocating the advertised payload length.
        // Retain initialized spare bytes so short or blocked reads never re-zero them.
        if start == self.in_buffer.len() {
            let end = start.saturating_add(self.in_buf_max_read).min(isize::MAX as usize);
            if end == start {
                return Err(IoError::new(
                    IoErrorKind::InvalidData,
                    "frame exceeds platform capacity",
                ));
            }
            self.in_buffer.resize(end, 0);
        }
        let end = self.in_buffer.len().min(start.saturating_add(self.in_buf_max_read));
        let size = retry_interrupted(|| stream.read(&mut self.in_buffer[start..end]))?;
        if size > end - start {
            return Err(IoError::new(
                IoErrorKind::InvalidData,
                "reader returned an invalid byte count",
            ));
        }
        self.received_len += size;
        Ok(size)
    }

    /// Writes a frame into the `out_buffer`.
    /// If the out buffer size is over the `out_buffer_write_len` will also write
    /// the out buffer into the provided `stream`.
    ///
    /// To ensure buffered frames are written call [`Self::write_out_buffer`].
    ///
    /// May write to the stream, will **not** flush.
    pub(super) fn buffer_frame<Stream>(&mut self, stream: &mut Stream, frame: Frame) -> Result<()>
    where
        Stream: Write,
    {
        if frame.len() > self.max_out_buffer_len.saturating_sub(self.out_buffer.len()) {
            return Err(Error::WriteBufferFull(Message::Frame(frame).into()));
        }

        self.queue_frame(frame);

        if self.out_buffer.len() > self.out_buffer_write_len {
            self.write_out_buffer(stream)
        } else {
            Ok(())
        }
    }

    /// Allow one validated Pong past the application limit, never a second
    /// overflow while the first is still holding the buffer above the limit.
    pub(super) fn queue_overflow_pong(&mut self, pong: Frame) -> Result<()> {
        if self.out_buffer.len() > self.max_out_buffer_len {
            // A retry must retain the manual Pong allowance even for tiny limits.
            return Err(Error::WriteBufferFull(Message::Pong(pong.into_payload()).into()));
        }
        self.queue_frame(pong);
        Ok(())
    }

    pub(super) fn queue_frame(&mut self, frame: Frame) {
        trace!(
            "writing frame: opcode={}, final={}, payload_len={}",
            frame.header().opcode,
            frame.header().is_final,
            frame.payload().len()
        );

        self.out_buffer.reserve(frame.len());
        frame.format_into_buf(&mut self.out_buffer);
    }

    /// Writes the out_buffer to the provided stream.
    ///
    /// Does **not** flush.
    pub(super) fn write_out_buffer<Stream>(&mut self, stream: &mut Stream) -> Result<()>
    where
        Stream: Write,
    {
        while !self.out_buffer.is_empty() {
            let len = retry_interrupted(|| stream.write(&self.out_buffer))?;
            if len > self.out_buffer.len() {
                return Err(IoError::new(
                    IoErrorKind::InvalidData,
                    "writer returned an invalid byte count",
                )
                .into());
            }
            if len == 0 {
                // This is the same as "Connection reset by peer"
                return Err(IoError::new(
                    IoErrorKind::ConnectionReset,
                    "Connection reset while sending",
                )
                .into());
            }
            // `advance` also gives up the written capacity, which a later `reserve` must
            // reclaim. A full write clears instead, so the next frame starts at the same place.
            if len == self.out_buffer.len() {
                self.out_buffer.clear();
            } else {
                self.out_buffer.advance(len);
            }
        }

        Ok(())
    }
}

