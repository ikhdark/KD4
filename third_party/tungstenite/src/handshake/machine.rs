//! WebSocket handshake machine.

use bytes::Buf;
use log::*;
use std::io::{self, Cursor, Read, Write};

use crate::{
    error::{Error, ProtocolError, Result},
    util::NonBlockingResult,
    ReadBuffer,
};

/// A generic handshake state machine.
#[derive(Debug)]
pub struct HandshakeMachine<Stream> {
    stream: Stream,
    state: HandshakeState,
}

impl<Stream> HandshakeMachine<Stream> {
    /// Start reading data from the peer.
    pub fn start_read(stream: Stream) -> Self {
        Self { stream, state: HandshakeState::Reading(ReadBuffer::new(), None) }
    }
    /// Use bounded incremental HTTP header framing for the built-in handshakes.
    pub(crate) fn start_read_http(stream: Stream) -> Self {
        Self { stream, state: HandshakeState::Reading(ReadBuffer::new(), Some(HttpHead::new())) }
    }
    /// Start writing data to the peer.
    pub fn start_write<D: Into<Vec<u8>>>(stream: Stream, data: D) -> Self {
        let data = data.into();
        let state = if data.is_empty() {
            HandshakeState::Flushing
        } else {
            HandshakeState::Writing(Cursor::new(data))
        };
        Self { stream, state }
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

impl<Stream: Read + Write> HandshakeMachine<Stream> {
    /// Perform a single handshake round.
    pub fn single_round<Obj: TryParse>(mut self) -> Result<RoundResult<Obj, Stream>> {
        trace!("Doing handshake round.");
        match self.state {
            HandshakeState::Reading(mut buf, mut http) => {
                let read = retry_interrupted(|| buf.read_from(&mut self.stream)).no_block()?;
                match read {
                    Some(0) => Err(Error::Protocol(ProtocolError::HandshakeIncomplete)),
                    Some(_) => {
                        loop {
                            let bytes = buf.chunk();
                            let limit =
                                http.as_ref().map_or(MAX_HEADER_BYTES, |head| head.remaining);
                            let input = &bytes[..bytes.len().min(limit)];
                            let parsed = match http.as_mut() {
                                Some(head) => head.parse::<Obj>(input)?,
                                None => Obj::try_parse(input)?,
                            };
                            if let Some((size, obj)) = parsed {
                                buf.advance(size);
                                if let Some(head) = http.as_mut() {
                                    if obj.is_interim_http_response() {
                                        *head = HttpHead::with_remaining(limit - size);
                                        // An informational response has no body. Parse any
                                        // buffered next head before attempting another read.
                                        continue;
                                    }
                                }
                                return Ok(RoundResult::StageFinished(StageResult::DoneReading {
                                    result: obj,
                                    stream: self.stream,
                                    tail: buf.into_vec(),
                                }));
                            }
                            if bytes.len() >= limit {
                                return Err(Error::AttackAttempt);
                            }
                            return Ok(RoundResult::Incomplete(HandshakeMachine {
                                state: HandshakeState::Reading(buf, http),
                                ..self
                            }));
                        }
                    }
                    None => Ok(RoundResult::WouldBlock(HandshakeMachine {
                        state: HandshakeState::Reading(buf, http),
                        ..self
                    })),
                }
            }
            HandshakeState::Writing(mut buf) => {
                if let Some(size) =
                    retry_interrupted(|| self.stream.write(buf.chunk())).no_block()?
                {
                    if size == 0 {
                        return Err(io::Error::from(io::ErrorKind::WriteZero).into());
                    }
                    buf.advance(size);
                    Ok(if buf.has_remaining() {
                        RoundResult::Incomplete(HandshakeMachine {
                            state: HandshakeState::Writing(buf),
                            ..self
                        })
                    } else {
                        RoundResult::Incomplete(HandshakeMachine {
                            state: HandshakeState::Flushing,
                            ..self
                        })
                    })
                } else {
                    Ok(RoundResult::WouldBlock(HandshakeMachine {
                        state: HandshakeState::Writing(buf),
                        ..self
                    }))
                }
            }
            HandshakeState::Flushing => {
                Ok(match retry_interrupted(|| self.stream.flush()).no_block()? {
                    Some(()) => RoundResult::StageFinished(StageResult::DoneWriting(self.stream)),
                    None => RoundResult::WouldBlock(HandshakeMachine {
                        state: HandshakeState::Flushing,
                        ..self
                    }),
                })
            }
        }
    }
}

/// The result of the round.
#[derive(Debug)]
pub enum RoundResult<Obj, Stream> {
    /// Round not done, I/O would block.
    WouldBlock(HandshakeMachine<Stream>),
    /// Round done, state unchanged.
    Incomplete(HandshakeMachine<Stream>),
    /// Stage complete.
    StageFinished(StageResult<Obj, Stream>),
}

/// The result of the stage.
#[derive(Debug)]
pub enum StageResult<Obj, Stream> {
    /// Reading round finished.
    #[allow(missing_docs)]
    DoneReading { result: Obj, stream: Stream, tail: Vec<u8> },
    /// Writing round finished.
    DoneWriting(Stream),
}

/// The parseable object.
pub trait TryParse: Sized {
    /// Return Ok(None) if incomplete, Err on syntax error.
    fn try_parse(data: &[u8]) -> Result<Option<(usize, Self)>>;

    #[doc(hidden)]
    fn is_interim_http_response(&self) -> bool {
        false
    }
}

/// The handshake state.
enum HandshakeState {
    /// Reading data from the peer.
    Reading(ReadBuffer, Option<HttpHead>),
    /// Sending data to the peer.
    Writing(Cursor<Vec<u8>>),
    /// Flushing data to ensure that all intermediately buffered contents reach their destination.
    Flushing,
}

impl std::fmt::Debug for HandshakeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Neither buffered HTTP headers nor the request cursor are safe to log.
        match self {
            Self::Reading(buf, _) => f.debug_tuple("Reading").field(&buf.remaining()).finish(),
            Self::Writing(buf) => f.debug_tuple("Writing").field(&buf.remaining()).finish(),
            Self::Flushing => f.write_str("Flushing"),
        }
    }
}

const MAX_HEADER_BYTES: usize = 65536;

fn retry_interrupted<T>(mut io: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match io() {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Scan each byte at most once looking for the end of the HTTP head, then
/// hand that prefix to httparse. Geometric prefix checks still detect malformed
/// input before the head is complete without quadratic parser work on short reads.
#[derive(Debug)]
struct HttpHead {
    remaining: usize,
    scanned: usize,
    line_start: usize,
    saw_start_line: bool,
    next_parse: usize,
}

impl HttpHead {
    fn new() -> Self {
        Self::with_remaining(MAX_HEADER_BYTES)
    }

    fn with_remaining(remaining: usize) -> Self {
        Self { remaining, scanned: 0, line_start: 0, saw_start_line: false, next_parse: 1 }
    }

    fn parse<Obj: TryParse>(&mut self, bytes: &[u8]) -> Result<Option<(usize, Obj)>> {
        for i in self.scanned..bytes.len() {
            if bytes[i] != b'\n' {
                continue;
            }

            // httparse permits CRLF or LF, and skips leading empty lines.
            let line = &bytes[self.line_start..i];
            self.line_start = i + 1;
            if line.is_empty() || line == b"\r" {
                if self.saw_start_line {
                    return Obj::try_parse(&bytes[..=i]);
                }
            } else {
                self.saw_start_line = true;
            }
        }
        self.scanned = bytes.len();

        if bytes.len() >= self.next_parse {
            self.next_parse = bytes.len() * 2;
            Obj::try_parse(bytes)
        } else {
            Ok(None)
        }
    }
}
