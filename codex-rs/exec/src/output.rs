//! The single ordered writer for exec events.

mod trace_writer;

use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::sync::mpsc;
use tokio::sync::oneshot;

use crate::event_processor::EventProcessor;
pub(crate) use trace_writer::TraceWriter;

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
