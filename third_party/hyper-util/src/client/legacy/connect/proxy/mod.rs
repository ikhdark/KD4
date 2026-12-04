//! Proxy helpers
mod socks;
mod tunnel;

pub use self::socks::{SocksError, SocksV4, SocksV5};
pub use self::tunnel::{Tunnel, TunnelIo};

fn destination_port(dst: &http::Uri) -> Option<u16> {
    dst.port_u16().or_else(|| match dst.scheme_str() {
        Some("http") => Some(80),
        Some("https") => Some(443),
        _ => None,
    })
}

async fn flush<T: hyper::rt::Write + Unpin>(io: &mut T) -> std::io::Result<()> {
    std::future::poll_fn(|cx| std::pin::Pin::new(&mut *io).poll_flush(cx)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destination_ports_follow_http_and_https_schemes() {
        for (uri, expected) in [
            ("http://localhost/", Some(80)),
            ("https://localhost/", Some(443)),
            ("http://[::1]/", Some(80)),
            ("https://[::1]/", Some(443)),
            ("https://[::1]:8080/", Some(8080)),
            ("http://localhost:443/", Some(443)),
            ("custom://localhost:8080/", Some(8080)),
            ("custom://localhost/", None),
            ("localhost:8443", Some(8443)),
        ] {
            assert_eq!(destination_port(&uri.parse().unwrap()), expected);
        }
    }
}
