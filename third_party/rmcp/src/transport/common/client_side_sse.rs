use std::{
    pin::Pin,
    sync::Arc,
    task::{Poll, ready},
    time::Duration,
};

use bytes::Bytes;
use futures::{Stream, StreamExt, stream::BoxStream};
use sse_stream::{Error as SseError, Sse, SseStream};
use thiserror::Error;

use crate::model::ServerJsonRpcMessage;

pub type BoxedSseResponse = BoxStream<'static, Result<Sse, SseError>>;

#[derive(Debug, Error)]
#[error("invalid JSON-RPC message in SSE data")]
struct MalformedSseMessage(#[source] serde_json::Error);

fn is_message_event(event: &Sse) -> bool {
    matches!(event.event.as_deref(), None | Some("") | Some("message"))
}

pub(in crate::transport) fn decode_message_event(
    event: &Sse,
) -> Result<Option<ServerJsonRpcMessage>, SseError> {
    if !is_message_event(event) {
        return Ok(None);
    }
    // SEP-1699 uses empty data to prime a resume cursor without a message.
    let Some(data) = event.data.as_deref().filter(|data| !data.is_empty()) else {
        return Ok(None);
    };
    serde_json::from_str(data)
        .map(Some)
        .map_err(|error| SseError::Body(Box::new(MalformedSseMessage(error))))
}

pub(in crate::transport) fn is_malformed_message(error: &SseError) -> bool {
    matches!(error, SseError::Utf8Parse(_))
        || matches!(error, SseError::Body(error) if error.is::<MalformedSseMessage>())
}

/// Maximum raw size of one SSE event accepted from a remote server.
pub(crate) const DEFAULT_MAX_SSE_EVENT_SIZE: usize = 16 * 1024 * 1024;
/// Maximum ignored events or retry transitions to process in one consumer poll.
pub(in crate::transport) const SSE_POLL_BUDGET: usize = 64;

/// An SSE body error from a local event-size guard. Use this as the body error
/// (or as the payload of a body `std::io::Error`) in custom adapters to signal
/// a terminal failure rather than reconnecting.
#[derive(Debug, Error)]
#[error("SSE event exceeded the maximum size of {max_size} bytes")]
pub struct SseEventTooLarge {
    pub max_size: usize,
}

#[derive(Debug, Error)]
enum BoundedSseStreamError {
    #[error(transparent)]
    Source(Box<dyn std::error::Error + Send + Sync>),
    #[error("SSE event exceeded the maximum size of {max_size} bytes")]
    EventTooLarge { max_size: usize },
}

#[derive(Debug)]
struct SseEventSizeLimiter {
    max_size: usize,
    retained_size: usize,
    line_size: usize,
    line_is_comment: bool,
    previous_was_cr: bool,
    first_line_prefix: Option<[u8; 4]>,
}

impl SseEventSizeLimiter {
    fn new(max_size: usize) -> Self {
        Self {
            max_size,
            retained_size: 0,
            line_size: 0,
            line_is_comment: false,
            previous_was_cr: false,
            first_line_prefix: Some([0; 4]),
        }
    }

    /// On overflow, return the end of the last complete event in this chunk.
    fn observe(&mut self, chunk: &[u8]) -> Result<(), usize> {
        let mut completed = 0;
        for (index, &byte) in chunk.iter().enumerate() {
            if self.previous_was_cr {
                self.previous_was_cr = false;
                if byte == b'\n' {
                    continue;
                }
            }

            match byte {
                b'\r' | b'\n' => {
                    if self.finish_line().map_err(|()| completed)? {
                        completed = index + 1;
                    }
                    self.previous_was_cr = byte == b'\r';
                }
                _ => {
                    if self.line_size == 0 {
                        self.line_is_comment = byte == b':';
                    }
                    if let Some(prefix) = &mut self.first_line_prefix
                        && let Some(slot) = prefix.get_mut(self.line_size)
                    {
                        *slot = byte;
                    }
                    self.line_size = self.line_size.saturating_add(1);
                    self.check_limit().map_err(|()| completed)?;
                }
            }
        }
        Ok(())
    }

    fn finish_line(&mut self) -> Result<bool, ()> {
        // The parser strips the UTF-8 BOM only on the first line. Use the same
        // line classification, while still bounding the raw first-line bytes.
        let (blank, comment) = if let Some(prefix) = self.first_line_prefix.take() {
            let prefix = &prefix[..self.line_size.min(prefix.len())];
            let content = prefix.strip_prefix(b"\xef\xbb\xbf").unwrap_or(prefix);
            (content.is_empty(), content.first() == Some(&b':'))
        } else {
            (self.line_size == 0, self.line_is_comment)
        };
        if blank {
            self.retained_size = 0;
        } else if !comment {
            // The SSE parser inserts a newline when joining multiple data fields.
            self.retained_size = self
                .retained_size
                .saturating_add(self.line_size)
                .saturating_add(1);
        }
        self.line_size = 0;
        self.line_is_comment = false;
        self.check_limit().map(|()| blank)
    }

    fn check_limit(&self) -> Result<(), ()> {
        if self.retained_size.saturating_add(self.line_size) > self.max_size {
            Err(())
        } else {
            Ok(())
        }
    }
}

pin_project_lite::pin_project! {
    struct BoundedSseByteStream<S> {
        #[pin]
        inner: S,
        limiter: SseEventSizeLimiter,
        size_error_pending: bool,
        failed: bool,
    }
}

impl<S, E> Stream for BoundedSseByteStream<S>
where
    S: Stream<Item = Result<Bytes, E>>,
    E: std::error::Error + Send + Sync + 'static,
{
    type Item = Result<Bytes, BoundedSseStreamError>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if *this.failed {
            return Poll::Ready(None);
        }

        if *this.size_error_pending {
            *this.failed = true;
            return Poll::Ready(Some(Err(BoundedSseStreamError::EventTooLarge {
                max_size: this.limiter.max_size,
            })));
        }

        match ready!(this.inner.as_mut().poll_next(cx)) {
            Some(Ok(chunk)) => match this.limiter.observe(&chunk) {
                Ok(()) => Poll::Ready(Some(Ok(chunk))),
                Err(0) => {
                    *this.failed = true;
                    Poll::Ready(Some(Err(BoundedSseStreamError::EventTooLarge {
                        max_size: this.limiter.max_size,
                    })))
                }
                Err(completed) => {
                    // Let the parser emit already complete events before
                    // surfacing the size error, regardless of body chunking.
                    *this.size_error_pending = true;
                    Poll::Ready(Some(Ok(chunk.slice(..completed))))
                }
            },
            Some(Err(error)) => {
                *this.failed = true;
                Poll::Ready(Some(Err(BoundedSseStreamError::Source(Box::new(error)))))
            }
            None => Poll::Ready(None),
        }
    }
}

pub(crate) fn bounded_sse_stream<S, E>(stream: S, max_event_size: usize) -> BoxedSseResponse
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    let stream = BoundedSseByteStream {
        inner: stream,
        limiter: SseEventSizeLimiter::new(max_event_size),
        size_error_pending: false,
        failed: false,
    };
    SseStream::from_bytes_stream(stream).boxed()
}

fn is_event_too_large_error(error: &SseError) -> bool {
    matches!(
        error,
        SseError::Body(error)
            if error.is::<SseEventTooLarge>()
                || error
                    .downcast_ref::<std::io::Error>()
                    .and_then(std::io::Error::get_ref)
                    .is_some_and(|inner| inner.is::<SseEventTooLarge>())
                || matches!(
                    error.downcast_ref::<BoundedSseStreamError>(),
                    Some(BoundedSseStreamError::EventTooLarge { .. })
                )
    )
}

pub trait SseRetryPolicy: std::fmt::Debug + Send + Sync {
    fn retry(&self, current_times: usize) -> Option<Duration>;
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FixedInterval {
    pub max_times: Option<usize>,
    pub duration: Duration,
}

impl SseRetryPolicy for FixedInterval {
    fn retry(&self, current_times: usize) -> Option<Duration> {
        if let Some(max_times) = self.max_times
            && current_times >= max_times
        {
            return None;
        }
        Some(self.duration)
    }
}

impl FixedInterval {
    pub const DEFAULT_MIN_DURATION: Duration = Duration::from_millis(1000);
}

impl Default for FixedInterval {
    fn default() -> Self {
        Self {
            max_times: None,
            duration: Self::DEFAULT_MIN_DURATION,
        }
    }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ExponentialBackoff {
    pub max_times: Option<usize>,
    pub base_duration: Duration,
    /// Optional upper bound on a single reconnect delay. `None` (the default) preserves the
    /// pre-existing unbounded doubling behavior. Once the multiplier saturates near the bit
    /// width that can still produce very long sleeps, so callers that need the client to
    /// actually reconnect can set `Some(...)` to clamp the delay.
    pub max_delay: Option<Duration>,
}

impl ExponentialBackoff {
    pub const DEFAULT_DURATION: Duration = Duration::from_millis(1000);
}

impl Default for ExponentialBackoff {
    fn default() -> Self {
        Self {
            max_times: None,
            base_duration: Self::DEFAULT_DURATION,
            max_delay: None,
        }
    }
}

impl SseRetryPolicy for ExponentialBackoff {
    fn retry(&self, current_times: usize) -> Option<Duration> {
        if let Some(max_times) = self.max_times
            && current_times >= max_times
        {
            return None;
        }
        // `current_times` is unbounded when `max_times` is unset, so the exponent can reach
        // the bit width. Saturate the multiplier at `u32::MAX` and use saturating multiplication
        // for the base duration so the delay stays monotonic and panic-free instead of an
        // overflow panic (debug) or a wrapped-to-zero backoff (release).
        let multiplier = 2u32.saturating_pow(current_times.min(u32::BITS as usize) as u32);
        let delay = self.base_duration.saturating_mul(multiplier);
        Some(match self.max_delay {
            Some(max_delay) => delay.min(max_delay),
            None => delay,
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct NeverRetry;

impl SseRetryPolicy for NeverRetry {
    fn retry(&self, _current_times: usize) -> Option<Duration> {
        None
    }
}

#[derive(Debug, Default)]
pub struct NeverReconnect<E> {
    error: Option<E>,
}

impl<E: std::error::Error + Send> SseStreamReconnect for NeverReconnect<E> {
    type Error = E;
    type Future = futures::future::Ready<Result<BoxedSseResponse, Self::Error>>;
    fn retry_connection(&mut self, _last_event_id: Option<&str>) -> Self::Future {
        futures::future::ready(Err(self.error.take().expect("should not be called again")))
    }
}

/// Controls whether an SSE reconnection failure should follow the retry policy or stop.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ReconnectErrorDisposition {
    Retry,
    Terminate,
}

/// Abstraction for SSE reconnection logic. Implementors can hook into
/// [`handle_control_event`](Self::handle_control_event) to consume control
/// frames (e.g. `event: endpoint`) that arrive when a server restarts an SSE
/// stream. The default implementation is a no-op, keeping existing behaviour
/// intact.
pub(crate) trait SseStreamReconnect {
    type Error: std::error::Error;
    type Future: Future<Output = Result<BoxedSseResponse, Self::Error>> + Send;
    fn retry_connection(&mut self, last_event_id: Option<&str>) -> Self::Future;
    fn classify_reconnect_error(&self, _error: &Self::Error) -> ReconnectErrorDisposition {
        ReconnectErrorDisposition::Retry
    }
    /// A transient reconnection failure may impose a one-attempt delay floor.
    /// The local policy still decides whether another attempt is allowed.
    fn reconnect_retry_after(&self, _error: &Self::Error) -> Option<Duration> {
        None
    }
    fn handle_control_event(&mut self, _event: &Sse) -> Result<(), Self::Error> {
        Ok(())
    }
    fn handle_stream_error(
        &mut self,
        error: &(dyn std::error::Error + 'static),
        last_event_id: Option<&str>,
    ) {
        if let Some(id) = last_event_id {
            tracing::warn!(%id, "sse stream error: {error}");
        } else {
            tracing::warn!("sse stream error: {error}");
        }
    }
    fn map_fatal_stream_error(&mut self, error: SseError) -> Option<Self::Error> {
        tracing::warn!("fatal sse stream error: {error}");
        None
    }
}

pin_project_lite::pin_project! {
    pub(crate) struct SseAutoReconnectStream<R>
    where R: SseStreamReconnect
     {
        retry_policy: Arc<dyn SseRetryPolicy>,
        reconnect_only_after_event_id: bool,
        last_event_id: Option<String>,
        server_retry_interval: Option<Duration>,
        // Attempts since the last delivered JSON-RPC message, not just failed
        // handshakes. A connection that closes immediately is not progress.
        retry_times: usize,
        connector: R,
        #[pin]
        state: SseAutoReconnectStreamState<R::Future>,
    }
}

impl<R: SseStreamReconnect> SseAutoReconnectStream<R> {
    pub fn new(
        stream: BoxedSseResponse,
        connector: R,
        retry_policy: Arc<dyn SseRetryPolicy>,
    ) -> Self {
        Self {
            retry_policy,
            reconnect_only_after_event_id: false,
            last_event_id: None,
            server_retry_interval: None,
            retry_times: 0,
            connector,
            state: SseAutoReconnectStreamState::Connected { stream },
        }
    }

    /// Connect the standalone stream immediately; use the same backoff and
    /// terminal error policy as a reconnect if the first connection fails.
    #[cfg(feature = "transport-streamable-http-client")]
    pub fn connect(mut connector: R, retry_policy: Arc<dyn SseRetryPolicy>) -> Self {
        let retrying = connector.retry_connection(None);
        Self {
            retry_policy,
            reconnect_only_after_event_id: false,
            last_event_id: None,
            server_retry_interval: None,
            retry_times: 0,
            connector,
            state: SseAutoReconnectStreamState::Retrying { retrying },
        }
    }

    pub fn new_after_event_id(
        stream: BoxedSseResponse,
        connector: R,
        retry_policy: Arc<dyn SseRetryPolicy>,
    ) -> Self {
        Self {
            retry_policy,
            reconnect_only_after_event_id: true,
            last_event_id: None,
            server_retry_interval: None,
            retry_times: 0,
            connector,
            state: SseAutoReconnectStreamState::Connected { stream },
        }
    }
}

impl<E: std::error::Error + Send> SseAutoReconnectStream<NeverReconnect<E>> {
    #[allow(dead_code)]
    pub(crate) fn never_reconnect(stream: BoxedSseResponse, error_when_reconnect: E) -> Self {
        Self {
            retry_policy: Arc::new(NeverRetry),
            reconnect_only_after_event_id: false,
            last_event_id: None,
            server_retry_interval: None,
            retry_times: 0,
            connector: NeverReconnect {
                error: Some(error_when_reconnect),
            },
            state: SseAutoReconnectStreamState::Connected { stream },
        }
    }
}

pin_project_lite::pin_project! {
    #[project = SseAutoReconnectStreamStateProj]
    #[non_exhaustive]
    pub enum SseAutoReconnectStreamState<F> {
        Connected {
            #[pin]
            stream: BoxedSseResponse,
        },
        Retrying {
            #[pin]
            retrying: F,
        },
        WaitingNextRetry {
            #[pin]
            sleep: tokio::time::Sleep,
        },
        Terminated,
    }
}

impl<R> Stream for SseAutoReconnectStream<R>
where
    R: SseStreamReconnect,
{
    type Item = Result<ServerJsonRpcMessage, R::Error>;
    fn poll_next(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        // Skipped frames and immediately ready reconnections must not
        // monopolize the executor while looking for the next message.
        for _ in 0..SSE_POLL_BUDGET {
            let mut this = self.as_mut().project();
            let next_retry_delay = || {
                this.retry_policy.retry(*this.retry_times).map(|interval| {
                    match *this.server_retry_interval {
                        Some(server_interval) if *this.retry_times == 0 => server_interval,
                        Some(server_interval) => server_interval.max(interval),
                        None => interval,
                    }
                })
            };
            let state = this.state.as_mut().project();
            let next_state = match state {
                SseAutoReconnectStreamStateProj::Connected { stream } => {
                    match ready!(stream.poll_next(cx)) {
                        Some(Ok(sse)) => {
                            let message = match decode_message_event(&sse) {
                                Ok(message) => message,
                                Err(error) => {
                                    // Do not commit this cursor or resume after a protocol failure.
                                    this.state.set(SseAutoReconnectStreamState::Terminated);
                                    return Poll::Ready(
                                        this.connector.map_fatal_stream_error(error).map(Err),
                                    );
                                }
                            };
                            if let Some(new_server_retry) = sse.retry {
                                *this.server_retry_interval =
                                    Some(Duration::from_millis(new_server_retry));
                            }
                            if let Some(ref event_id) = sse.id {
                                *this.last_event_id =
                                    (!event_id.is_empty()).then(|| event_id.clone());
                            }
                            // Only treat blank/`message` events as JSON-RPC payloads.
                            // Other control frames (endpoint, ping, etc.) are passed to
                            // the reconnection handler.
                            if !is_message_event(&sse) {
                                match this.connector.handle_control_event(&sse) {
                                    Ok(()) => continue,
                                    Err(e) => {
                                        this.state.set(SseAutoReconnectStreamState::Terminated);
                                        return Poll::Ready(Some(Err(e)));
                                    }
                                }
                            }
                            if let Some(message) = message {
                                *this.retry_times = 0;
                                return Poll::Ready(Some(Ok(message)));
                            }
                            continue;
                        }
                        Some(Err(e)) => {
                            let can_retry = !is_event_too_large_error(&e)
                                && !is_malformed_message(&e)
                                && (!*this.reconnect_only_after_event_id
                                    || this.last_event_id.is_some());
                            let Some(interval) = can_retry.then(next_retry_delay).flatten() else {
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(
                                    this.connector.map_fatal_stream_error(e).map(Err),
                                );
                            };
                            this.connector
                                .handle_stream_error(&e, this.last_event_id.as_deref());
                            SseAutoReconnectStreamState::WaitingNextRetry {
                                sleep: tokio::time::sleep(interval),
                            }
                        }
                        None => {
                            if *this.reconnect_only_after_event_id && this.last_event_id.is_none() {
                                tracing::debug!(
                                    "sse response ended without an event ID; cannot resume"
                                );
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(None);
                            }
                            // Per SEP-1699, a graceful stream close is reconnectable.
                            let Some(interval) = next_retry_delay() else {
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(None);
                            };
                            tracing::debug!(?interval, "sse stream ended gracefully, reconnecting");
                            SseAutoReconnectStreamState::WaitingNextRetry {
                                sleep: tokio::time::sleep(interval),
                            }
                        }
                    }
                }
                SseAutoReconnectStreamStateProj::Retrying { retrying } => {
                    match ready!(retrying.poll(cx)) {
                        Ok(new_stream) => {
                            SseAutoReconnectStreamState::Connected { stream: new_stream }
                        }
                        Err(e) => {
                            tracing::debug!("retry sse stream error: {e}");
                            if let ReconnectErrorDisposition::Retry =
                                this.connector.classify_reconnect_error(&e)
                                && let Some(interval) = next_retry_delay()
                            {
                                let retry_after = this.connector.reconnect_retry_after(&e);
                                let minimum = retry_after.unwrap_or_default();
                                let selected = interval.max(minimum);
                                let Some(deadline) =
                                    tokio::time::Instant::now().checked_add(selected)
                                else {
                                    this.state.set(SseAutoReconnectStreamState::Terminated);
                                    return Poll::Ready(Some(Err(e)));
                                };
                                tracing::debug!(
                                    delay = ?selected,
                                    delay_source = if minimum > interval {
                                        "http_retry_after"
                                    } else {
                                        "sse_or_local_policy"
                                    },
                                    "waiting before reconnecting SSE"
                                );
                                SseAutoReconnectStreamState::WaitingNextRetry {
                                    sleep: tokio::time::sleep_until(deadline),
                                }
                            } else {
                                this.state.set(SseAutoReconnectStreamState::Terminated);
                                return Poll::Ready(Some(Err(e)));
                            }
                        }
                    }
                }
                SseAutoReconnectStreamStateProj::WaitingNextRetry { sleep } => {
                    ready!(sleep.poll(cx));
                    *this.retry_times = this.retry_times.saturating_add(1);
                    let retrying = this
                        .connector
                        .retry_connection(this.last_event_id.as_deref());
                    SseAutoReconnectStreamState::Retrying { retrying }
                }
                SseAutoReconnectStreamStateProj::Terminated => {
                    return Poll::Ready(None);
                }
            };
            // update the state
            this.state.set(next_state);
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}
