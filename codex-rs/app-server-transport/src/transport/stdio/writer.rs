use super::LOG_TARGET;
use super::StdioConnectionState;
use super::StdioWriterEnd;
use crate::outgoing_message::OutgoingMessage;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport::message_not_serialized;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::io::AsyncWrite;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;

const MAX_STDOUT_BATCH_MESSAGES: usize = 64;
const STDOUT_BATCH_TARGET_BYTES: usize = 64 * 1024;
const STDOUT_STREAM_CHUNK_BYTES: usize = 64 * 1024;

fn stdout_not_flushed(err: &impl std::fmt::Display) -> String {
    format!("Failed to flush stdout: {err}")
}

/// Retains stdout and the cut-frame flag only for reattachment.
pub(super) fn spawn_stdio_writer<W>(
    mut stdout: W,
    mut writer_rx: mpsc::Receiver<QueuedOutgoingMessage>,
    cancellation_for_writer: CancellationToken,
    state: Arc<StdioConnectionState>,
) -> JoinHandle<StdioWriterEnd<W>>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut batch = Vec::new();
        let mut pending_message = None;
        let mut frame_interrupted = false;
        let mut error = None;
        let mut drained = false;
        'writer: loop {
            let queued_message = if pending_message.is_some() {
                pending_message.take()
            } else {
                tokio::select! {
                    _ = cancellation_for_writer.cancelled() => {
                        // Only an idle exit with no queued messages or reserved
                        // slots can count. Close admission before sampling:
                        // existing reservations still charge channel capacity.
                        // Cancellation inside a write or flush leaves this false.
                        writer_rx.close();
                        drained = writer_rx.capacity() == writer_rx.max_capacity();
                        break;
                    }
                    queued_message = writer_rx.recv() => queued_message,
                }
            };
            let Some(mut queued_message) = queued_message else {
                drained = true;
                break;
            };
            let flush_boundary = !queued_message.message.can_batch();
            if let Some(streamed_len) = queued_message
                .encoded_json
                .as_ref()
                .and_then(|encoded| encoded.streamed_len)
            {
                // Hold the exclusive admission credit through the physical
                // write/flush. Never mix a streamed frame into a buffered batch.
                let encoded = queued_message.encoded_json.take();
                batch = Vec::new();
                let write_result = tokio::select! {
                    _ = cancellation_for_writer.cancelled() => {
                        // Chunks of this frame may already be on the pipe.
                        frame_interrupted = true;
                        break 'writer;
                    }
                    result = write_streamed_message(
                        &mut stdout,
                        queued_message.message,
                        streamed_len,
                    ) => result,
                };
                if let Err(err) = write_result {
                    error = Some(std::io::Error::new(
                        err.kind(),
                        format!("failed to stream outgoing message to stdout: {err}"),
                    ));
                    break;
                }
                if flush_boundary || queued_message.write_complete_tx.is_some() {
                    let flush_result = tokio::select! {
                        _ = cancellation_for_writer.cancelled() => break 'writer,
                        result = stdout.flush() => result,
                    };
                    if let Err(err) = flush_result {
                        error = Some(std::io::Error::new(err.kind(), stdout_not_flushed(&err)));
                        break;
                    }
                }
                drop(encoded);
                if let Some(write_complete_tx) = queued_message.write_complete_tx {
                    let _ = write_complete_tx.send(std::time::Instant::now());
                }
                continue;
            }
            batch.clear();
            let mut byte_credits = Vec::new();
            let mut write_complete_tx = None;
            let mut flush_boundary = false;
            for index in 0..MAX_STDOUT_BATCH_MESSAGES {
                flush_boundary = !queued_message.message.can_batch();
                let encoded = if let Some(mut encoded) = queued_message.encoded_json.take() {
                    batch.extend_from_slice(&encoded.bytes);
                    byte_credits.extend(encoded.delivery_credit.take());
                    Ok(())
                } else {
                    serde_json::to_writer(&mut batch, &queued_message.message)
                };
                match encoded {
                    Ok(()) => {
                        batch.push(b'\n');
                        write_complete_tx = queued_message.write_complete_tx;
                    }
                    Err(err) => {
                        error = Some(std::io::Error::new(
                            ErrorKind::InvalidData,
                            message_not_serialized(&err),
                        ));
                        break 'writer;
                    }
                }
                // Never wait to fill a batch. Lifecycle/control events and receipts
                // end it before later output can delay their delivery.
                if flush_boundary
                    || write_complete_tx.is_some()
                    || batch.len() >= STDOUT_BATCH_TARGET_BYTES
                    || index + 1 == MAX_STDOUT_BATCH_MESSAGES
                {
                    break;
                }
                match writer_rx.try_recv() {
                    Ok(next)
                        if next
                            .encoded_json
                            .as_ref()
                            .is_some_and(|encoded| encoded.streamed_len.is_some()) =>
                    {
                        pending_message = Some(next);
                        break;
                    }
                    Ok(next) => queued_message = next,
                    Err(_) => break,
                }
            }
            if batch.is_empty() {
                continue;
            }
            let write_result = tokio::select! {
                _ = cancellation_for_writer.cancelled() => break 'writer,
                result = stdout.write_all(&batch) => result,
            };
            if let Err(err) = write_result {
                error = Some(std::io::Error::new(
                    err.kind(),
                    format!("failed to write to stdout: {err}"),
                ));
                break;
            }
            if flush_boundary || write_complete_tx.is_some() {
                let flush_result = tokio::select! {
                    _ = cancellation_for_writer.cancelled() => break 'writer,
                    result = stdout.flush() => result,
                };
                if let Err(err) = flush_result {
                    error = Some(std::io::Error::new(err.kind(), stdout_not_flushed(&err)));
                    break;
                }
            }
            drop(byte_credits);
            if let Some(write_complete_tx) = write_complete_tx {
                let _ = write_complete_tx.send(std::time::Instant::now());
            }
        }
        // Release blocked router sends before close publication waits on ingress.
        // The processor may itself be waiting for that router to consume output.
        if error.is_some() {
            state.transport_ended.store(true, Ordering::Release);
        }
        drop(writer_rx);
        cancellation_for_writer.cancel();
        if state.retirement_reason().is_some() {
            // The owner publishes this close once the replacement is registered.
            return StdioWriterEnd {
                kept_stdout: Some((stdout, frame_interrupted)),
                drained: false,
                error: None,
            };
        }
        if error.is_none() {
            info!(target: LOG_TARGET, "stdout writer exited (channel closed)");
        }
        StdioWriterEnd {
            kept_stdout: None,
            drained,
            error,
        }
    })
}

async fn write_streamed_message<W: AsyncWrite + Unpin>(
    stdout: &mut W,
    message: OutgoingMessage,
    expected_len: usize,
) -> IoResult<()> {
    struct ChunkWriter {
        sender: mpsc::Sender<IoResult<Vec<u8>>>,
        buffer: Vec<u8>,
    }

    impl std::io::Write for ChunkWriter {
        fn write(&mut self, mut bytes: &[u8]) -> IoResult<usize> {
            let len = bytes.len();
            while !bytes.is_empty() {
                let count = bytes.len().min(STDOUT_STREAM_CHUNK_BYTES - self.buffer.len());
                self.buffer.extend_from_slice(&bytes[..count]);
                bytes = &bytes[count..];
                if self.buffer.len() == STDOUT_STREAM_CHUNK_BYTES {
                    self.flush()?;
                }
            }
            Ok(len)
        }

        fn flush(&mut self) -> IoResult<()> {
            if !self.buffer.is_empty() {
                let chunk = std::mem::replace(
                    &mut self.buffer,
                    Vec::with_capacity(STDOUT_STREAM_CHUNK_BYTES),
                );
                self.sender.blocking_send(Ok(chunk)).map_err(|_| {
                    std::io::Error::new(ErrorKind::BrokenPipe, "stdio streaming cancelled")
                })?;
            }
            Ok(())
        }
    }

    // serde's writer is synchronous. A single frame-owned native worker and
    // one queued chunk keep blocking serialization off the async runtime. When
    // cancellation drops the receiver, even a backpressured worker can exit;
    // it is not a Tokio blocking task that runtime shutdown must wait for.
    let (sender, mut chunks) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("codex-app-server-json".to_string())
        .spawn(move || {
            let mut writer = ChunkWriter {
                sender,
                buffer: Vec::with_capacity(STDOUT_STREAM_CHUNK_BYTES),
            };
            let result = serde_json::to_writer(&mut writer, &message)
                .map_err(std::io::Error::other)
                .and_then(|()| std::io::Write::flush(&mut writer));
            if let Err(error) = result {
                let _ = writer.sender.blocking_send(Err(error));
            }
        })?;

    let mut remaining = expected_len;
    while let Some(chunk) = chunks.recv().await {
        let chunk = chunk?;
        if chunk.len() > remaining {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "streamed stdio message exceeded its validated length",
            ));
        }
        stdout.write_all(&chunk).await?;
        remaining -= chunk.len();
    }
    if remaining != 0 {
        return Err(std::io::Error::new(
            ErrorKind::UnexpectedEof,
            "streamed stdio message ended before its validated length",
        ));
    }
    stdout.write_all(b"\n").await
}
