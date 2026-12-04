use std::{ops::Deref, sync::Arc};

use http::Request;
use tokio::sync::watch;

use super::Connected;

/// [`CaptureConnection`] allows callers to capture [`Connected`] information
///
/// To capture a connection for a request, use [`capture_connection`].
#[derive(Debug, Clone)]
pub struct CaptureConnection {
    rx: watch::Receiver<Arc<Option<Connected>>>,
}

/// Capture the connection for a given request
///
/// When making a request with Hyper, the underlying connection must implement the [`Connection`] trait.
/// [`capture_connection`] allows a caller to capture the returned [`Connected`] structure as soon
/// as the connection is established.
///
/// [`Connection`]: crate::client::legacy::connect::Connection
///
/// *Note*: If establishing a connection fails, [`CaptureConnection::connection_metadata`] will always return none.
///
/// # Examples
///
/// **Synchronous access**:
/// The [`CaptureConnection::connection_metadata`] method allows callers to check if a connection has been
/// established. This is ideal for situations where you are certain the connection has already
/// been established (e.g. after the response future has already completed).
/// ```rust
/// use hyper_util::client::legacy::connect::capture_connection;
/// let mut request = http::Request::builder()
///   .uri("http://foo.com")
///   .body(())
///   .unwrap();
///
/// let captured_connection = capture_connection(&mut request);
/// // some time later after the request has been sent...
/// let connection_info = captured_connection.connection_metadata();
/// println!("we are connected! {:?}", connection_info.as_ref());
/// ```
///
/// **Asynchronous access**:
/// The [`CaptureConnection::wait_for_connection_metadata`] method returns a future resolves as soon as the
/// connection is available.
///
/// ```rust
/// # #[cfg(all(feature = "tokio", any(feature = "http1", feature = "http2")))]
/// # async fn example() {
/// use hyper_util::client::legacy::connect::capture_connection;
/// use hyper_util::client::legacy::Client;
/// use hyper_util::rt::TokioExecutor;
/// use bytes::Bytes;
/// use http_body_util::Empty;
/// let mut request = http::Request::builder()
///   .uri("http://foo.com")
///   .body(Empty::<Bytes>::new())
///   .unwrap();
///
/// let mut captured = capture_connection(&mut request);
/// tokio::task::spawn(async move {
///     let connection_info = captured.wait_for_connection_metadata().await;
///     println!("we are connected! {:?}", connection_info.as_ref());
/// });
///
/// let client = Client::builder(TokioExecutor::new()).build_http();
/// client.request(request).await.expect("request failed");
/// # }
/// ```
pub fn capture_connection<B>(request: &mut Request<B>) -> CaptureConnection {
    let (tx, rx) = CaptureConnection::new();
    request.extensions_mut().insert(tx);
    rx
}

/// TxSide for [`CaptureConnection`]
///
/// This is inserted into `Extensions` to allow Hyper to back channel connection info
#[derive(Clone)]
pub(crate) struct CaptureConnectionExtension {
    tx: Arc<watch::Sender<Arc<Option<Connected>>>>,
}

impl CaptureConnectionExtension {
    pub(crate) fn set(&self, connected: &Connected) {
        self.tx.send_replace(Arc::new(Some(connected.clone())));
    }
}

impl CaptureConnection {
    /// Internal API to create the tx and rx half of [`CaptureConnection`]
    pub(crate) fn new() -> (CaptureConnectionExtension, Self) {
        let (tx, rx) = watch::channel(Arc::new(None));
        (
            CaptureConnectionExtension { tx: Arc::new(tx) },
            CaptureConnection { rx },
        )
    }

    /// Retrieve an owned snapshot of the connection metadata, if available.
    ///
    /// Holding the snapshot does not block later metadata updates.
    pub fn connection_metadata(&self) -> impl Deref<Target = Option<Connected>> + use<> {
        Arc::clone(&self.rx.borrow())
    }

    /// Wait for the connection to be established
    ///
    /// Returns an owned snapshot. If the request drops its connection metadata sender before
    /// successfully connecting (for example after DNS resolution fails), the snapshot is `None`.
    pub async fn wait_for_connection_metadata(
        &mut self,
    ) -> impl Deref<Target = Option<Connected>> + use<> {
        if self.rx.borrow().is_none() {
            let _ = self.rx.changed().await;
        }
        self.connection_metadata()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn snapshot_outlives_capture_and_does_not_block_publish() {
        let (tx, mut capture) = CaptureConnection::new();
        let before_connect = capture.connection_metadata();
        let (done, published) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            tx.set(&Connected::new().negotiated_h2());
            done.send(()).unwrap();
        });

        // Drop the snapshot before asserting to release an old implementation's
        // read lock if it blocked the producer.
        let result = published.recv_timeout(std::time::Duration::from_secs(2));
        assert!(before_connect.is_none());
        drop(before_connect);
        producer.join().unwrap();
        result.unwrap();

        let connected = capture.wait_for_connection_metadata().await;
        drop(capture);
        assert!(connected.as_ref().unwrap().is_negotiated_h2());
    }

    #[tokio::test]
    async fn wait_returns_none_when_request_drops_without_connecting() {
        let mut request = Request::new(());
        let mut capture = capture_connection(&mut request);
        drop(request);
        assert!(capture.wait_for_connection_metadata().await.is_none());
    }
}


