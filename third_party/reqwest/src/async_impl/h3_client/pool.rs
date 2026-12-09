use super::{connect::H3Connection, H3PeerAddr};
use crate::{async_impl::body::ResponseBody, error, Body};
use bytes::{Buf, Bytes};
use h3::{
    client::{RequestStream, SendRequest},
    error::{Code, StreamError},
    ConnectionState,
};
use h3_quinn::{BidiStream, OpenStreams, RecvStream, SendStream, Stopped, StreamStops};
use http::{
    header::{HeaderMap, CONTENT_LENGTH},
    uri::{Authority, Scheme},
    Method, Request, Response, StatusCode, Uri,
};
use http_body::{Body as _, Frame, SizeHint};
use std::{
    collections::HashMap,
    future::{self, Future},
    io,
    pin::Pin,
    sync::{Arc, Mutex, Weak},
    task::{Context, Poll},
    time::Duration,
};
use sync_wrapper::SyncWrapper;
use tokio::{
    sync::{oneshot, watch, Notify},
    time::Instant,
};

pub(super) type Key = (Scheme, Authority);
type BoxError = error::BoxError;
type Bidi = RequestStream<BidiStream<Bytes>, Bytes>;
type SendHalf = RequestStream<SendStream<Bytes>, Bytes>;
type RecvHalf = RequestStream<RecvStream, Bytes>;

#[derive(Clone)]
pub(super) struct Pool {
    inner: Arc<Mutex<PoolInner>>,
    timeout: Option<Duration>,
    reuse: bool,
    max_idle_origins: usize,
}

#[derive(Default)]
struct PoolInner {
    connecting: HashMap<Key, watch::Sender<ConnectStatus>>,
    open: HashMap<Key, Arc<Entry>>,
}

type ConnectStatus = Option<Result<(), SharedConnectError>>;

#[derive(Clone, Debug)]
pub(super) struct SharedConnectError(Arc<dyn std::error::Error + Send + Sync>);

impl From<BoxError> for SharedConnectError {
    fn from(err: BoxError) -> Self {
        Self(Arc::from(err))
    }
}

impl std::fmt::Display for SharedConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for SharedConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

pub(super) enum Acquire {
    Ready(PoolClient),
    Wait(watch::Receiver<ConnectStatus>),
    Connect(Option<ConnectingLock>),
}

pub(super) struct ConnectingLock {
    key: Key,
    pool: Arc<Mutex<PoolInner>>,
    finished: bool,
}

impl ConnectingLock {
    pub(super) fn fail(mut self, err: SharedConnectError) {
        self.finished = true;
        if let Some(notifier) = self.pool.lock().unwrap().connecting.remove(&self.key) {
            let _ = notifier.send(Some(Err(err)));
        }
    }
}

impl Drop for ConnectingLock {
    fn drop(&mut self) {
        if !self.finished {
            // No result means the leader was cancelled, not that the
            // handshake failed. A surviving waiter can acquire leadership.
            self.pool.lock().unwrap().connecting.remove(&self.key);
        }
    }
}

impl Pool {
    pub(super) fn new(timeout: Option<Duration>, reuse: bool, max_idle_origins: usize) -> Self {
        Self {
            inner: Arc::default(),
            timeout,
            reuse: reuse && max_idle_origins != 0,
            max_idle_origins,
        }
    }

    pub(super) fn acquire(&self, key: &Key) -> Acquire {
        if !self.reuse {
            return Acquire::Connect(None);
        }
        // Select an active connection or reserve establishment under one lock.
        let mut inner = self.inner.lock().unwrap();
        if let Some(entry) = inner.open.get(key) {
            if let Some(client) = entry.checkout(self.timeout) {
                return Acquire::Ready(client);
            }
            inner.open.remove(key);
        }
        if let Some(notifier) = inner.connecting.get(key) {
            return Acquire::Wait(notifier.subscribe());
        }
        let (tx, _) = watch::channel(None);
        inner.connecting.insert(key.clone(), tx);
        Acquire::Connect(Some(ConnectingLock {
            key: key.clone(),
            pool: self.inner.clone(),
            finished: false,
        }))
    }

    pub(super) fn connected(
        &self,
        lock: Option<ConnectingLock>,
        connection: H3Connection,
    ) -> PoolClient {
        let H3Connection {
            mut driver,
            sender,
            quinn,
            tls_info,
            stream_stops,
        } = connection;
        let entry = Arc::new(Entry {
            sender: Mutex::new(sender),
            activity: Mutex::new(Activity {
                active: 1,
                last_release: Instant::now(),
            }),
            idle: Arc::new(Notify::new()),
            quinn,
            tls_info,
            stream_stops,
        });
        let client = PoolClient(Arc::new(Lease {
            entry: entry.clone(),
        }));

        if let Some(mut lock) = lock {
            let mut inner = self.inner.lock().unwrap();
            let notifier = inner.connecting.remove(&lock.key).expect("connecting lock");
            lock.finished = true;
            // Existing entries (including active streams) retain their slot. A
            // new origin at capacity is served directly without retaining it.
            let cached = inner.open.len() < self.max_idle_origins;
            if cached {
                inner.open.insert(lock.key.clone(), entry.clone());
                let _ = notifier.send(Some(Ok(())));
            }
            drop(inner);
            // Closing the watch without a result makes waiters reacquire.
            drop(notifier);
            let key = lock.key.clone();
            let pool = Arc::downgrade(&self.inner);
            let expected = Arc::downgrade(&entry);
            let idle = entry.idle.clone();
            let timeout = self.timeout;
            tokio::spawn(async move {
                let mut draining = false;
                let driver_future = future::poll_fn(|cx| {
                    let result = driver.poll_close(cx);
                    if !draining && driver.is_closing() {
                        draining = true;
                        remove_matching(&pool, &key, &expected);
                    }
                    result
                });
                tokio::pin!(driver_future);
                let result = if let Some(timeout) = timeout.filter(|_| cached) {
                    tokio::select! {
                        result = &mut driver_future => result,
                        () = evict_when_idle(&pool, &key, &expected, &idle, timeout) => {
                            driver_future.await
                        }
                    }
                } else {
                    driver_future.await
                };
                log::trace!("HTTP/3 connection driver closed: {result:?}");
                remove_matching(&pool, &key, &expected);
            });
        } else {
            tokio::spawn(async move {
                let result = future::poll_fn(|cx| driver.poll_close(cx)).await;
                log::trace!("unpooled HTTP/3 connection driver closed: {result:?}");
            });
        }
        client
    }

    pub(super) fn discard(&self, key: &Key, client: &PoolClient) {
        remove_matching(
            &Arc::downgrade(&self.inner),
            key,
            &Arc::downgrade(&client.0.entry),
        );
    }
}

fn remove_matching(pool: &Weak<Mutex<PoolInner>>, key: &Key, expected: &Weak<Entry>) {
    if let Some(pool) = pool.upgrade() {
        let mut inner = pool.lock().unwrap();
        if inner
            .open
            .get(key)
            .is_some_and(|entry| std::ptr::eq(Arc::as_ptr(entry), expected.as_ptr()))
        {
            inner.open.remove(key);
        }
    }
}

async fn evict_when_idle(
    pool: &Weak<Mutex<PoolInner>>,
    key: &Key,
    expected: &Weak<Entry>,
    idle: &Notify,
    timeout: Duration,
) {
    let mut reported_overflow = false;
    loop {
        let deadline = {
            let (Some(pool), Some(expected)) = (pool.upgrade(), expected.upgrade()) else {
                return;
            };
            let mut inner = pool.lock().unwrap();
            let Some(entry) = inner
                .open
                .get(key)
                .filter(|entry| Arc::ptr_eq(entry, &expected))
            else {
                return;
            };
            let state = entry.activity.lock().unwrap();
            if state.active == 0 {
                let deadline = state.last_release.checked_add(timeout);
                if deadline.is_none() && !reported_overflow {
                    log::warn!("HTTP/3 pool idle deadline became unrepresentable; waiting for activity");
                    reported_overflow = true;
                }
                if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                    drop(state);
                    inner.open.remove(key);
                    return;
                }
                deadline
            } else {
                None
            }
        };

        match deadline {
            Some(deadline) => {
                tokio::select! {
                    () = tokio::time::sleep_until(deadline) => {}
                    () = idle.notified() => {}
                }
            }
            None => idle.notified().await,
        }
    }
}

struct Entry {
    sender: Mutex<SendRequest<OpenStreams, Bytes>>,
    activity: Mutex<Activity>,
    idle: Arc<Notify>,
    quinn: quinn::Connection,
    tls_info: Option<crate::tls::TlsInfo>,
    stream_stops: StreamStops,
}

struct Activity {
    active: usize,
    last_release: Instant,
}

impl Entry {
    fn checkout(self: &Arc<Self>, timeout: Option<Duration>) -> Option<PoolClient> {
        let mut state = self.activity.lock().unwrap();
        let sender = self.sender.lock().unwrap();
        if sender.is_closing()
            || sender.get_conn_error().is_some()
            || (state.active == 0
                && timeout.is_some_and(|timeout| state.last_release.elapsed() >= timeout))
        {
            return None;
        }
        state.active += 1;
        Some(PoolClient(Arc::new(Lease {
            entry: self.clone(),
        })))
    }
}

struct Lease {
    entry: Arc<Entry>,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = self.entry.activity.lock().unwrap();
        state.active -= 1;
        if state.active == 0 {
            state.last_release = Instant::now();
            self.entry.idle.notify_one();
        }
    }
}

/// The upload and receive halves hold this lease independently.
#[derive(Clone)]
pub(super) struct PoolClient(Arc<Lease>);

impl PoolClient {
    pub(super) async fn open(&self, request: Request<()>) -> Result<Bidi, StreamError> {
        let mut sender = self.0.entry.sender.lock().unwrap().clone();
        sender.send_request(request).await
    }

    pub(super) async fn exchange(
        self,
        stream: Bidi,
        method: Method,
        body: Body,
    ) -> Result<Response<ResponseBody>, BoxError> {
        let stopped = self.0.entry.stream_stops.take(stream.id()).ok_or_else(|| {
            io::Error::other("HTTP/3 request stream stop notification is missing")
        })?;
        let (send, recv) = stream.split();
        let mut recv = ReceiveGuard(Some(recv));
        let mut upload = Upload::spawn(send, body, self.clone(), stopped);
        let mut response = tokio::select! {
            biased;
            Err(err) = upload.wait() => return Err(err),
            response = async {
                loop {
                    let response = recv.stream().recv_response().await.map_err(request_stream_error)?;
                    if !response.status().is_informational() {
                        break Ok::<_, BoxError>(response);
                    }
                    if response.status() == StatusCode::SWITCHING_PROTOCOLS {
                        break Err(invalid_message("HTTP/3 cannot switch protocols").into());
                    }
                }
            } => response?,
        };
        let remaining = body_length(&method, response.status(), response.headers())?;
        response
            .extensions_mut()
            .insert(H3PeerAddr(self.0.entry.quinn.remote_address()));
        if let Some(info) = &self.0.entry.tls_info {
            response.extensions_mut().insert(info.clone());
        }
        let incoming = Incoming {
            recv: SyncWrapper::new(recv),
            recv_pending: false,
            remaining,
            phase: Phase::Data,
            upload: Some(upload),
            lease: Some(self),
        };
        Ok(response.map(|_| crate::async_impl::body::boxed(incoming)))
    }
}

struct ReceiveGuard(Option<RecvHalf>);

impl ReceiveGuard {
    fn stream(&mut self) -> &mut RecvHalf {
        self.0.as_mut().expect("receive stream still active")
    }
}

// On drop, Quinn stops the receive stream even if a read is pending in
// h3-quinn. Calling h3-quinn's explicit stop_sending after a pending poll
// instead would panic: the read future temporarily owns the stream.

struct SendGuard(Option<SendHalf>);

impl Drop for SendGuard {
    fn drop(&mut self) {
        if let Some(stream) = &mut self.0 {
            // Quinn's default drop sends a normal FIN, even if the local
            // producer did not finish.
            stream.stop_stream(Code::H3_REQUEST_CANCELLED);
        }
    }
}

struct Upload {
    _cancel: oneshot::Sender<()>,
    result: Option<oneshot::Receiver<Result<(), BoxError>>>,
}

impl Upload {
    fn spawn(send: SendHalf, body: Body, lease: PoolClient, stopped: Stopped) -> Self {
        let (cancel, mut cancelled) = oneshot::channel();
        let (result_tx, result) = oneshot::channel();
        let mut guarded = SendGuard(Some(send));
        tokio::spawn(async move {
            let _lease = lease;
            let result = tokio::select! {
                biased;
                _ = &mut cancelled => return,
                // STOP_SENDING is delivered by Quinn even when the body
                // producer has no next frame and never wakes its task.
                outcome = stopped => match outcome {
                    Ok(None) => Ok(()),
                    Ok(Some(code)) => finish_upload(Err(StreamError::RemoteTerminate {
                        code: Code::from(code.into_inner()),
                    })),
                    Err(err) => Err(err.into()),
                },
                result = upload_body(guarded.0.as_mut().expect("send stream"), body) => result,
            };
            if result.is_ok() {
                guarded.0.take();
            }
            // Do the reset before waking the caller about a producer error.
            drop(guarded);
            let _ = result_tx.send(result);
        });
        Self {
            _cancel: cancel,
            result: Some(result),
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        let Some(rx) = &mut self.result else {
            return Poll::Ready(Ok(()));
        };
        let result = futures_core::ready!(Pin::new(rx).poll(cx));
        self.result = None;
        Poll::Ready(result.unwrap_or_else(|err| Err(err.into())))
    }

    async fn wait(&mut self) -> Result<(), BoxError> {
        future::poll_fn(|cx| self.poll(cx)).await
    }
}

async fn upload_body(send: &mut SendHalf, mut body: Body) -> Result<(), BoxError> {
    async fn send_frames(send: &mut SendHalf, body: &mut Body) -> Result<(), BoxError> {
        while let Some(frame) = future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await {
            let network_result = match frame?.into_data() {
                Ok(data) => send.send_data(data).await,
                Err(frame) => {
                    if let Ok(trailers) = frame.into_trailers() {
                        let result = send.send_trailers(trailers).await;
                        if let Err(err) = result {
                            return finish_upload(Err(err));
                        }
                        break;
                    }
                    continue;
                }
            };
            if let Err(err) = network_result {
                return finish_upload(Err(err));
            }
        }
        finish_upload(send.finish().await)
    }
    send_frames(send, &mut body).await
}

fn finish_upload(result: Result<(), StreamError>) -> Result<(), BoxError> {
    match result {
        Err(StreamError::RemoteTerminate {
            code: Code::H3_NO_ERROR,
            ..
        }) => Ok(()),
        result => result.map_err(request_stream_error),
    }
}

#[derive(PartialEq, Eq)]
enum Phase {
    Data,
    Trailers,
    Done,
}

struct Incoming {
    recv: SyncWrapper<ReceiveGuard>,
    recv_pending: bool,
    remaining: Option<u64>,
    phase: Phase,
    upload: Option<Upload>,
    lease: Option<PoolClient>,
}

impl Incoming {
    fn complete(&mut self, graceful: bool) {
        self.phase = Phase::Done;
        self.remaining = Some(0);
        if let Some(mut stream) = self.recv.get_mut().0.take() {
            // A pending adapter read owns the Quinn stream; dropping it
            // stops reception safely. Send the explicit code when available.
            if !graceful && !self.recv_pending {
                stream.stop_sending(Code::H3_MESSAGE_ERROR);
            }
        }
        self.upload.take();
        self.lease.take();
    }

    fn fail(
        &mut self,
        err: impl Into<BoxError>,
    ) -> Poll<Option<Result<Frame<Bytes>, error::Error>>> {
        self.complete(false);
        Poll::Ready(Some(Err(error::body(err))))
    }
}

impl http_body::Body for Incoming {
    type Data = Bytes;
    type Error = error::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if let Some(upload) = &mut self.upload {
            match upload.poll(cx) {
                Poll::Ready(Err(err)) => return self.fail(err),
                Poll::Ready(Ok(())) => {
                    self.upload.take();
                }
                Poll::Pending => {}
            }
        }
        if self.phase == Phase::Data {
            let result = self.recv.get_mut().stream().poll_recv_data(cx);
            self.recv_pending = result.is_pending();
            match futures_core::ready!(result) {
                Ok(Some(mut data)) => {
                    let size = data.remaining();
                    if let Some(remaining) = &mut self.remaining {
                        let Some(left) = remaining.checked_sub(size as u64) else {
                            return self
                                .fail(invalid_message("HTTP/3 body exceeded Content-Length"));
                        };
                        *remaining = left;
                    }
                    return Poll::Ready(Some(Ok(Frame::data(data.copy_to_bytes(size)))));
                }
                Ok(None) => {
                    if self.remaining.is_some_and(|n| n != 0) {
                        return self
                            .fail(invalid_message("HTTP/3 body shorter than Content-Length"));
                    }
                    self.phase = Phase::Trailers;
                }
                Err(err) => return self.fail(err),
            }
        }
        if self.phase == Phase::Trailers {
            let result = self.recv.get_mut().stream().poll_recv_trailers(cx);
            self.recv_pending = result.is_pending();
            match futures_core::ready!(result) {
                Ok(trailers) => {
                    if trailers
                        .as_ref()
                        .is_some_and(|map| map.contains_key(CONTENT_LENGTH))
                    {
                        return self.fail(invalid_message("Content-Length in HTTP/3 trailers"));
                    }
                    self.complete(true);
                    return Poll::Ready(trailers.map(|map| Ok(Frame::trailers(map))));
                }
                Err(err) => return self.fail(err),
            }
        }
        Poll::Ready(None)
    }

    fn is_end_stream(&self) -> bool {
        self.phase == Phase::Done
    }

    fn size_hint(&self) -> SizeHint {
        self.remaining.map(SizeHint::with_exact).unwrap_or_default()
    }
}

fn invalid_message(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn body_length(
    method: &Method,
    status: StatusCode,
    headers: &HeaderMap,
) -> io::Result<Option<u64>> {
    if *method == Method::CONNECT && status.is_success() {
        return Ok(None); // Tunnel bytes are not a framed HTTP body.
    }
    let mut length = None;
    for value in headers.get_all(CONTENT_LENGTH) {
        for digits in value.as_bytes().split(|&b| b == b',') {
            let digits = digits.trim_ascii();
            let invalid = || invalid_message("invalid HTTP/3 Content-Length");
            if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                return Err(invalid());
            }
            let n = digits
                .iter()
                .try_fold(0u64, |n, &d| {
                    n.checked_mul(10)?.checked_add(u64::from(d - b'0'))
                })
                .ok_or_else(invalid)?;
            if length.is_some_and(|previous| previous != n) {
                return Err(invalid_message("conflicting HTTP/3 Content-Length"));
            }
            length = Some(n);
        }
    }
    if status == StatusCode::NO_CONTENT && length.is_some() {
        return Err(invalid_message("Content-Length on an HTTP/3 204 response"));
    }
    if status == StatusCode::RESET_CONTENT && length.is_some_and(|n| n != 0) {
        return Err(invalid_message(
            "nonzero Content-Length on an HTTP/3 205 response",
        ));
    }
    if *method == Method::HEAD
        || matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        return Ok(Some(0));
    }
    Ok(length)
}

pub(super) fn extract_domain(uri: &Uri) -> Result<Key, error::Error> {
    let scheme = uri
        .scheme()
        .ok_or_else(|| error::request("HTTP/3 request has no scheme"))?;
    let authority = uri
        .authority()
        .ok_or_else(|| error::request("HTTP/3 request has no authority"))?;
    if !matches!(scheme.as_str(), "https" | "h3") {
        return Err(error::request(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("HTTP/3 only supports 'https' or 'h3' schemes, got: {scheme}"),
        )));
    }
    Ok((scheme.clone(), authority.clone()))
}

pub(super) fn domain_as_uri((scheme, auth): Key) -> Uri {
    Uri::builder()
        .scheme(scheme)
        .authority(auth)
        .path_and_query("/")
        .build()
        .expect("domain is valid Uri")
}

// RFC 9114 §4.1.1: H3_REQUEST_REJECTED confirms the server performed no
// application processing. Preserve that fact and the original error, but
// only when it came from this HTTP/3 request stream (not from the body).
#[derive(Debug)]
pub(crate) struct RequestRejected(h3::error::StreamError);

impl std::fmt::Display for RequestRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for RequestRejected {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

pub(super) fn request_stream_error(err: h3::error::StreamError) -> BoxError {
    if matches!(
        err,
        h3::error::StreamError::RemoteTerminate {
            code: h3::error::Code::H3_REQUEST_REJECTED,
            ..
        }
    ) {
        Box::new(RequestRejected(err))
    } else {
        Box::new(err)
    }
}
