use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
};

use h3::quic::StreamId;

/// Completes when Quinn observes the peer stopping the stream, acknowledging
/// all data on a finished stream, or losing the connection.
pub type Stopped = Pin<
    Box<dyn Future<Output = Result<Option<quinn::VarInt>, quinn::StoppedError>> + Send + Sync>,
>;

/// Stop notifications for locally opened bidirectional streams on one
/// connection. It does not spawn tasks or own any stream.
#[derive(Clone, Default)]
pub struct StreamStops(Arc<Mutex<HashMap<StreamId, Stopped>>>);

impl StreamStops {
    /// Take the notification for an already opened stream. A notification can
    /// only be taken once and is discarded if its send half drops first.
    pub fn take(&self, id: StreamId) -> Option<Stopped> {
        self.0.lock().unwrap().remove(&id)
    }

    pub(crate) fn register(&self, stream: &quinn::SendStream) -> StopRegistration {
        let id = StreamId::try_from(u64::from(stream.id())).expect("valid QUIC stream ID");
        self.0.lock().unwrap().insert(id, Box::pin(stream.stopped()));
        StopRegistration {
            stops: self.clone(),
            id,
        }
    }
}

pub(crate) struct StopRegistration {
    stops: StreamStops,
    id: StreamId,
}

impl Drop for StopRegistration {
    fn drop(&mut self) {
        // IDs are never reused within this connection. This also handles
        // caller cancellation before HTTP headers have been sent.
        self.stops.take(self.id);
    }
}
