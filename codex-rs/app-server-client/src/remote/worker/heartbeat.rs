//! Owns detecting a remote peer that no longer answers pings.

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::time::Duration;

use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;

use super::RemotePeer;
use super::WorkerExit;
use super::writer::RemoteWriteMessage;
use super::writer::queue_remote_frame;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const HEARTBEAT_PONG_TIMEOUT: Duration = Duration::from_secs(30);

type PingReceipt = Result<IoResult<()>, oneshot::error::RecvError>;

pub(super) struct Heartbeat {
    pub(super) deadline: tokio::time::Instant,
    sequence: u64,
    pending_ping: Option<Vec<u8>>,
    pending_ping_write: Option<oneshot::Receiver<IoResult<()>>>,
}

impl Heartbeat {
    pub(super) fn start() -> Self {
        Self {
            deadline: tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
            sequence: 0,
            pending_ping: None,
            pending_ping_write: None,
        }
    }

    pub(super) fn pause(&mut self, closing: bool, can_read: bool) {
        if !can_read || closing {
            // Local event backpressure is not transport failure. A pong
            // cannot be observed while this coordinator pauses reads.
            self.pending_ping = None;
            self.pending_ping_write = None;
            self.deadline = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
        }
    }

    pub(super) fn write_pending(&self) -> bool {
        self.pending_ping_write.is_some()
    }

    /// Ping the peer when the deadline passes, unless it still owes a pong.
    pub(super) fn probe(&mut self, peer: &RemotePeer) -> Result<(), WorkerExit> {
        let RemotePeer { endpoint, writer_tx } = peer;
        if self.pending_ping.is_some() {
            return Err((ErrorKind::TimedOut, format!(
                "remote app server at `{endpoint}` did not acknowledge its transport heartbeat; connection retired"
            )));
        }
        // Do not treat a busy local writer queue as a dead peer.
        if writer_tx.capacity() == 0 {
            self.deadline = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
            return Ok(());
        }
        self.sequence = self.sequence.wrapping_add(1);
        let payload = self.sequence.to_be_bytes().to_vec();
        let (response_tx, response_rx) = oneshot::channel();
        if let Err(error) = queue_remote_frame(
            writer_tx,
            RemoteWriteMessage::Ping(payload.clone()),
            Some(response_tx),
        ) {
            return Err((error.kind(), error.to_string()));
        }
        self.pending_ping = Some(payload);
        self.pending_ping_write = Some(response_rx);
        Ok(())
    }

    pub(super) async fn write_receipt(&mut self) -> PingReceipt {
        match self.pending_ping_write.as_mut() {
            Some(receipt) => receipt.await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn ping_written(&mut self, receipt: PingReceipt) -> Result<(), WorkerExit> {
        self.pending_ping_write = None;
        match receipt {
            Ok(Ok(())) => {
                // Queueing is not a write receipt. Bound only the
                // remote acknowledgement wait after actual send.
                self.deadline = tokio::time::Instant::now() + HEARTBEAT_PONG_TIMEOUT;
            }
            result => {
                let error = match result {
                    Ok(Err(error)) => error,
                    _ => IoError::new(ErrorKind::BrokenPipe, "remote heartbeat writer closed"),
                };
                return Err((error.kind(), error.to_string()));
            }
        }
        Ok(())
    }

    pub(super) fn acknowledge(&mut self, frame: &Message) {
        let acknowledged = matches!(frame, Message::Pong(payload)
            if self.pending_ping.as_deref() == Some(payload.as_ref()));
        if acknowledged {
            self.pending_ping = None;
            self.pending_ping_write = None;
            self.deadline = tokio::time::Instant::now() + HEARTBEAT_INTERVAL;
        }
    }
}
