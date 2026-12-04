// KD4: production-only 4fffad30 vendor; test/doc examples omitted, handshake log redacted.
//! Methods to connect to a WebSocket as a client.

use std::{
    fmt,
    io::{self, Read, Write},
    net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs},
    result::Result as StdResult,
};

use http::{header::HOST, uri::Authority, HeaderName, Uri};
use log::*;

use crate::{
    handshake::client::{generate_key, Request, Response},
    protocol::WebSocketConfig,
    stream::MaybeTlsStream,
};

#[cfg(feature = "proxy")]
use crate::proxy;
use crate::{
    error::{Error, Result, UrlError},
    handshake::{client::ClientHandshake, HandshakeError},
    protocol::WebSocket,
    stream::{Mode, NoDelay},
};

/// Connect to the given WebSocket in blocking mode.
///
/// Uses a websocket configuration passed as an argument to the function. Calling it with `None` is
/// equal to calling `connect()` function.
///
/// The URL may be either ws:// or wss://.
/// To support wss:// URLs, you must activate the TLS feature on the crate level. Please refer to the
/// project's [README][readme] for more information on available features.
///
/// When the `proxy` feature is enabled, this function honors `HTTP_PROXY`, `HTTPS_PROXY`,
/// `ALL_PROXY`, and `NO_PROXY` (uppercase and lowercase spellings) for client connections.
///
/// Redirects to an unencrypted endpoint from TLS are refused. Same-origin redirects retain
/// request headers except for Host and the handshake key, which are regenerated. Cross-origin
/// redirects only send the required WebSocket handshake headers, not application headers.
///
/// This function "just works" for those who wants a simple blocking solution
/// similar to `std::net::TcpStream`. If you want a non-blocking or other
/// custom stream, call `client` instead. This convenience API does not set an overall
/// deadline for resolution, dialing, proxy negotiation, TLS, and the WebSocket handshake.
///
/// This function uses `native_tls` or `rustls` to do TLS depending on the feature flags enabled. If
/// you want to use other TLS libraries, use `client` instead. There is no need to enable any of
/// the `*-tls` features if you don't call `connect` since it's the only function that uses them.
///
/// [readme]: https://github.com/snapview/tungstenite-rs/#features
pub fn connect_with_config<Req: IntoClientRequest>(
    request: Req,
    config: Option<WebSocketConfig>,
    max_redirects: u8,
) -> Result<(WebSocket<MaybeTlsStream<TcpStream>>, Response)> {
    fn try_client_handshake(
        request: Request,
        config: Option<WebSocketConfig>,
    ) -> Result<(WebSocket<MaybeTlsStream<TcpStream>>, Response)> {
        let uri = request.uri();
        #[cfg(not(any(feature = "native-tls", feature = "__rustls-tls")))]
        if let Mode::Tls = uri_mode(uri)? {
            return Err(Error::Url(UrlError::TlsFeatureNotEnabled));
        }

        let host = bare_host(uri.host().ok_or(Error::Url(UrlError::NoHostName))?);
        let port = uri_port(uri)?;
        let stream = connect_stream(uri, host, port)?;

        #[cfg(not(any(feature = "native-tls", feature = "__rustls-tls")))]
        let client = client_with_config(request, MaybeTlsStream::Plain(stream), config);
        #[cfg(any(feature = "native-tls", feature = "__rustls-tls"))]
        let client = crate::tls::client_tls_with_config(request, stream, config, None);

        client.map_err(|e| match e {
            HandshakeError::Failure(f) => f,
            HandshakeError::Interrupted(_) => io::Error::from(io::ErrorKind::WouldBlock).into(),
        })
    }

    let mut request = request.into_client_request()?;
    for _ in 0..max_redirects {
        match try_client_handshake(request.clone(), config) {
            Err(Error::Http(res)) if res.status().is_redirection() => {
                let Some(location) = res.headers().get("Location") else {
                    warn!("No `Location` found in redirect");
                    return Err(Error::Http(res));
                };
                request = redirected_request(request, location.to_str()?)?;
                debug!("Redirecting to {}", endpoint_label(request.uri()));
            }
            other => return other,
        }
    }
    try_client_handshake(request, config)
}

/// Connect to the given WebSocket in blocking mode.
///
/// The URL may be either ws:// or wss://.
/// To support wss:// URLs, feature `native-tls` or `rustls-tls` must be turned on.
///
/// This function "just works" for those who wants a simple blocking solution
/// similar to `std::net::TcpStream`. If you want a non-blocking or other
/// custom stream, call `client` instead. This convenience API does not set an overall
/// deadline for resolution, dialing, proxy negotiation, TLS, and the WebSocket handshake.
///
/// This function uses `native_tls` or `rustls` to do TLS depending on the feature flags enabled. If
/// you want to use other TLS libraries, use `client` instead. There is no need to enable any of
/// the `*-tls` features if you don't call `connect` since it's the only function that uses them.
pub fn connect<Req: IntoClientRequest>(
    request: Req,
) -> Result<(WebSocket<MaybeTlsStream<TcpStream>>, Response)> {
    connect_with_config(request, None, 3)
}

fn endpoint_label(uri: &Uri) -> String {
    let scheme = uri.scheme_str().unwrap_or("websocket");
    let host = uri.host().unwrap_or("<unknown host>");
    match uri.port_u16() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    }
}

pub(crate) fn tcp_connect(addrs: impl IntoIterator<Item = SocketAddr>) -> io::Result<TcpStream> {
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect(addr) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(io::ErrorKind::AddrNotAvailable, "no resolved addresses")
    }))
}

fn redirected_request(mut request: Request, location: &str) -> Result<Request> {
    let base = request.uri();
    let target = resolve_redirect(base, location)?;
    if matches!(uri_mode(base)?, Mode::Tls) && matches!(uri_mode(&target)?, Mode::Plain) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "TLS WebSocket redirect to a plain endpoint was refused",
        )
        .into());
    }

    if !same_origin(base, &target)? {
        // All application-defined headers, including subprotocol values, may carry credentials.
        return target.into_client_request();
    }
    let host = host_header(&target)?.parse()?;
    *request.uri_mut() = target;
    request.headers_mut().insert(HOST, host);
    request
        .headers_mut()
        .insert("Sec-WebSocket-Key", generate_key().parse()?);
    Ok(request)
}

/// Build the default Rustls config without implicitly installing a process-wide provider.
#[cfg(feature = "__rustls-tls")]
#[doc(hidden)]
pub fn rustls_client_config(roots: rustls::RootCertStore) -> Result<rustls::ClientConfig> {
    // Honor a process-selected provider, otherwise use the provider shipped with KD4.
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    let builder = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(crate::error::TlsError::from)?;
    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

fn same_origin(a: &Uri, b: &Uri) -> Result<bool> {
    let host_a = a
        .host()
        .map(bare_host)
        .ok_or(Error::Url(UrlError::NoHostName))?;
    let host_b = b
        .host()
        .map(bare_host)
        .ok_or(Error::Url(UrlError::NoHostName))?;
    let ports_match = uri_port(a)? == uri_port(b)?;
    let modes_match = matches!(
        (uri_mode(a)?, uri_mode(b)?),
        (Mode::Plain, Mode::Plain) | (Mode::Tls, Mode::Tls)
    );
    let hosts_match = match (host_a.parse::<IpAddr>(), host_b.parse::<IpAddr>()) {
        (Ok(a), Ok(b)) => a == b,
        _ => host_a.eq_ignore_ascii_case(host_b),
    };
    Ok(ports_match && modes_match && hosts_match)
}

fn resolve_redirect(base: &Uri, location: &str) -> Result<Uri> {
    // URI-reference resolution follows RFC 3986 section 5.2. Do not decode path segments,
    // change slash runs, or treat percent-encoded dots as literal dot segments.
    let location = location.split_once('#').map_or(location, |(uri, _)| uri);
    let first_segment = location.split(['/', '?']).next().unwrap_or_default();
    let (scheme, authority, reference, has_authority) =
        if let Some((scheme, _)) = first_segment.split_once(':') {
            let rest = location[scheme.len() + 1..]
                .strip_prefix("//")
                .ok_or(Error::Url(UrlError::UnsupportedUrlScheme))?;
            let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
            (scheme, authority, path, true)
        } else {
            let scheme = base
                .scheme_str()
                .ok_or(Error::Url(UrlError::UnsupportedUrlScheme))?;
            if let Some(rest) = location.strip_prefix("//") {
                let (authority, path) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
                (scheme, authority, path, true)
            } else {
                let authority = base.authority().ok_or(Error::Url(UrlError::NoHostName))?;
                (scheme, authority.as_str(), location, false)
            }
        };
    let (path, mut query) = reference
        .split_once('?')
        .map_or((reference, None), |(path, q)| (path, Some(q)));
    let path = if path.is_empty() && !has_authority {
        query = query.or_else(|| base.query());
        base.path().to_owned()
    } else if path.starts_with('/') || has_authority {
        remove_dot_segments(path)
    } else {
        let parent = base
            .path()
            .rsplit_once('/')
            .map_or("", |(parent, _)| parent);
        remove_dot_segments(&format!("{parent}/{path}"))
    };
    if authority.is_empty() {
        return Err(Error::Url(UrlError::NoHostName));
    }
    let mut resolved = format!("{scheme}://{authority}{path}");
    if let Some(query) = query {
        resolved.push('?');
        resolved.push_str(query);
    }
    Ok(resolved.parse()?)
}

fn remove_dot_segments(path: &str) -> String {
    let mut segments = Vec::new();
    let mut remaining = path.split('/').skip(1).peekable();
    while let Some(segment) = remaining.next() {
        match segment {
            "." | ".." => {
                if segment == ".." {
                    segments.pop();
                }
                if remaining.peek().is_none() {
                    segments.push("");
                }
            }
            segment => segments.push(segment),
        }
    }
    format!("/{}", segments.join("/"))
}

fn connect_stream(uri: &Uri, host: &str, port: u16) -> Result<TcpStream> {
    #[cfg(feature = "proxy")]
    if let Some(stream) = proxy::connect_proxy_stream(uri, host, port)? {
        return Ok(stream);
    }

    debug!("Connecting to {}", endpoint_label(uri));
    let mut stream = tcp_connect((host, port).to_socket_addrs()?)?;
    NoDelay::set_nodelay(&mut stream, true)?;
    Ok(stream)
}

/// Get the mode of the given URL.
///
/// This function may be used to ease the creation of custom TLS streams
/// in non-blocking algorithms or for use with TLS libraries other than `native_tls` or `rustls`.
pub fn uri_mode(uri: &Uri) -> Result<Mode> {
    match uri.scheme_str() {
        Some(s) if s.eq_ignore_ascii_case("ws") => Ok(Mode::Plain),
        Some(s) if s.eq_ignore_ascii_case("wss") => Ok(Mode::Tls),
        _ => Err(Error::Url(UrlError::UnsupportedUrlScheme)),
    }
}

/// Resolve a WebSocket URI port, rejecting invalid explicit ports instead of defaulting them.
#[doc(hidden)]
pub fn uri_port(uri: &Uri) -> Result<u16> {
    let default = match uri_mode(uri)? {
        Mode::Plain => 80,
        Mode::Tls => 443,
    };
    let authority = uri.authority().ok_or(Error::Url(UrlError::NoHostName))?;
    authority_port(authority)
        .map(|port| port.unwrap_or(default))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid explicit WebSocket port",
            )
            .into()
        })
}

pub(crate) fn authority_port(authority: &Authority) -> Option<Option<u16>> {
    let hostport = authority_hostport(authority);
    let suffix = hostport.strip_prefix(authority.host())?;
    if suffix.is_empty() {
        Some(None)
    } else {
        decimal_port(suffix.strip_prefix(':')?).map(Some)
    }
}

pub(crate) fn decimal_port(port: &str) -> Option<u16> {
    if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    port.parse().ok()
}

pub(crate) fn bare_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

fn authority_hostport(authority: &Authority) -> &str {
    let authority = authority.as_str();
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, hostport)| hostport)
}

fn host_header(uri: &Uri) -> Result<&str> {
    let authority = uri.authority().ok_or(Error::Url(UrlError::NoHostName))?;
    if authority.host().is_empty() {
        return Err(Error::Url(UrlError::EmptyHostName));
    }
    Ok(authority_hostport(authority))
}

/// Do the client handshake over the given stream given a web socket configuration. Passing `None`
/// as configuration is equal to calling `client()` function.
///
/// Use this function if you need a nonblocking handshake support or if you
/// want to use a custom stream like `mio::net::TcpStream` or `openssl::ssl::SslStream`.
/// Any stream supporting `Read + Write` will do.
pub fn client_with_config<Stream, Req>(
    request: Req,
    stream: Stream,
    config: Option<WebSocketConfig>,
) -> StdResult<(WebSocket<Stream>, Response), HandshakeError<ClientHandshake<Stream>>>
where
    Stream: Read + Write,
    Req: IntoClientRequest,
{
    ClientHandshake::start(stream, request.into_client_request()?, config)?.handshake()
}

/// Do the client handshake over the given stream.
///
/// Use this function if you need a nonblocking handshake support or if you
/// want to use a custom stream like `mio::net::TcpStream` or `openssl::ssl::SslStream`.
/// Any stream supporting `Read + Write` will do.
pub fn client<Stream, Req>(
    request: Req,
    stream: Stream,
) -> StdResult<(WebSocket<Stream>, Response), HandshakeError<ClientHandshake<Stream>>>
where
    Stream: Read + Write,
    Req: IntoClientRequest,
{
    client_with_config(request, stream, None)
}

/// Trait for converting various types into HTTP requests used for a client connection.
///
/// This trait is implemented by default for string slices, strings, `http::Uri` and
/// `http::Request<()>`. Note that the implementation for `http::Request<()>` is trivial and will
/// simply take your request and pass it as is further without altering any headers or URLs, so
/// be aware of this. If you just want to connect to the endpoint with a certain URL, better pass
/// a regular string containing the URL in which case `tungstenite-rs` will take care for generating
/// the proper `http::Request<()>` for you.
pub trait IntoClientRequest {
    /// Convert into a `Request` that can be used for a client connection.
    fn into_client_request(self) -> Result<Request>;
}

impl IntoClientRequest for &str {
    fn into_client_request(self) -> Result<Request> {
        self.parse::<Uri>()?.into_client_request()
    }
}

impl IntoClientRequest for &String {
    fn into_client_request(self) -> Result<Request> {
        <&str as IntoClientRequest>::into_client_request(self)
    }
}

impl IntoClientRequest for String {
    fn into_client_request(self) -> Result<Request> {
        <&str as IntoClientRequest>::into_client_request(&self)
    }
}

impl IntoClientRequest for &Uri {
    fn into_client_request(self) -> Result<Request> {
        self.clone().into_client_request()
    }
}

impl IntoClientRequest for Uri {
    fn into_client_request(self) -> Result<Request> {
        let host = host_header(&self)?;

        let req = Request::builder()
            .method("GET")
            .header("Host", host)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", generate_key())
            .uri(self)
            .body(())?;
        Ok(req)
    }
}

#[cfg(feature = "url")]
impl IntoClientRequest for &url::Url {
    fn into_client_request(self) -> Result<Request> {
        self.as_str().into_client_request()
    }
}

#[cfg(feature = "url")]
impl IntoClientRequest for url::Url {
    fn into_client_request(self) -> Result<Request> {
        self.as_str().into_client_request()
    }
}

impl IntoClientRequest for Request {
    fn into_client_request(self) -> Result<Request> {
        Ok(self)
    }
}

impl IntoClientRequest for httparse::Request<'_, '_> {
    fn into_client_request(self) -> Result<Request> {
        use crate::handshake::headers::FromHttparse;
        Request::from_httparse(self)
    }
}

/// Builder for a custom [`IntoClientRequest`] with options to add
/// custom additional headers and sub protocols.
///
/// # Example
///
#[derive(Clone)]
pub struct ClientRequestBuilder {
    uri: Uri,
    /// Additional [`Request`] handshake headers
    additional_headers: Vec<(String, String)>,
    /// Handsake subprotocols
    subprotocols: Vec<String>,
}

impl fmt::Debug for ClientRequestBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientRequestBuilder")
            .field("endpoint", &endpoint_label(&self.uri))
            .field("additional_header_count", &self.additional_headers.len())
            .field("subprotocol_count", &self.subprotocols.len())
            .finish()
    }
}

impl ClientRequestBuilder {
    /// Initializes an empty request builder
    #[must_use]
    pub const fn new(uri: Uri) -> Self {
        Self { uri, additional_headers: Vec::new(), subprotocols: Vec::new() }
    }

    /// Adds (`key`, `value`) as an additional header to the handshake request
    pub fn with_header<K, V>(mut self, key: K, value: V) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        self.additional_headers.push((key.into(), value.into()));
        self
    }

    /// Adds `protocol` to the handshake request subprotocols (`Sec-WebSocket-Protocol`)
    pub fn with_sub_protocol<P>(mut self, protocol: P) -> Self
    where
        P: Into<String>,
    {
        self.subprotocols.push(protocol.into());
        self
    }
}

impl IntoClientRequest for ClientRequestBuilder {
    fn into_client_request(self) -> Result<Request> {
        let mut request = self.uri.into_client_request()?;
        let headers = request.headers_mut();
        for (k, v) in self.additional_headers {
            let key = HeaderName::try_from(k)?;
            let value = v.parse()?;
            headers.append(key, value);
        }
        if !self.subprotocols.is_empty() {
            let protocols = self.subprotocols.join(", ").parse()?;
            headers.append("Sec-WebSocket-Protocol", protocols);
        }
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_redirect_preserves_same_origin_headers_and_refreshes_nonce() {
        let mut request = "ws://localhost:8080/a/path?q=old".into_client_request().unwrap();
        request.headers_mut().insert("X-Test-Identifier", "benign".parse().unwrap());
        let first_key = request.headers()["Sec-WebSocket-Key"].clone();
        let redirected = redirected_request(request, "../second?fresh").unwrap();
        assert_eq!(redirected.uri(), "ws://localhost:8080/second?fresh");
        assert_eq!(redirected.headers()[HOST], "localhost:8080");
        assert_eq!(redirected.headers()["X-Test-Identifier"], "benign");
        assert_ne!(redirected.headers()["Sec-WebSocket-Key"], first_key);
    }

    #[cfg(feature = "__rustls-tls")]
    #[test]
    fn kd4_default_rustls_connector_builds_without_installing_a_provider() {
        let provider_before = rustls::crypto::CryptoProvider::get_default();
        rustls_client_config(rustls::RootCertStore::empty()).unwrap();
        let provider_after = rustls::crypto::CryptoProvider::get_default();
        match (provider_before, provider_after) {
            (None, None) => {}
            (Some(before), Some(after)) => assert!(std::sync::Arc::ptr_eq(before, after)),
            _ => panic!("connector changed the process provider"),
        }
    }
}
