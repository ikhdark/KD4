use std::io::{self, Read, Write};

use crate::io::ReadBuf;
use crate::net::tls::util::StdSocket;
use crate::net::tls::TlsConfig;
use crate::net::Socket;
use crate::rt;
use crate::Error;

use native_tls::{HandshakeError, Identity};
use std::task::{ready, Context, Poll};

pub struct NativeTlsSocket<S: Socket> {
    stream: native_tls::TlsStream<StdSocket<S>>,
}

impl<S: Socket> Socket for NativeTlsSocket<S> {
    fn try_read(&mut self, buf: &mut dyn ReadBuf) -> io::Result<usize> {
        self.stream.read(buf.init_mut())
    }

    fn try_write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn poll_read_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream.get_mut().poll_ready(cx)
    }

    fn poll_write_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.stream.get_mut().poll_ready(cx)
    }

    fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        poll_shutdown(
            &mut self.stream,
            cx,
            native_tls::TlsStream::shutdown,
            |stream, cx| stream.get_mut().poll_ready(cx),
        )
    }
}

fn poll_shutdown<T>(
    stream: &mut T,
    cx: &mut Context<'_>,
    mut shutdown: impl FnMut(&mut T) -> io::Result<()>,
    mut poll_ready: impl FnMut(&mut T, &mut Context<'_>) -> Poll<io::Result<()>>,
) -> Poll<io::Result<()>> {
    loop {
        match shutdown(stream) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                ready!(poll_ready(stream, cx))?;
            }
            result => return Poll::Ready(result),
        }
    }
}

#[derive(Debug, Clone)]
pub struct NativeTlsConnector {
    connector: native_tls::TlsConnector,
}

pub async fn connector(config: TlsConfig<'_>) -> crate::Result<NativeTlsConnector> {
    let mut builder = native_tls::TlsConnector::builder();

    builder
        .danger_accept_invalid_certs(config.accept_invalid_certs)
        .danger_accept_invalid_hostnames(config.accept_invalid_hostnames);

    if let Some(root_cert_path) = config.root_cert_path {
        let data = root_cert_path.data().await?;
        let roots = native_tls::Certificate::stack_from_pem(&data).map_err(Error::tls)?;
        if roots.is_empty() {
            return Err(Error::Configuration(
                "no certificates in configured TLS root bundle".into(),
            ));
        }
        for root in roots {
            builder.add_root_certificate(root);
        }
    }

    // authentication using user's key-file and its associated certificate
    match (config.client_cert_path, config.client_key_path) {
        (Some(cert_path), Some(key_path)) => {
            let cert = cert_path.data().await?;
            let key = key_path.data().await?;
            let identity =
                Identity::from_pkcs8(&cert, key.trim_ascii_start()).map_err(Error::tls)?;
            builder.identity(identity);
        }
        (None, None) => {}
        _ => {
            return Err(Error::Configuration(
                "user auth key and certs must be given together".into(),
            ));
        }
    }

    // The openssl TlsConnector synchronously loads certificates from files.
    // Loading these files can block for tens of milliseconds.
    let connector = rt::spawn_blocking(move || builder.build())
        .await
        .map_err(Error::tls)?;
    Ok(NativeTlsConnector { connector })
}

pub async fn handshake<S: Socket>(
    socket: S,
    hostname: &str,
    connector: &NativeTlsConnector,
) -> crate::Result<NativeTlsSocket<S>> {
    let mut mid_handshake = match connector
        .connector
        .connect(hostname, StdSocket::new(socket))
    {
        Ok(tls_stream) => return Ok(NativeTlsSocket { stream: tls_stream }),
        Err(HandshakeError::Failure(e)) => return Err(Error::tls(e)),
        Err(HandshakeError::WouldBlock(mid_handshake)) => mid_handshake,
    };

    loop {
        mid_handshake.get_mut().ready().await?;

        match mid_handshake.handshake() {
            Ok(tls_stream) => return Ok(NativeTlsSocket { stream: tls_stream }),
            Err(HandshakeError::Failure(e)) => return Err(Error::tls(e)),
            Err(HandshakeError::WouldBlock(mid_handshake_)) => {
                mid_handshake = mid_handshake_;
            }
        }
    }
}
