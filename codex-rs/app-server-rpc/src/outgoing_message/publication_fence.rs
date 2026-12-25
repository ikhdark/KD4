//! Owns proof that a message reached its route's writer.

use std::time::Instant;

use tokio::sync::oneshot;

use super::OutgoingMessageSender;

#[derive(Debug)]
pub struct OutgoingWriteReceipt {
    /// Transport delivery boundary, not client receipt. Remote control normally
    /// reports a local flush, with relay acknowledgment as a fallback if the
    /// socket writer exits before settling an acknowledged frame.
    pub writer: oneshot::Sender<Instant>,
    pub filtered: Option<oneshot::Sender<()>>,
}

impl From<oneshot::Sender<Instant>> for OutgoingWriteReceipt {
    fn from(writer: oneshot::Sender<Instant>) -> Self {
        Self {
            writer,
            filtered: None,
        }
    }
}

/// Publication on the route that can race a response or notification on the
/// other lane. A shared FIFO needs only successful enqueue.
pub struct RoutePublicationFence {
    writer: Option<oneshot::Receiver<Instant>>,
    filtered: Option<oneshot::Receiver<()>>,
}

impl RoutePublicationFence {
    /// The operation owner bounds this wait and decides how to fail its route.
    pub async fn wait(self) -> bool {
        let Some(mut writer) = self.writer else {
            return true;
        };
        if let Some(filtered) = self.filtered {
            tokio::select! {
                biased;
                result = filtered => {
                    if result.is_ok() {
                        return true;
                    }
                    // The normal forwarding path drops the filter sender.
                }
                result = &mut writer => return result.is_ok(),
            }
        }
        writer.await.is_ok()
    }
}

impl OutgoingMessageSender {
    pub(super) fn publication_fence(
        &self,
        allow_filtering: bool,
    ) -> (Option<OutgoingWriteReceipt>, RoutePublicationFence) {
        if !self.has_separate_notification_lane() {
            return (None, RoutePublicationFence { writer: None, filtered: None });
        }
        let (writer, writer_rx) = oneshot::channel();
        let (filtered, filtered_rx) = if allow_filtering {
            let (tx, rx) = oneshot::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        (
            Some(OutgoingWriteReceipt { writer, filtered }),
            RoutePublicationFence {
                writer: Some(writer_rx),
                filtered: filtered_rx,
            },
        )
    }
}
