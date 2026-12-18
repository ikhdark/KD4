use std::io;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::ChildTerminator;
use super::OutputCapture;
use super::ProcessHandle;
use super::ProcessSignal;
use super::ResizeFn;
use super::SpawnedProcess;
use super::StdinCloseReceipt;
use super::publish_exit_status;
use super::unsupported_signal;

/// Adapts a closure into a `ChildTerminator` implementation.
struct ClosureTerminator {
    inner: Option<Box<dyn FnMut() -> io::Result<()> + Send + Sync>>,
}

impl ChildTerminator for ClosureTerminator {
    fn signal(&mut self, signal: ProcessSignal) -> io::Result<()> {
        Err(unsupported_signal(signal))
    }

    fn kill(&mut self) -> io::Result<()> {
        let inner = self.inner.as_mut().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "process driver does not support cancellation")
        })?;
        inner()
    }
}

/// Driver-backed process handles for non-standard spawn backends.
pub struct ProcessDriver {
    pub writer_tx: crate::StdinSender,
    pub stdout_rx: ProcessOutputReceiver,
    pub stderr_rx: Option<ProcessOutputReceiver>,
    pub exit_rx: oneshot::Receiver<i32>,
    pub terminator: Option<Box<dyn FnMut() -> io::Result<()> + Send + Sync>>,
    pub writer_handle: Option<JoinHandle<()>>,
    pub stdin_close_receipt: Option<StdinCloseReceipt>,
    pub resizer: Option<ResizeFn>,
}

const DRIVER_OUTPUT_QUEUE_SLOTS: usize = 256;
const DRIVER_OUTPUT_CHUNK_BYTES: usize = 8 * 1024;

/// Largest logical input frame a driver may give the adapter. A larger frame
/// stops that stream and leaves capture incomplete; earlier bytes are kept.
pub const MAX_PROCESS_DRIVER_FRAME_BYTES: usize =
    DRIVER_OUTPUT_QUEUE_SLOTS * DRIVER_OUTPUT_CHUNK_BYTES;

/// Output receiver supplied by a driver-backed process. Use lossless mpsc for
/// exact delivery. Byte order is preserved, but frame boundaries may change
/// when forwarding. Use `spawn_from_driver_with_eof` to certify capture.
pub enum ProcessOutputReceiver {
    Broadcast(broadcast::Receiver<Vec<u8>>),
    Lossless(mpsc::Receiver<Vec<u8>>),
}

impl From<broadcast::Receiver<Vec<u8>>> for ProcessOutputReceiver {
    fn from(receiver: broadcast::Receiver<Vec<u8>>) -> Self {
        Self::Broadcast(receiver)
    }
}

impl From<mpsc::Receiver<Vec<u8>>> for ProcessOutputReceiver {
    fn from(receiver: mpsc::Receiver<Vec<u8>>) -> Self {
        Self::Lossless(receiver)
    }
}

enum ProcessOutputRecvError {
    Lagged,
    Closed,
}

impl ProcessOutputReceiver {
    async fn recv(&mut self) -> Result<Vec<u8>, ProcessOutputRecvError> {
        match self {
            Self::Broadcast(receiver) => {
                receiver.recv().await.map_err(|error| match error {
                    broadcast::error::RecvError::Lagged(_) => ProcessOutputRecvError::Lagged,
                    broadcast::error::RecvError::Closed => ProcessOutputRecvError::Closed,
                })
            }
            Self::Lossless(receiver) => {
                receiver.recv().await.ok_or(ProcessOutputRecvError::Closed)
            }
        }
    }
}

async fn forward_driver_output(
    mut output_rx: ProcessOutputReceiver,
    output_tx: mpsc::Sender<Vec<u8>>,
    complete: Arc<AtomicBool>,
    mut eof: Option<oneshot::Receiver<()>>,
) {
    let mut lossless = true;
    loop {
        let result = tokio::select! {
            biased;
            _ = output_tx.closed() => return,
            result = output_rx.recv() => result,
        };
        let chunk = match result {
            Ok(chunk) => chunk,
            Err(ProcessOutputRecvError::Lagged) => {
                lossless = false;
                continue;
            }
            Err(ProcessOutputRecvError::Closed) => {
                if lossless
                    && eof.as_mut().is_some_and(|receipt| receipt.try_recv().is_ok())
                    && !output_tx.is_closed()
                {
                    complete.store(true, Ordering::Release);
                }
                return;
            }
        };
        if chunk.len() > MAX_PROCESS_DRIVER_FRAME_BYTES {
            return;
        }
        let in_flight_limit = if chunk.len() <= DRIVER_OUTPUT_CHUNK_BYTES {
            DRIVER_OUTPUT_CHUNK_BYTES
        } else {
            MAX_PROCESS_DRIVER_FRAME_BYTES
        };
        // Don't keep an unbounded driver-supplied allocation across any await.
        // Only one bounded input frame is in flight, and each queued allocation
        // is at most one normal native output chunk.
        let chunk = if chunk.capacity() > in_flight_limit {
            chunk.into_boxed_slice().into_vec()
        } else {
            chunk
        };
        if chunk.len() <= DRIVER_OUTPUT_CHUNK_BYTES {
            if output_tx.send(chunk).await.is_err() {
                return;
            }
        } else {
            for bytes in chunk.chunks(DRIVER_OUTPUT_CHUNK_BYTES) {
                let Ok(slot) = output_tx.reserve().await else {
                    return;
                };
                slot.send(bytes.to_vec());
            }
        }
    }
}

/// Build a `SpawnedProcess` from a driver that supplies stdin/output/exit channels.
/// Channel closure alone does not certify complete capture.
pub fn spawn_from_driver(driver: ProcessDriver) -> SpawnedProcess {
    spawn_from_driver_with_eof(driver, None, None)
}

/// Build a `SpawnedProcess` and track explicit EOF receipts for supplied streams.
/// A producer sends its receipt only after successful EOF and all output sends,
/// before dropping the stream's last sender. On failure, drop the receipt.
pub fn spawn_from_driver_with_eof(
    driver: ProcessDriver,
    stdout_eof: Option<oneshot::Receiver<()>>,
    stderr_eof: Option<oneshot::Receiver<()>>,
) -> SpawnedProcess {
    let ProcessDriver {
        writer_tx,
        stdout_rx: stdout_driver_rx,
        stderr_rx: stderr_driver_rx,
        exit_rx,
        terminator,
        writer_handle,
        stdin_close_receipt,
        resizer,
    } = driver;

    let (stdout_tx, stdout_rx) = mpsc::channel(DRIVER_OUTPUT_QUEUE_SLOTS);
    let (stderr_tx, stderr_rx) = mpsc::channel(DRIVER_OUTPUT_QUEUE_SLOTS);
    let capture = OutputCapture::default();
    if stderr_driver_rx.is_none() {
        capture.stderr.store(true, Ordering::Release);
    }
    let reader_handle = tokio::spawn(forward_driver_output(
        stdout_driver_rx,
        stdout_tx,
        Arc::clone(&capture.stdout),
        stdout_eof,
    ));
    let stderr_reader_handle = stderr_driver_rx.map(|rx| {
        tokio::spawn(forward_driver_output(
            rx,
            stderr_tx,
            Arc::clone(&capture.stderr),
            stderr_eof,
        ))
    });

    let writer_handle = writer_handle.unwrap_or_else(|| tokio::spawn(async {}));

    let (exit_tx, exit_rx_out) = oneshot::channel::<i32>();
    let exit_status = Arc::new(AtomicBool::new(false));
    let wait_exit_status = Arc::clone(&exit_status);
    let exit_code = Arc::new(StdMutex::new(None));
    let wait_exit_code = Arc::clone(&exit_code);
    let wait_handle = tokio::spawn(async move {
        // A closed driver channel means observation was lost, not that the
        // child exited with a sentinel code. Propagate closure to the owner.
        if let Ok(code) = exit_rx.await {
            publish_exit_status(&wait_exit_status, &wait_exit_code, code);
            let _ = exit_tx.send(code);
        }
    });

    let mut handle = ProcessHandle::new(
        writer_tx,
        Box::new(ClosureTerminator { inner: terminator }),
        reader_handle,
        stderr_reader_handle
            .map(|handle| handle.abort_handle())
            .into_iter()
            .collect(),
        writer_handle,
        wait_handle,
        exit_status,
        exit_code,
        None,
        resizer,
    )
    .with_output_capture(capture);

    handle.stdin_close_receipt = stdin_close_receipt;

    SpawnedProcess {
        session: handle,
        stdout_rx,
        stderr_rx,
        exit_rx: exit_rx_out,
    }
}
