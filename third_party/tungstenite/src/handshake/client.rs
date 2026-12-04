// KD4: production-only 4fffad30 vendor; test/doc examples omitted, handshake log redacted.
//! Client handshake machine.

use std::{
    io::{Read, Write},
    marker::PhantomData,
};

use headers::{Header, HeaderMapExt};
use http::{header, HeaderMap, Request as HttpRequest, Response as HttpResponse, StatusCode};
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
    error::{Error, ProtocolError, Result, SubProtocolError, UrlError},
    extensions::{
        headers::{is_token, SecWebsocketExtensions},
        Extensions, ExtensionsConfig,
    },
    handshake::version_as_str,
    protocol::{Role, WebSocket, WebSocketConfig},
};

/// Client request type.
pub type Request = HttpRequest<()>;

/// Client response type.
/// On an HTTP failure, the body is the raw read-ahead tail (not a complete or decoded HTTP body).
pub type Response = HttpResponse<Option<Vec<u8>>>;

/// Client handshake role.
#[derive(Debug)]
pub struct ClientHandshake<S> {
    verify_data: VerifyData,
    config: Option<WebSocketConfig>,
    _marker: PhantomData<S>,
}

impl<S: Read + Write> ClientHandshake<S> {
    /// Initiate a client handshake.
    ///
    /// If the request offers subprotocols, the server must select one.
    /// Manually supplied extension offers must be supported by the local configuration.
    pub fn start(
        stream: S,
        request: Request,
        config: Option<WebSocketConfig>,
    ) -> Result<MidHandshake<Self>> {
        if request.method() != http::Method::GET {
            return Err(Error::Protocol(ProtocolError::WrongHttpMethod));
        }

        if request.version() < http::Version::HTTP_11 {
            return Err(Error::Protocol(ProtocolError::WrongHttpVersion));
        }

        // Check the URI scheme: only ws or wss are supported
        let _ = crate::client::uri_mode(request.uri())?;

        let subprotocols = extract_subprotocols_from_request(&request)?;

        // Convert and verify the `http::Request` and turn it into the request as per RFC.
        // Also extract the key from it (it must be present in a correct request).
        let (request, key, extension_offers) =
            build_request(request, config.as_ref().map(|w| &w.extensions))?;

        let machine = HandshakeMachine::start_write(stream, request);

        let client = {
            let accept_key = derive_accept_key(key.as_ref());
            ClientHandshake {
                verify_data: VerifyData { accept_key, subprotocols, extension_offers },
                config,
                _marker: PhantomData,
            }
        };

        trace!("Client handshake initiated.");
        Ok(MidHandshake { role: client, machine })
    }
}

impl<S: Read + Write> HandshakeRole for ClientHandshake<S> {
    type IncomingData = Response;
    type InternalStream = S;
    type FinalResult = (WebSocket<S>, Response);
    fn stage_finished(
        &mut self,
        finish: StageResult<Self::IncomingData, Self::InternalStream>,
    ) -> Result<ProcessingResult<Self::InternalStream, Self::FinalResult>> {
        Ok(match finish {
            StageResult::DoneWriting(stream) => {
                ProcessingResult::Continue(HandshakeMachine::start_read_http(stream))
            }
            StageResult::DoneReading { stream, result, tail } => {
                let (result, extensions) = match self
                    .verify_data
                    .verify_response(result, self.config.as_ref().map(|c| &c.extensions))
                {
                    Ok(r) => r,
                    Err(Error::Http(mut e)) => {
                        *e.body_mut() = Some(tail);
                        return Err(Error::Http(e));
                    }
                    Err(e) => return Err(e),
                };

                debug!("Client handshake done.");
                let websocket = WebSocket::from_partially_read_with_extensions(
                    stream,
                    tail,
                    Role::Client,
                    self.config,
                    extensions,
                );
                ProcessingResult::Done((websocket, result))
            }
        })
    }
}

/// Verifies and generates a client WebSocket request from the original request and extracts a WebSocket key from it.
pub fn generate_request(
    request: Request,
    extensions: Option<&ExtensionsConfig>,
) -> Result<(Vec<u8>, String)> {
    extract_subprotocols_from_request(&request)?;
    let (request, key, _) = build_request(request, extensions)?;
    Ok((request, key))
}

fn build_request(
    mut request: Request,
    extensions: Option<&ExtensionsConfig>,
) -> Result<(Vec<u8>, String, Option<SecWebsocketExtensions>)> {
    let headers = request.headers();
    validate_host(headers)?;
    let key = websocket_key(headers)?
        .ok_or_else(|| invalid_header(header::SEC_WEBSOCKET_KEY))?
        .to_owned();
    if !singleton(headers, header::SEC_WEBSOCKET_VERSION)?
        .is_some_and(|v| trim_ows(v.as_bytes()) == b"13")
    {
        return Err(invalid_header(header::SEC_WEBSOCKET_VERSION).into());
    }
    if !contains_list_item(headers, header::CONNECTION, "upgrade") {
        return Err(invalid_header(header::CONNECTION).into());
    }
    if !contains_list_item(headers, header::UPGRADE, "websocket") {
        return Err(invalid_header(header::UPGRADE).into());
    }

    let mut req = Vec::new();
    write!(
        req,
        "GET {path} {version}\r\n",
        path = request.uri().path_and_query().ok_or(Error::Url(UrlError::NoPathOrQuery))?.as_str(),
        version = version_as_str(request.version())?,
    )?;

    let headers = request.headers_mut();
    if let Some(manual) = extension_header(headers)? {
        extensions
            .copied()
            .unwrap_or_default()
            .validate_offers(&manual)
            .map_err(ProtocolError::from)?;
    }
    if let Some(header) = extensions
        .map(ExtensionsConfig::generate_offers)
        .map(SecWebsocketExtensions::new)
        .filter(|header| header.len() != 0)
    {
        headers.append(SecWebsocketExtensions::name(), header.header_value());
    }
    let extension_offers = extension_header(headers)?;

    // Keep the established spelling and order of the required fields for peers that
    // incorrectly depend on header casing. Emit every instance of the list fields.
    const WEBSOCKET_HEADERS: [&str; 5] =
        ["Host", "Connection", "Upgrade", "Sec-WebSocket-Version", "Sec-WebSocket-Key"];
    for name in WEBSOCKET_HEADERS {
        for value in headers.get_all(name) {
            write!(req, "{name}: ")?;
            req.extend_from_slice(value.as_bytes());
            req.extend_from_slice(b"\r\n");
        }
        headers.remove(name);
    }
    for (name, value) in headers {
        let name = match name.as_str() {
            "sec-websocket-protocol" => "Sec-WebSocket-Protocol",
            "origin" => "Origin",
            other => other,
        };
        write!(req, "{name}: ")?;
        req.extend_from_slice(value.as_bytes());
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"\r\n");
    // Request bytes contain credentials and secret URL parameters. Never format them.
    trace!("Client handshake request serialized: {} bytes", req.len());
    Ok((req, key, extension_offers))
}

fn extract_subprotocols_from_request(request: &Request) -> Result<Option<Vec<String>>> {
    use std::collections::HashSet;

    let mut protocols = Vec::new();
    let mut seen = HashSet::new();
    for value in request.headers().get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        for protocol in value.as_bytes().split(|&b| b == b',').map(trim_ows) {
            if !is_token(protocol) || !seen.insert(protocol) {
                return Err(invalid_header(header::SEC_WEBSOCKET_PROTOCOL).into());
            }
            protocols.push(std::str::from_utf8(protocol).expect("token is ASCII").to_owned());
        }
    }
    Ok((!protocols.is_empty()).then_some(protocols))
}

fn extension_header(headers: &HeaderMap) -> Result<Option<SecWebsocketExtensions>> {
    headers.typed_try_get().map_err(|_| invalid_header(header::SEC_WEBSOCKET_EXTENSIONS).into())
}

/// Information for handshake verification.
#[derive(Debug)]
struct VerifyData {
    /// Accepted server key.
    accept_key: String,

    /// Accepted subprotocols
    subprotocols: Option<Vec<String>>,

    /// Extension offers actually emitted on the wire.
    extension_offers: Option<SecWebsocketExtensions>,
}

impl VerifyData {
    pub fn verify_response(
        &self,
        response: Response,
        extensions: Option<&ExtensionsConfig>,
    ) -> Result<(Response, Extensions)> {
        // 1. If the status code received from the server is not 101, the
        // client handles the response per HTTP [RFC2616] procedures. (RFC 6455)
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(Error::Http(response.into()));
        }

        if response.version() != http::Version::HTTP_11 {
            return Err(ProtocolError::WrongHttpVersion.into());
        }
        let headers = response.headers();

        // 2. If the response lacks an |Upgrade| header field or the |Upgrade|
        // header field contains a value that is not an ASCII case-
        // insensitive match for the value "websocket", the client MUST
        // _Fail the WebSocket Connection_. (RFC 6455)
        if !singleton(headers, header::UPGRADE)?
            .is_some_and(|h| trim_ows(h.as_bytes()).eq_ignore_ascii_case(b"websocket"))
        {
            return Err(Error::Protocol(ProtocolError::MissingUpgradeWebSocketHeader));
        }
        // 3.  If the response lacks a |Connection| header field or the
        // |Connection| header field doesn't contain a token that is an
        // ASCII case-insensitive match for the value "Upgrade", the client
        // MUST _Fail the WebSocket Connection_. (RFC 6455)
        if !contains_list_item(headers, header::CONNECTION, "upgrade") {
            return Err(Error::Protocol(ProtocolError::MissingConnectionUpgradeHeader));
        }
        // 4.  If the response lacks a |Sec-WebSocket-Accept| header field or
        // the |Sec-WebSocket-Accept| contains a value other than the
        // base64-encoded SHA-1 of ... the client MUST _Fail the WebSocket
        // Connection_. (RFC 6455)
        if !singleton(headers, header::SEC_WEBSOCKET_ACCEPT)?
            .is_some_and(|h| trim_ows(h.as_bytes()) == self.accept_key.as_bytes())
        {
            return Err(Error::Protocol(ProtocolError::SecWebSocketAcceptKeyMismatch));
        }
        // 5.  If the response includes a |Sec-WebSocket-Extensions| header
        // field and this header field indicates the use of an extension
        // that was not present in the client's handshake (the server has
        // indicated an extension not requested by the client), the client
        // MUST _Fail the WebSocket Connection_. (RFC 6455)
        let extensions = match extension_header(headers)? {
            None => Extensions::default(),
            Some(agreed) => extensions
                .ok_or(ProtocolError::InvalidHeader(SecWebsocketExtensions::name().clone().into()))?
                .verify_agreed_on(agreed, self.extension_offers.as_ref())
                .map_err(ProtocolError::from)?,
        };

        // 6.  If the response includes a |Sec-WebSocket-Protocol| header field
        // and this header field indicates the use of a subprotocol that was
        // not present in the client's handshake (the server has indicated a
        // subprotocol not requested by the client), the client MUST _Fail
        // the WebSocket Connection_. (RFC 6455)
        let selected = singleton(headers, header::SEC_WEBSOCKET_PROTOCOL)?;
        let subprotocol_error = match (&self.subprotocols, selected) {
            (Some(_), None) => Some(SubProtocolError::NoSubProtocol),
            (None, Some(_)) => Some(SubProtocolError::ServerSentSubProtocolNoneRequested),
            (Some(offered), Some(selected))
                if !offered.iter().any(|s| s.as_bytes() == trim_ows(selected.as_bytes())) =>
            {
                Some(SubProtocolError::InvalidSubProtocol)
            }
            _ => None,
        };
        if let Some(error) = subprotocol_error {
            return Err(ProtocolError::SecWebSocketSubProtocolError(error).into());
        }

        Ok((response, extensions))
    }
}

impl TryParse for Response {
    fn try_parse(buf: &[u8]) -> Result<Option<(usize, Self)>> {
        let mut hbuffer = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut req = httparse::Response::new(&mut hbuffer);
        Ok(match req.parse(buf)? {
            Status::Partial => None,
            Status::Complete(size) => Some((size, Response::from_httparse(req)?)),
        })
    }

    fn is_interim_http_response(&self) -> bool {
        self.status().is_informational() && self.status() != StatusCode::SWITCHING_PROTOCOLS
    }
}

impl<'h, 'b: 'h> FromHttparse<httparse::Response<'h, 'b>> for Response {
    fn from_httparse(raw: httparse::Response<'h, 'b>) -> Result<Self> {
        let headers = HeaderMap::from_httparse(raw.headers)?;

        let mut response = Response::new(None);
        *response.status_mut() = StatusCode::from_u16(raw.code.expect("Bug: no HTTP status code"))?;
        *response.headers_mut() = headers;
        *response.version_mut() = match raw.version {
            Some(1) => http::Version::HTTP_11,
            _ => http::Version::HTTP_10,
        };

        Ok(response)
    }
}

/// Generate a random key for the `Sec-WebSocket-Key` header.
pub fn generate_key() -> String {
    // a base64-encoded (see Section 4 of [RFC4648]) value that,
    // when decoded, is 16 bytes in length (RFC 6455)
    let r: [u8; 16] = rand::random();
    data_encoding::BASE64.encode(&r)
}

