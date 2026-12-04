// KD4: production-only 4fffad30 vendor; test/doc examples omitted, handshake log redacted.
//! WebSocket handshake control.

pub mod client;
pub mod headers;
pub mod machine;
pub mod server;

use std::{
    error::Error as ErrorTrait,
    fmt,
    io::{Read, Write},
};

use http::Version;
use sha1::{Digest, Sha1};

use self::machine::{HandshakeMachine, RoundResult, StageResult, TryParse};
use crate::error::{Error, ProtocolError};

/// A WebSocket handshake.
#[derive(Debug)]
pub struct MidHandshake<Role: HandshakeRole> {
    role: Role,
    machine: HandshakeMachine<Role::InternalStream>,
}

impl<Role: HandshakeRole> MidHandshake<Role> {
    /// Allow access to machine
    pub fn get_ref(&self) -> &HandshakeMachine<Role::InternalStream> {
        &self.machine
    }

    /// Allow mutable access to machine
    pub fn get_mut(&mut self) -> &mut HandshakeMachine<Role::InternalStream> {
        &mut self.machine
    }

    /// Restarts the handshake process.
    pub fn handshake(mut self) -> Result<Role::FinalResult, HandshakeError<Role>> {
        let mut mach = self.machine;
        loop {
            mach = match mach.single_round()? {
                RoundResult::WouldBlock(m) => {
                    return Err(HandshakeError::Interrupted(MidHandshake { machine: m, ..self }))
                }
                RoundResult::Incomplete(m) => m,
                RoundResult::StageFinished(s) => match self.role.stage_finished(s)? {
                    ProcessingResult::Continue(m) => m,
                    ProcessingResult::Done(result) => return Ok(result),
                },
            }
        }
    }
}

/// A handshake result.
pub enum HandshakeError<Role: HandshakeRole> {
    /// Handshake was interrupted (would block).
    Interrupted(MidHandshake<Role>),
    /// Handshake failed.
    Failure(Error),
}

impl<Role: HandshakeRole> fmt::Debug for HandshakeError<Role> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            HandshakeError::Interrupted(_) => write!(f, "HandshakeError::Interrupted(...)"),
            HandshakeError::Failure(ref e) => write!(f, "HandshakeError::Failure({e:?})"),
        }
    }
}

impl<Role: HandshakeRole> fmt::Display for HandshakeError<Role> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            HandshakeError::Interrupted(_) => write!(f, "Interrupted handshake (WouldBlock)"),
            HandshakeError::Failure(ref e) => write!(f, "{e}"),
        }
    }
}

impl<Role: HandshakeRole> ErrorTrait for HandshakeError<Role> {}

impl<Role: HandshakeRole> From<Error> for HandshakeError<Role> {
    fn from(err: Error) -> Self {
        HandshakeError::Failure(err)
    }
}

/// Handshake role.
pub trait HandshakeRole {
    #[doc(hidden)]
    type IncomingData: TryParse;
    #[doc(hidden)]
    type InternalStream: Read + Write;
    #[doc(hidden)]
    type FinalResult;
    #[doc(hidden)]
    fn stage_finished(
        &mut self,
        finish: StageResult<Self::IncomingData, Self::InternalStream>,
    ) -> Result<ProcessingResult<Self::InternalStream, Self::FinalResult>, Error>;
}

/// Stage processing result.
#[doc(hidden)]
#[derive(Debug)]
pub enum ProcessingResult<Stream, FinalResult> {
    Continue(HandshakeMachine<Stream>),
    Done(FinalResult),
}

/// Derive the `Sec-WebSocket-Accept` response header from a `Sec-WebSocket-Key` request header.
///
/// This function can be used to perform a handshake before passing a raw TCP stream to
/// [`WebSocket::from_raw_socket`][crate::protocol::WebSocket::from_raw_socket].
pub fn derive_accept_key(request_key: &[u8]) -> String {
    // ... field is constructed by concatenating /key/ ...
    // ... with the string "258EAFA5-E914-47DA-95CA-C5AB0DC85B11" (RFC 6455)
    const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut sha1 = Sha1::default();
    sha1.update(request_key);
    sha1.update(WS_GUID);
    data_encoding::BASE64.encode(&sha1.finalize())
}

fn version_as_str(ver: Version) -> crate::Result<&'static str> {
    match ver {
        ver if ver == Version::HTTP_09 => Ok("HTTP/0.9"),
        ver if ver == Version::HTTP_10 => Ok("HTTP/1.0"),
        ver if ver == Version::HTTP_11 => Ok("HTTP/1.1"),
        _ => Err(Error::Protocol(ProtocolError::WrongHttpVersion)),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{TcpListener, TcpStream},
        time::Duration,
    };

    use crate::{
        accept_hdr_with_config,
        client::{client_with_config, IntoClientRequest},
        handshake::server::{Request, Response},
        http::header,
        protocol::{Message, WebSocketConfig},
    };

    fn deadlines(stream: &TcpStream) {
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    }

    fn round_trip(config: WebSocketConfig, compression_expected: bool) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                deadlines(&stream);
                let mut server = accept_hdr_with_config(
                    stream,
                    |request: &Request, mut response: Response| {
                        assert_eq!(
                            request.headers().get_all(header::SEC_WEBSOCKET_PROTOCOL).iter().count(),
                            2
                        );
                        response.headers_mut().insert(
                            header::SEC_WEBSOCKET_PROTOCOL,
                            "second".parse().unwrap(),
                        );
                        Ok(response)
                    },
                    Some(config),
                ).unwrap();
                for _ in 0..2 {
                    let message = server.read().unwrap();
                    server.send(message).unwrap();
                }
            });

            // Connect before building the request so the server cannot be
            // left waiting in accept if a local assertion fails.
            let stream = TcpStream::connect(addr).unwrap();
            deadlines(&stream);
            let mut request = format!("ws://{addr}/test").into_client_request().unwrap();
            request.headers_mut().insert(header::CONNECTION, "keep-alive, Upgrade".parse().unwrap());
            request.headers_mut().append(header::SEC_WEBSOCKET_PROTOCOL, "first".parse().unwrap());
            request.headers_mut().append(header::SEC_WEBSOCKET_PROTOCOL, "second".parse().unwrap());

            if compression_expected {
                request.headers_mut().insert(
                    header::SEC_WEBSOCKET_EXTENSIONS,
                    "permessage-deflate, permessage-deflate; server_no_context_takeover"
                        .parse()
                        .unwrap(),
                );
            }
            let (mut client, response) = client_with_config(request, stream, Some(config)).unwrap();
            assert_eq!(response.headers()[header::SEC_WEBSOCKET_PROTOCOL], "second");
            if compression_expected {
                assert_eq!(
                    response.headers()[header::SEC_WEBSOCKET_EXTENSIONS],
                    "permessage-deflate",
                );
            } else {
                assert!(!response.headers().contains_key(header::SEC_WEBSOCKET_EXTENSIONS));
            }

            let message = Message::text("hello tungstenite ".repeat(1500));
            for _ in 0..2 {
                client.send(message.clone()).unwrap();
                assert_eq!(client.read().unwrap(), message);
            }
        });
    }

    #[test]
    fn multi_value_subprotocol_survives_the_native_handshake() {
        round_trip(WebSocketConfig::default(), false);
    }

    #[cfg(feature = "deflate")]
    #[test]
    fn negotiated_compression_preserves_messages_and_takeover() {
        let mut config = WebSocketConfig::default();
        config.extensions.permessage_deflate =
            Some(crate::extensions::compression::deflate::DeflateConfig::new());
        round_trip(config, true);
    }
}
