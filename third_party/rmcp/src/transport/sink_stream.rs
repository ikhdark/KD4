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
#[derive(Default)]
pub(super) struct SendOrder {
    waiting: Arc<SyncMutex<VecDeque<Arc<Semaphore>>>>,
    pub(super) closed: CancellationToken,
}

pub(super) struct SendTurn {
    waiting: Arc<SyncMutex<VecDeque<Arc<Semaphore>>>>,
    ready: Arc<Semaphore>,
}

impl SendOrder {
    pub(super) fn enqueue(&self) -> SendTurn {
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
    pub(super) async fn wait(&self) {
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
    #[error(transparent)]
    Sink(#[from] E),
}

pub struct SinkStreamTransport<Si, St> {
    stream: St,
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
                    sink.send(item).await.map_err(SinkStreamError::Sink)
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
        let result = sink.close().await;
        write.take();
        result.map_err(SinkStreamError::Sink)
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;
    use crate::RoleServer;
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };

    struct CloseProbe {
        closed: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Sink<TxJsonRpcMessage<RoleServer>> for CloseProbe {
        type Error = io::Error;
        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn start_send(self: Pin<&mut Self>, _: TxJsonRpcMessage<RoleServer>) -> io::Result<()> {
            Ok(())
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
            Poll::Ready(Err(io::Error::other("closing failed")))
        }
    }

    #[tokio::test]
    async fn sink_close_is_driven_reports_errors_and_rejects_new_sends() {
        let closed = Default::default();
        let mut transport = SinkStreamTransport::new(
            CloseProbe {
                closed: Arc::clone(&closed),
            },
            futures::stream::pending::<RxJsonRpcMessage<RoleServer>>(),
        );
        let message: TxJsonRpcMessage<RoleServer> = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0", "id": 3, "method": "ping",
        }))
        .unwrap();
        Transport::<RoleServer>::send(&mut transport, message.clone()).await.unwrap();
        assert!(
            matches!(Transport::<RoleServer>::close(&mut transport).await, Err(SinkStreamError::Sink(error)) if error.to_string() == "closing failed")
        );
        assert!(closed.load(std::sync::atomic::Ordering::SeqCst));
        assert!(matches!(
            Transport::<RoleServer>::send(&mut transport, message).await,
            Err(SinkStreamError::Closed)
        ));
        Transport::<RoleServer>::close(&mut transport).await.unwrap();
    }

    #[tokio::test]
    async fn dropping_middle_ticket_never_releases_successor_early() {
        let order = SendOrder::default();
        let first = order.enqueue();
        let middle = order.enqueue();
        let last = order.enqueue();
        drop(middle);
        let mut wait = Box::pin(last.wait());
        assert!(futures::poll!(wait.as_mut()).is_pending());
        first.wait().await;
        drop(first);
        wait.await;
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
