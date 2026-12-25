//! WebSocket close classification and the ordered, bounded writer.

use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

use futures::Sink;
use futures::Stream;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Error as TungsteniteError;
use tokio_tungstenite::tungstenite::Message;

pub(super) enum RemoteRead {
    Frame(Result<Message, TungsteniteError>),
    LocalCloseAcknowledged,
}

/// Classify a peer close under the same split lock as the WebSocket's sink.
/// Marking it after `send().await` would race the peer response; marking it
/// when the command is queued would misclassify unsolicited closes.
pub(super) struct RemoteWebSocket<S> {
    pub(super) socket: WebSocketStream<S>,
    pub(super) local_close_started: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Sink<Message> for RemoteWebSocket<S> {
    type Error = TungsteniteError;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.socket).poll_ready(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, frame: Message) -> Result<(), Self::Error> {
        let close = matches!(&frame, Message::Close(_));
        Pin::new(&mut self.socket).start_send(frame)?;
        self.local_close_started |= close;
        Ok(())
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Pin::new(&mut self.socket).poll_close(cx)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> Stream for RemoteWebSocket<S> {
    type Item = RemoteRead;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let frame = std::task::ready!(Pin::new(&mut self.socket).poll_next(cx));
        Poll::Ready(frame.map(|frame| {
            if self.local_close_started && matches!(&frame, Ok(Message::Close(_))) {
                RemoteRead::LocalCloseAcknowledged
            } else {
                RemoteRead::Frame(frame)
            }
        }))
    }
}
