//! WebSocket close classification and the ordered, bounded writer.

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;

use codex_app_server_protocol_types::JSONRPCMessage;
use futures::Sink;
use futures::SinkExt;
use futures::Stream;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Error as TungsteniteError;
use tokio_tungstenite::tungstenite::Message;

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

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

pub(super) struct RemoteWrite {
    message: RemoteWriteMessage,
    response_tx: Option<oneshot::Sender<IoResult<()>>>,
}

pub(super) enum RemoteWriteMessage {
    JsonRpc(JSONRPCMessage),
    Ping(Vec<u8>),
    // Ordered closes follow all previously admitted frames.
    Close,
    ShutdownClose,
}

pub(super) fn queue_remote_write(
    writer_tx: &mpsc::Sender<RemoteWrite>,
    message: Option<JSONRPCMessage>,
    response_tx: Option<oneshot::Sender<IoResult<()>>>,
) -> IoResult<()> {
    queue_remote_frame(
        writer_tx,
        message.map_or(RemoteWriteMessage::Close, RemoteWriteMessage::JsonRpc),
        response_tx,
    )
}

pub(super) fn queue_remote_frame(
    writer_tx: &mpsc::Sender<RemoteWrite>,
    message: RemoteWriteMessage,
    response_tx: Option<oneshot::Sender<IoResult<()>>>,
) -> IoResult<()> {
    writer_tx
        .try_send(RemoteWrite { message, response_tx })
        .map_err(|error| {
            // Never await writer-queue capacity in the read coordinator. If
            // bounded ordered ownership is exhausted, retire the connection.
            let message = "remote app-server writer queue unavailable; connection retired";
            if let Some(response_tx) = error.into_inner().response_tx {
                let _ = response_tx.send(Err(IoError::new(ErrorKind::BrokenPipe, message)));
            }
            IoError::new(ErrorKind::BrokenPipe, message)
        })
}

pub(super) fn spawn_writer<S>(
    mut sink: S,
    mut writer_rx: mpsc::Receiver<RemoteWrite>,
    writer_endpoint: String,
) -> tokio_util::task::AbortOnDropHandle<IoResult<()>>
where
    S: Sink<Message, Error = TungsteniteError> + Unpin + Send + 'static,
{
    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        while let Some(write) = writer_rx.recv().await {
            let close = matches!(
                &write.message,
                RemoteWriteMessage::Close | RemoteWriteMessage::ShutdownClose
            );
            let result = timeout(WRITE_TIMEOUT, async {
                let frame = match write.message {
                    RemoteWriteMessage::JsonRpc(message) => Some(Message::Text(
                        serde_json::to_string(&message).map_err(IoError::other)?.into(),
                    )),
                    RemoteWriteMessage::Ping(payload) => Some(Message::Ping(payload.into())),
                    RemoteWriteMessage::Close => None,
                    // Unlike Sink::close, a Close message requires the
                    // WebSocket to still be open when the writer starts it.
                    RemoteWriteMessage::ShutdownClose => Some(Message::Close(None)),
                };
                if let Some(frame) = frame {
                    sink.send(frame).await.map_err(|error| {
                        if close {
                            IoError::other(format!(
                                "failed to close websocket app server `{writer_endpoint}`: {error}"
                            ))
                        } else {
                            IoError::other(format!(
                                "failed to write websocket message to `{writer_endpoint}`: {error}"
                            ))
                        }
                    })
                } else {
                    sink.close().await.or_else(|error| {
                        if websocket_close_error_is_already_closed(&error) {
                            Ok(())
                        } else {
                            Err(IoError::other(format!(
                                "failed to close websocket app server `{writer_endpoint}`: {error}"
                            )))
                        }
                    })
                }
            }).await.unwrap_or_else(|_| Err(IoError::new(
                ErrorKind::TimedOut,
                format!("remote app-server write to `{writer_endpoint}` timed out; connection retired"),
            )));
            if let Some(response_tx) = write.response_tx {
                let _ = response_tx.send(result.as_ref().map(|_| ()).map_err(|error| {
                    IoError::new(error.kind(), error.to_string())
                }));
            }
            // A canceled/partial write is never followed by another frame.
            result?;
            if close { break; }
        }
        IoResult::Ok(())
    }))
}

fn websocket_close_error_is_already_closed(err: &TungsteniteError) -> bool {
    match err {
        TungsteniteError::ConnectionClosed | TungsteniteError::AlreadyClosed => true,
        TungsteniteError::Io(err) => matches!(
            err.kind(),
            ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::NotConnected
        ),
        _ => false,
    }
}
