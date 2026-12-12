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
