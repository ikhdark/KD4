//! Proxy support for async client connections.

use std::{future::Future, io, net::IpAddr};

use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
};

use tungstenite::{
    error::{Error, UrlError},
    proxy::{
        build_http_connect_request, format_connect_authority, validate_socks5_auth,
        ConnectResponse, ProxyAuth, ProxyConfig, ProxyScheme,
    },
    Result,
};

/// Establish a proxy tunnel over an async stream before WebSocket handshake.
pub async fn connect_via_proxy<S>(
    mut stream: S,
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
) -> Result<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match proxy.scheme {
        ProxyScheme::Http => {
            write_connect_request(&mut stream, host, port, proxy.auth.as_ref()).await?;
            // A generic AsyncRead has no peek operation. Read only through the boundary
            // so returning S does not drop tunnel bytes already received from the proxy.
            let mut response = ConnectResponse::default();
            loop {
                let mut byte = [0];
                if stream.read(&mut byte).await? == 0 {
                    return Err(incomplete_response());
                }
                if let (_, Some(status)) = response.ingest(&byte)? {
                    check_connect_status(status)?;
                    break;
                }
            }
        }
        ProxyScheme::Socks5 | ProxyScheme::Socks5h => {
            socks5_handshake(&mut stream, proxy.scheme, host, port, proxy.auth.as_ref()).await?;
        }
    }
    Ok(stream)
}

/// Establish a proxy tunnel on TCP without reading ahead into the tunnel.
/// For SOCKS5 local DNS, only the first answer can be used on this socket. Use
/// [`connect_tcp_via_proxy_with`] when the caller can supply fresh sockets.
pub async fn connect_tcp_via_proxy(
    mut stream: tokio::net::TcpStream,
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
) -> Result<tokio::net::TcpStream> {
    if proxy.scheme != ProxyScheme::Http {
        return connect_via_proxy(stream, proxy, host, port).await;
    }

    write_connect_request(&mut stream, host, port, proxy.auth.as_ref()).await?;
    let mut response = ConnectResponse::default();
    let mut bytes = [0; 512];
    loop {
        // Only drain the bytes the shared parser consumed. The next read by TLS
        // or the WebSocket handshake sees all bytes from the established tunnel.
        let count = match stream.peek(&mut bytes).await {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            return Err(incomplete_response());
        }
        let (consumed, status) = response.ingest(&bytes[..count])?;
        stream.read_exact(&mut bytes[..consumed]).await?;
        if let Some(status) = status {
            check_connect_status(status)?;
            return Ok(stream);
        }
    }
}

/// Establish a proxy tunnel, opening a fresh proxy socket through `reconnect` if a
/// locally resolved SOCKS5 destination address fails with an address-specific reply.
pub async fn connect_tcp_via_proxy_with<Fut>(
    mut stream: TcpStream,
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
    mut reconnect: impl FnMut() -> Fut,
) -> Result<TcpStream>
where
    Fut: Future<Output = io::Result<TcpStream>>,
{
    let destination = bare_host(host);
    if proxy.scheme != ProxyScheme::Socks5 || destination.parse::<IpAddr>().is_ok() {
        return connect_tcp_via_proxy(stream, proxy, host, port).await;
    }

    let auth = proxy.auth.as_ref();
    socks5_auth(&mut stream, auth).await?;
    let mut addrs = tokio::net::lookup_host((destination, port)).await?;
    let mut addr = addrs.next().ok_or_else(socks5_no_addresses)?;
    loop {
        match send_socks5_connect(&mut stream, &addr.ip().to_string(), port).await? {
            None => return Ok(stream),
            Some(code @ (3..=6 | 8)) => {
                let Some(next) = addrs.next() else {
                    return Err(socks5_connect_error(code));
                };
                addr = next;
                // A rejected CONNECT cannot be retried on the same authenticated stream.
                drop(stream);
                stream = reconnect().await?;
                socks5_auth(&mut stream, auth).await?;
            }
            Some(code) => return Err(socks5_connect_error(code)),
        }
    }
}

async fn write_connect_request(
    stream: &mut (impl AsyncWrite + Unpin),
    host: &str,
    port: u16,
    auth: Option<&ProxyAuth>,
) -> Result<()> {
    let request = build_http_connect_request(&format_connect_authority(host, port), auth)?;
    stream.write_all(&request).await?;
    stream.flush().await?;
    Ok(())
}

fn check_connect_status(status: u16) -> Result<()> {
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(Error::Url(UrlError::ProxyConnect(format!(
            "HTTP CONNECT failed with status {status}"
        ))))
    }
}

fn incomplete_response() -> Error {
    Error::Url(UrlError::ProxyConnect("incomplete HTTP CONNECT response".into()))
}

async fn socks5_handshake<S>(
    stream: &mut S,
    scheme: ProxyScheme,
    host: &str,
    port: u16,
    auth: Option<&ProxyAuth>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    socks5_auth(stream, auth).await?;

    let host = bare_host(host);
    let resolved;
    let host = if scheme == ProxyScheme::Socks5 && host.parse::<IpAddr>().is_err() {
        let addr = tokio::net::lookup_host((host, port))
            .await?
            .next()
            .ok_or_else(socks5_no_addresses)?;
        resolved = addr.ip().to_string();
        &resolved
    } else {
        host
    };
    match send_socks5_connect(stream, host, port).await? {
        None => Ok(()),
        Some(code) => Err(socks5_connect_error(code)),
    }
}

fn bare_host(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

fn socks5_no_addresses() -> io::Error {
    io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "SOCKS5 destination did not resolve to an address",
    )
}

fn socks5_connect_error(code: u8) -> Error {
    Error::Url(UrlError::ProxyConnect(format!("SOCKS5: connection failed with code {code}")))
}

async fn socks5_auth<S>(stream: &mut S, auth: Option<&ProxyAuth>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let greeting: &[u8] = if let Some(auth) = auth {
        validate_socks5_auth(auth)?;
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };

    stream.write_all(greeting).await?;
    stream.flush().await?;

    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice).await.map_err(Error::Io)?;
    if choice[0] != 0x05 {
        return Err(Error::Url(UrlError::ProxyConnect("SOCKS5: invalid response version".into())));
    }

    match choice[1] {
        0x00 => {}
        0x02 => {
            let auth = auth.ok_or_else(|| {
                Error::Url(UrlError::ProxyConnect(
                    "SOCKS5: proxy requested auth, but none provided".into(),
                ))
            })?;
            socks5_userpass_auth(stream, auth).await?;
        }
        0xFF => {
            return Err(Error::Url(UrlError::ProxyConnect(
                "SOCKS5: no acceptable authentication method".into(),
            )));
        }
        _ => {
            return Err(Error::Url(UrlError::ProxyConnect(
                "SOCKS5: unsupported authentication method".into(),
            )));
        }
    }

    Ok(())
}

async fn socks5_userpass_auth<S>(stream: &mut S, auth: &ProxyAuth) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let username = auth.username.as_bytes();
    let password = auth.password.as_bytes();

    let mut buf = Vec::with_capacity(3 + username.len() + password.len());
    buf.push(0x01);
    buf.push(username.len() as u8);
    buf.extend_from_slice(username);
    buf.push(password.len() as u8);
    buf.extend_from_slice(password);

    stream.write_all(&buf).await.map_err(Error::Io)?;
    stream.flush().await.map_err(Error::Io)?;

    let mut response = [0u8; 2];
    stream.read_exact(&mut response).await.map_err(Error::Io)?;
    if response[0] != 0x01 || response[1] != 0x00 {
        return Err(Error::Url(UrlError::ProxyConnect("SOCKS5 authentication failed".into())));
    }

    Ok(())
}

// Only a SOCKS5 CONNECT reply may drive destination fallback. Transport and auth
// failures are propagated as errors, not mistaken for a numeric CONNECT status.
async fn send_socks5_connect<S>(stream: &mut S, host: &str, port: u16) -> Result<Option<u8>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut request = Vec::new();
    request.push(0x05);
    request.push(0x01);
    request.push(0x00);

    if let Ok(addr) = host.parse::<std::net::Ipv4Addr>() {
        request.push(0x01);
        request.extend_from_slice(&addr.octets());
    } else if let Ok(addr) = host.parse::<std::net::Ipv6Addr>() {
        request.push(0x04);
        request.extend_from_slice(&addr.octets());
    } else {
        let host_bytes = host.as_bytes();
        if host_bytes.is_empty() || host_bytes.len() > u8::MAX as usize {
            return Err(Error::Url(UrlError::ProxyConnect("SOCKS5 domain name too long".into())));
        }
        request.push(0x03);
        request.push(host_bytes.len() as u8);
        request.extend_from_slice(host_bytes);
    }

    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await.map_err(Error::Io)?;
    stream.flush().await.map_err(Error::Io)?;

    let mut header = [0u8; 4];
    stream.read_exact(&mut header).await.map_err(Error::Io)?;
    if header[0] != 0x05 || header[2] != 0 {
        return Err(Error::Url(UrlError::ProxyConnect("SOCKS5: invalid response header".into())));
    }

    if header[1] != 0x00 {
        return Ok(Some(header[1]));
    }

    let addr_len = match header[3] {
        0x01 => 4,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await.map_err(Error::Io)?;
            len[0] as usize
        }
        0x04 => 16,
        _ => return Err(Error::Url(UrlError::ProxyConnect("SOCKS5: invalid address type".into()))),
    };

    let mut discard = vec![0u8; addr_len + 2];
    stream.read_exact(&mut discard).await.map_err(Error::Io)?;
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::connect_via_proxy;
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt};
    use tungstenite::proxy::{ProxyAuth, ProxyConfig, ProxyScheme};

    #[tokio::test]
    async fn http_connect_handshake() {
        let (client, mut server) = duplex(1024);
        let proxy = ProxyConfig {
            scheme: ProxyScheme::Http,
            host: "proxy.local".into(),
            port: 3128,
            auth: Some(ProxyAuth { username: "user".into(), password: "pass".into() }),
        };

        let client_task = tokio::spawn(async move {
            let mut tunnel = connect_via_proxy(client, &proxy, "::1", 443).await.unwrap();
            let mut data = [0; 4];
            tunnel.read_exact(&mut data).await.unwrap();
            assert_eq!(&data, b"data");
        });

        let mut buf = vec![0u8; 256];
        let n = server.read(&mut buf).await.unwrap();
        let request = &buf[..n];
        assert!(std::str::from_utf8(request).unwrap().contains("CONNECT [::1]:443 HTTP/1.1"));
        assert!(std::str::from_utf8(request)
            .unwrap()
            .contains("Proxy-Authorization: Basic dXNlcjpwYXNz"));

        server
            .write_all(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 Connection Established\r\n\r\ndata")
            .await
            .unwrap();
        client_task.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_handshake() {
        let (client, mut server) = duplex(1024);
        let proxy = ProxyConfig {
            scheme: ProxyScheme::Socks5h,
            host: "proxy.local".into(),
            port: 1080,
            auth: None,
        };

        let client_task = tokio::spawn(async move {
            connect_via_proxy(client, &proxy, "example.com", 443).await.unwrap();
        });

        let mut buf = [0u8; 16];
        let n = server.read(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], &[0x05, 0x01, 0x00]);

        server.write_all(&[0x05, 0x00]).await.unwrap();

        let mut connect_buf = [0u8; 64];
        let n = server.read(&mut connect_buf).await.unwrap();
        assert_eq!(&connect_buf[..n], b"\x05\x01\x00\x03\x0bexample.com\x01\xbb");

        server.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await.unwrap();
        client_task.await.unwrap();
    }

    #[tokio::test]
    async fn tcp_connect_keeps_bytes_after_the_final_head() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let proxy = ProxyConfig {
            scheme: ProxyScheme::Http,
            host: "127.0.0.1".into(),
            port: address.port(),
            auth: None,
        };
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            let ((), ()) = tokio::join!(
                async {
                    let stream = tokio::net::TcpStream::connect(address).await.unwrap();
                    let mut tunnel =
                        super::connect_tcp_via_proxy(stream, &proxy, "example.com", 443)
                            .await
                            .unwrap();
                    let mut bytes = [0; 4];
                    tunnel.read_exact(&mut bytes).await.unwrap();
                    assert_eq!(&bytes, b"data");
                },
                async {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(stream.read_u8().await.unwrap());
                    }
                    assert!(request.starts_with(b"CONNECT example.com:443 HTTP/1.1\r\n"));
                    stream
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\ndata")
                        .await
                        .unwrap();
                },
            );
        })
        .await
        .unwrap();
    }
}
