//! Owns writing trace lines to stderr without blocking the session.

use std::io;

use tokio::sync::mpsc;
use tokio::sync::oneshot;

/// Tracing must not do a synchronous stderr write on the cancellation task
/// or on the app-server request path. Only best-effort tracing (never protocol
/// events, user warnings, or answer output) goes through this lossy queue.
#[derive(Clone)]
pub(crate) struct TraceWriter {
    tx: mpsc::Sender<Vec<u8>>,
}

impl TraceWriter {
    pub(crate) fn start() -> (Self, oneshot::Sender<()>) {
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(128);
        let (stop, stop_rx) = oneshot::channel();
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let mut stop_rx = std::pin::pin!(stop_rx);
            loop {
                let bytes = handle.block_on(async {
                    tokio::select! {
                        biased;
                        _ = &mut stop_rx => {
                            rx.close();
                            None
                        }
                        bytes = rx.recv() => bytes,
                    }
                });
                let Some(bytes) = bytes else {
                    break;
                };
                if io::stderr().write_all(&bytes).is_err() {
                    return;
                }
            }
            while let Ok(bytes) = rx.try_recv() {
                if io::stderr().write_all(&bytes).is_err() {
                    return;
                }
            }
        });
        (Self { tx }, stop)
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TraceWriter {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

impl io::Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // Bound queued bytes and avoid allocation when the pipe is backed up.
        if bytes.len() <= 16 * 1024 && let Ok(permit) = self.tx.try_reserve() {
            permit.send(bytes.to_vec());
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
