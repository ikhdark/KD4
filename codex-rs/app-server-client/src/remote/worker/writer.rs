//! Owns the ordered, bounded task that writes frames to the remote socket.

use std::io::Error as IoError;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::time::Duration;

use codex_app_server_protocol_types::JSONRPCMessage;
use futures::Sink;
use futures::SinkExt;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Error as TungsteniteError;
use tokio_tungstenite::tungstenite::Message;

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub(in crate::remote::worker) struct RemoteWrite {
    message: RemoteWriteMessage,
    response_tx: Option<oneshot::Sender<IoResult<()>>>,
}

pub(in crate::remote::worker) enum RemoteWriteMessage {
    JsonRpc(JSONRPCMessage),
    Ping(Vec<u8>),
    // Ordered closes follow all previously admitted frames.
    Close,
    ShutdownClose,
}

pub(in crate::remote::worker) fn queue_remote_write(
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

pub(in crate::remote::worker) fn queue_remote_frame(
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

pub(in crate::remote::worker) fn spawn_writer<S>(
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
