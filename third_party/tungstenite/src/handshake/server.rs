// KD4: production-only 4fffad30 vendor; test/doc examples omitted, handshake log redacted.
//! Server handshake machine.

use std::{
    io::{self, Read, Write},
    marker::PhantomData,
    result::Result as StdResult,
};

use headers::HeaderMapExt;
use http::{
    header, response::Builder, HeaderMap, Request as HttpRequest, Response as HttpResponse,
    StatusCode,
};
use httparse::Status;
use log::*;

use super::{
    derive_accept_key,
    headers::{
        contains_list_item, invalid_header, singleton, trim_ows, validate_host, websocket_key,
        FromHttparse, MAX_HEADERS,
    },
    machine::{HandshakeMachine, StageResult, TryParse},
    HandshakeRole, MidHandshake, ProcessingResult,
};
use crate::{
    error::{Error, ProtocolError, Result},
    extensions::{headers::SecWebsocketExtensions, Extensions},
    handshake::version_as_str,
    protocol::{Role, WebSocket, WebSocketConfig},
};

/// Server request type.
pub type Request = HttpRequest<()>;

/// Server response type.
pub type Response = HttpResponse<()>;

/// Server error response type.
pub type ErrorResponse = HttpResponse<Option<String>>;

fn create_parts<T>(request: &HttpRequest<T>) -> Result<Builder> {
    if request.method() != http::Method::GET {
        return Err(Error::Protocol(ProtocolError::WrongHttpMethod));
    }

    if request.version() < http::Version::HTTP_11 {
        return Err(Error::Protocol(ProtocolError::WrongHttpVersion));
    }

    let headers = request.headers();
    validate_host(headers)?;
    if !contains_list_item(headers, header::CONNECTION, "upgrade") {
        return Err(Error::Protocol(ProtocolError::MissingConnectionUpgradeHeader));
    }
    if !contains_list_item(headers, header::UPGRADE, "websocket") {
        return Err(Error::Protocol(ProtocolError::MissingUpgradeWebSocketHeader));
    }
    if !singleton(headers, header::SEC_WEBSOCKET_VERSION)?
        .is_some_and(|value| trim_ows(value.as_bytes()) == b"13")
    {
        return Err(Error::Protocol(ProtocolError::MissingSecWebSocketVersionHeader));
    }
    let key = websocket_key(headers)?.ok_or(ProtocolError::MissingSecWebSocketKey)?;

    let builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .version(request.version())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Accept", derive_accept_key(key.as_bytes()));

    Ok(builder)
}

/// Create a response for the request.
pub fn create_response(request: &Request) -> Result<Response> {
    Ok(create_parts(request)?.body(())?)
}

/// Create a response for the request with a custom body.
pub fn create_response_with_body<T1, T2>(
    request: &HttpRequest<T1>,
    generate_body: impl FnOnce() -> T2,
) -> Result<HttpResponse<T2>> {
    Ok(create_parts(request)?.body(generate_body())?)
}

/// Write `response` to the stream `w`.
pub fn write_response<T>(mut w: impl io::Write, response: &HttpResponse<T>) -> Result<()> {
    writeln!(
        w,
        "{version} {status}\r",
        version = version_as_str(response.version())?,
        status = response.status()
    )?;

    for (k, v) in response.headers() {
        write!(w, "{k}: ")?;
        w.write_all(v.as_bytes())?;
        w.write_all(b"\r\n")?;
    }

    writeln!(w, "\r")?;

    Ok(())
}

impl TryParse for Request {
    fn try_parse(buf: &[u8]) -> Result<Option<(usize, Self)>> {
        let mut hbuffer = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut req = httparse::Request::new(&mut hbuffer);
        Ok(match req.parse(buf)? {
            Status::Partial => None,
            Status::Complete(size) => Some((size, Request::from_httparse(req)?)),
        })
    }
}

impl<'h, 'b: 'h> FromHttparse<httparse::Request<'h, 'b>> for Request {
    fn from_httparse(raw: httparse::Request<'h, 'b>) -> Result<Self> {
        let headers = HeaderMap::from_httparse(raw.headers)?;

        let mut request = Request::new(());
        *request.method_mut() =
            http::Method::from_bytes(raw.method.expect("Bug: no method in header").as_bytes())
                .map_err(|_| ProtocolError::WrongHttpMethod)?;
        *request.headers_mut() = headers;
        *request.uri_mut() = raw.path.expect("Bug: no path in header").parse()?;
        *request.version_mut() = match raw.version {
            Some(1) => http::Version::HTTP_11,
            _ => http::Version::HTTP_10,
        };

        Ok(request)
    }
}

/// The callback trait.
///
/// The callback is called when the server receives an incoming WebSocket
/// handshake request from the client. Specifying a callback allows you to analyze incoming headers
/// and add additional headers to the response that server sends to the client and/or reject the
/// connection based on the incoming headers. The callback may remove the negotiated
/// extension header to decline extensions, but it may not substitute a different agreement.
pub trait Callback: Sized {
    /// Called whenever the server read the request from the client and is ready to reply to it.
    /// May return additional reply headers.
    /// Returning an error resulting in rejecting the incoming connection.
    fn on_request(
        self,
        request: &Request,
        response: Response,
    ) -> StdResult<Response, ErrorResponse>;
}

impl<F> Callback for F
where
    F: FnOnce(&Request, Response) -> StdResult<Response, ErrorResponse>,
{
    fn on_request(
        self,
        request: &Request,
        response: Response,
    ) -> StdResult<Response, ErrorResponse> {
        self(request, response)
    }
}

/// Stub for callback that does nothing.
#[derive(Clone, Copy, Debug)]
pub struct NoCallback;

impl Callback for NoCallback {
    fn on_request(
        self,
        _request: &Request,
        response: Response,
    ) -> StdResult<Response, ErrorResponse> {
        Ok(response)
    }
}

/// Server handshake role.
#[allow(missing_copy_implementations)]
#[derive(Debug)]
pub struct ServerHandshake<S, C> {
    /// Callback which is called whenever the server read the request from the client and is ready
    /// to reply to it. The callback returns an optional headers which will be added to the reply
    /// which the server sends to the user.
    callback: Option<C>,
    /// WebSocket configuration.
    config: Option<WebSocketConfig>,
    /// Returned after the rejection response reaches the transport.
    rejection: Option<Error>,
    // Negotiated extension context for server.
    extensions: Extensions,
    /// Internal stream type.
    _marker: PhantomData<S>,
}

impl<S: Read + Write, C: Callback> ServerHandshake<S, C> {
    /// Start server handshake. `callback` specifies a custom callback which the user can pass to
    /// the handshake, this callback will be called when the a websocket client connects to the
    /// server, you can specify the callback if you want to add additional header to the client
    /// upon join based on the incoming headers.
    pub fn start(stream: S, callback: C, config: Option<WebSocketConfig>) -> MidHandshake<Self> {
        trace!("Server handshake initiated.");
        MidHandshake {
            machine: HandshakeMachine::start_read_http(stream),
            role: ServerHandshake {
                callback: Some(callback),
                config,
                rejection: None,
                extensions: Extensions::default(),
                _marker: PhantomData,
            },
        }
    }

    fn reject(&mut self, stream: S, error: Error) -> Result<ProcessingResult<S, WebSocket<S>>> {
        let mut response = http::Response::builder().header(header::CONTENT_LENGTH, "0");
        response =
            if matches!(error, Error::Protocol(ProtocolError::MissingSecWebSocketVersionHeader)) {
                response
                    .status(StatusCode::UPGRADE_REQUIRED)
                    .header(header::SEC_WEBSOCKET_VERSION, "13")
            } else {
                response.status(StatusCode::BAD_REQUEST)
            };
        let response: ErrorResponse = response.body(None)?;
        let mut output = Vec::new();
        write_response(&mut output, &response)?;
        self.rejection = Some(error);
        Ok(ProcessingResult::Continue(HandshakeMachine::start_write(stream, output)))
    }
}

fn extension_header(headers: &HeaderMap) -> Result<Option<SecWebsocketExtensions>> {
    headers.typed_try_get().map_err(|_| invalid_header(header::SEC_WEBSOCKET_EXTENSIONS).into())
}

impl<S: Read + Write, C: Callback> HandshakeRole for ServerHandshake<S, C> {
    type IncomingData = Request;
    type InternalStream = S;
    type FinalResult = WebSocket<S>;

    fn stage_finished(
        &mut self,
        finish: StageResult<Self::IncomingData, Self::InternalStream>,
    ) -> Result<ProcessingResult<Self::InternalStream, Self::FinalResult>> {
        Ok(match finish {
            StageResult::DoneReading { stream, result, tail } => {
                if !tail.is_empty() {
                    return self.reject(stream, ProtocolError::JunkAfterRequest.into());
                }

                let mut response = match create_response(&result) {
                    Ok(response) => response,
                    Err(error) => return self.reject(stream, error),
                };
                let offers = match extension_header(result.headers()) {
                    Ok(offers) => offers,
                    Err(error) => return self.reject(stream, error),
                };
                let negotiated = offers.and_then(|offers| {
                    let (extensions, agreed) =
                        self.config.unwrap_or_default().extensions.accept_offers(&offers);
                    self.extensions = extensions;
                    agreed
                });
                if let Some(agreed) = &negotiated {
                    response.headers_mut().typed_insert(agreed.clone());
                }

                let callback_result = if let Some(callback) = self.callback.take() {
                    callback.on_request(&result, response)
                } else {
                    Ok(response)
                };

                match callback_result {
                    Ok(response) => {
                        match extension_header(response.headers()) {
                            Ok(None) => self.extensions = Extensions::default(),
                            Ok(Some(header))
                                if negotiated
                                    .as_ref()
                                    .is_some_and(|agreed| agreed.same_agreement(&header)) => {}
                            Ok(Some(_)) => {
                                return self.reject(
                                    stream,
                                    invalid_header(header::SEC_WEBSOCKET_EXTENSIONS).into(),
                                )
                            }
                            Err(error) => return self.reject(stream, error),
                        }
                        let mut output = vec![];
                        write_response(&mut output, &response)?;
                        ProcessingResult::Continue(HandshakeMachine::start_write(stream, output))
                    }

                    Err(resp) => {
                        if resp.status().is_success() {
                            return Err(Error::Protocol(ProtocolError::CustomResponseSuccessful));
                        }

                        let mut output = vec![];
                        write_response(&mut output, &resp)?;
                        let (parts, body) = resp.into_parts();
                        let body = body.map(String::into_bytes);
                        if let Some(body) = &body {
                            output.extend_from_slice(body);
                        }
                        self.rejection =
                            Some(Error::Http(HttpResponse::from_parts(parts, body).into()));

                        ProcessingResult::Continue(HandshakeMachine::start_write(stream, output))
                    }
                }
            }

            StageResult::DoneWriting(stream) => {
                if let Some(error) = self.rejection.take() {
                    debug!("Server handshake failed.");
                    return Err(error);
                } else {
                    debug!("Server handshake done.");
                    let websocket = WebSocket::from_raw_socket_with_extensions(
                        stream,
                        Role::Server,
                        self.config,
                        std::mem::take(&mut self.extensions),
                    );
                    ProcessingResult::Done(websocket)
                }
            }
        })
    }
}

