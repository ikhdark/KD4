use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::event_processor::EventProcessor;

type Job = Box<dyn FnOnce(&mut dyn EventProcessor) + Send>;

/// A single ordered blocking writer with one admission slot. The async
/// session owns both admission and acknowledgement waits and can abandon
/// either without waiting for a blocked pipe. No second writer takes over.
pub(crate) struct ExecOutput {
    tx: mpsc::Sender<Job>,
    cancelled: Arc<AtomicBool>,
}

impl ExecOutput {
    pub(crate) fn start(mut processor: Box<dyn EventProcessor>) -> Self {
        let (tx, mut rx) = mpsc::channel::<Job>(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        processor.set_output_cancellation(Arc::clone(&cancelled));
        let stop = Arc::clone(&cancelled);
        // Keep any native write owned by the executable's bounded runtime
        // retirement path. It reports unconfirmed I/O rather than detaching
        // a writer and later blocking on the locked standard stream.
        tokio::task::spawn_blocking(move || {
            while let Some(job) = rx.blocking_recv() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                job(processor.as_mut());
            }
        });
        Self { tx, cancelled }
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut dyn EventProcessor) -> T + Send + 'static,
    ) -> Result<(T, Option<io::Error>), String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(Box::new(move |processor| {
                let value = operation(processor);
                let _ = tx.send((value, processor.take_output_error()));
            }))
            .await
            .map_err(|_| "exec output writer stopped before accepting work".to_owned())?;
        rx.await
            .map_err(|_| "exec output writer stopped before acknowledging delivery".to_owned())
    }
}

impl Drop for ExecOutput {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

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
