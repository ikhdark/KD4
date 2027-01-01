use std::{
    collections::VecDeque,
    sync::{Arc, Mutex as SyncMutex, PoisonError},
};

use futures::{Sink, SinkExt, Stream};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

use super::{IntoTransport, Transport};
use crate::service::{RxJsonRpcMessage, ServiceRole, TxJsonRpcMessage};

/// Register a write synchronously, before its future can be scheduled. Fairness
/// of the async writer mutex alone only orders the first polls, not send calls.
#[doc(hidden)]
#[derive(Default)]
pub struct SendOrder {
    waiting: Arc<SyncMutex<VecDeque<Arc<Semaphore>>>>,
    pub(super) closed: CancellationToken,
}

/// A reserved write. Dropping it releases the next turn, even before polling.
#[doc(hidden)]
#[must_use]
pub struct SendTurn {
    waiting: Arc<SyncMutex<VecDeque<Arc<Semaphore>>>>,
    ready: Arc<Semaphore>,
}

impl SendOrder {
    /// Call synchronously from Transport::send, before returning its future.
    pub fn enqueue(&self) -> SendTurn {
        let ready = Arc::new(Semaphore::new(0));
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if waiting.is_empty() {
            ready.close();
        }
        waiting.push_back(ready.clone());
        SendTurn {
            waiting: self.waiting.clone(),
            ready,
        }
    }
}

impl SendTurn {
    /// Wait for earlier writes, then hold this turn through the full frame.
    pub async fn wait(&self) {
        let _ = self.ready.acquire().await;
    }
}

impl Drop for SendTurn {
    fn drop(&mut self) {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = waiting
            .iter()
            .position(|item| Arc::ptr_eq(item, &self.ready))
        {
            waiting.remove(index);
            if index == 0
                && let Some(next) = waiting.front()
            {
                next.close();
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SinkStreamError<E> {
    #[error("Transport is closed")]
    Closed,
    #[error("Transport did not close in time")]
    CloseTimeout,
    #[error(transparent)]
    Sink(#[from] E),
}

/// How long `close` waits for a peer that stopped reading.
const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

pub struct SinkStreamTransport<Si, St> {
    stream: St,
    /// Taken by `close`, and on a sink error: a sink may panic when it is
    /// polled after a failure.
    sink: Arc<Mutex<Option<Si>>>,
    order: SendOrder,
}

impl<Si, St> SinkStreamTransport<Si, St> {
    pub fn new(sink: Si, stream: St) -> Self {
        Self {
            stream,
            sink: Arc::new(Mutex::new(Some(sink))),
            order: SendOrder::default(),
        }
    }
}

impl<Role: ServiceRole, Si, St> Transport<Role> for SinkStreamTransport<Si, St>
where
    St: Send + Stream<Item = RxJsonRpcMessage<Role>> + Unpin,
    Si: Send + Sink<TxJsonRpcMessage<Role>> + Unpin + 'static,
    Si::Error: std::error::Error + Send + Sync + 'static,
{
    type Error = SinkStreamError<Si::Error>;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<Role>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let lock = self.sink.clone();
        let turn = self.order.enqueue();
        let closed = self.order.closed.clone();
        async move {
            tokio::select! {
                biased;
                _ = closed.cancelled() => Err(SinkStreamError::Closed),
                result = async {
                    turn.wait().await;
                    let mut write = lock.lock().await;
                    let sink = write.as_mut().ok_or(SinkStreamError::Closed)?;
                    let result = sink.send(item).await;
                    if result.is_err() {
                        write.take();
                    }
                    result.map_err(SinkStreamError::Sink)
                } => result,
            }
        }
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<Role>>> {
        use futures::StreamExt;
        self.stream.next()
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.order.closed.cancel();
        let mut write = self.sink.lock().await;
        let Some(sink) = write.as_mut() else {
            return Ok(());
        };
        let result = tokio::time::timeout(CLOSE_TIMEOUT, sink.close()).await;
        write.take();
        match result {
            Ok(result) => result.map_err(SinkStreamError::Sink),
            Err(_) => Err(SinkStreamError::CloseTimeout),
        }
    }
}

#[non_exhaustive]
pub enum TransportAdapterSinkStream {}

impl<Role, Si, St> IntoTransport<Role, SinkStreamError<Si::Error>, TransportAdapterSinkStream>
    for (Si, St)
where
    Role: ServiceRole,
    Si: Send + Sink<TxJsonRpcMessage<Role>> + Unpin + 'static,
    St: Send + Stream<Item = RxJsonRpcMessage<Role>> + Unpin + 'static,
    Si::Error: std::error::Error + Send + Sync + 'static,
{
    fn into_transport(self) -> impl Transport<Role, Error = SinkStreamError<Si::Error>> + 'static {
        SinkStreamTransport::new(self.0, self.1)
    }
}

#[non_exhaustive]
pub enum TransportAdapterAsyncCombinedRW {}
impl<Role, S> IntoTransport<Role, SinkStreamError<S::Error>, TransportAdapterAsyncCombinedRW> for S
where
    Role: ServiceRole,
    S: Sink<TxJsonRpcMessage<Role>> + Stream<Item = RxJsonRpcMessage<Role>> + Send + 'static,
    S::Error: std::error::Error + Send + Sync + 'static,
{
    fn into_transport(self) -> impl Transport<Role, Error = SinkStreamError<S::Error>> + 'static {
        use futures::StreamExt;
        IntoTransport::<Role, SinkStreamError<S::Error>, TransportAdapterSinkStream>::into_transport(
            self.split(),
        )
    }
}
