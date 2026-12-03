use core::fmt;
use std::io;

use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use anyhow::anyhow;
use portable_pty::MasterPty;
use portable_pty::PtySize;
use portable_pty::SlavePty;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio::task::JoinHandle;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessSignal {
    Interrupt,
}

pub(crate) fn unsupported_signal(signal: ProcessSignal) -> io::Error {
    match signal {
        ProcessSignal::Interrupt => io::Error::new(
            io::ErrorKind::Unsupported,
            "process interrupt is not supported by this process backend",
        ),
    }
}

pub(crate) fn exit_code_from_status(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }

    -1
}

pub(crate) fn publish_exit_status(
    exit_status: &AtomicBool,
    exit_code: &StdMutex<Option<i32>>,
    code: i32,
) {
    *exit_code
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(code);
    exit_status.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) trait ChildTerminator: Send + Sync {
    fn signal(&mut self, signal: ProcessSignal) -> io::Result<()>;

    fn kill(&mut self) -> io::Result<()>;

    // Native backends may provide a step that neither sleeps nor calls opaque
    // driver code. None routes the blocking kill through the separate owner.
    fn try_kill(&mut self) -> Option<io::Result<()>> {
        None
    }

    fn tree_is_empty(&self) -> io::Result<bool> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "tree accounting unavailable"))
    }

    fn replay_control(&self) -> Option<Box<dyn ChildTerminator>> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalSize {
    pub rows: u16,
    pub cols: u16,
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self { rows: 24, cols: 80 }
    }
}

impl From<TerminalSize> for PtySize {
    fn from(value: TerminalSize) -> Self {
        Self {
            rows: value.rows,
            cols: value.cols,
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

pub(crate) enum PtyMasterHandle {
    Resizable(Arc<StdMutex<Box<dyn MasterPty + Send>>>),
}

pub struct PtyHandles {
    pub _slave: Option<Box<dyn SlavePty + Send>>,
    pub(crate) _master: PtyMasterHandle,
}

impl fmt::Debug for PtyHandles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PtyHandles").finish()
    }
}

/// PTY handles shared by a session and the waiter that may release them once
/// the root process exits.
pub(crate) type SharedPtyHandles = Arc<StdMutex<Option<PtyHandles>>>;

/// Bounds native output drain after root exit, including inherited write handles
/// and a consumer that stops reading. An aborted producer leaves capture incomplete.
pub(crate) const RELEASED_OUTPUT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Releases PTY handles without blocking the async executor.
pub(crate) fn release_pty_handles(pty_handles: &StdMutex<Option<PtyHandles>>) {
    let handles = pty_handles
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    #[cfg(windows)]
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        // ClosePseudoConsole can wait for output to drain. Leave the async
        // executor free to run the reader (or complete its cancellation).
        if let Some(handles) = handles {
            runtime.spawn_blocking(move || drop(handles));
        }
        return;
    }
    drop(handles);
}

/// Keep the authoritative native reader through EOF or an explicit bounded
/// cutoff. Its producer receipt, not channel closure, certifies complete capture.
fn drain_released_pty_reader(reader: JoinHandle<()>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        reader.abort();
        return;
    };
    let abort = reader.abort_handle();
    runtime.spawn(async move {
        if tokio::time::timeout(RELEASED_OUTPUT_DRAIN_TIMEOUT, reader)
            .await
            .is_err()
        {
            abort.abort();
        }
    });
}

/// Reader custody is independent of the Windows job's process accounting:
/// a tracked descendant may produce the last pipe bytes after the root exits,
/// and a live descendant need not hold an output handle at all. Let the readers
/// observe actual EOF within the existing native drain bound. The caller
/// separately retains job control when descendants may still be alive.
fn drain_released_pipe_readers(reader: JoinHandle<()>, streams: Vec<AbortHandle>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        reader.abort();
        streams.iter().for_each(AbortHandle::abort);
        return;
    };
    let deadline = tokio::time::Instant::now() + RELEASED_OUTPUT_DRAIN_TIMEOUT;
    let abort = reader.abort_handle();
    runtime.spawn(async move {
        if tokio::time::timeout_at(deadline, reader).await.is_err() {
            abort.abort();
        }
        // A driver-backed reader may be only the stdout forwarder. Its
        // completion does not close stderr or end the sibling drain budget.
        if streams.iter().any(|stream| !stream.is_finished()) {
            tokio::time::sleep_until(deadline).await;
            streams.iter().for_each(AbortHandle::abort);
        }
    });
}

/// Callback used by driver-backed sessions to resize a PTY-like backend when
/// there is no local `PtyHandles` instance to resize directly.
type ResizeFn = Box<dyn FnMut(TerminalSize) -> anyhow::Result<()> + Send>;

pub type StdinCloseResult = Result<(), (io::ErrorKind, String)>;
pub type StdinCloseReceipt = tokio::sync::watch::Receiver<Option<StdinCloseResult>>;

/// Producer EOF receipts. Channel closure alone is not proof of capture: a
/// failed or aborted reader leaves its receipt false. Only the producer sets it.
#[derive(Clone, Debug, Default)]
pub struct OutputCapture {
    pub(crate) stdout: Arc<AtomicBool>,
    pub(crate) stderr: Arc<AtomicBool>,
}

impl OutputCapture {
    pub fn stdout_complete(&self) -> bool {
        self.stdout.load(Ordering::Acquire)
    }
    pub fn stderr_complete(&self) -> bool {
        self.stderr.load(Ordering::Acquire)
    }
    pub fn complete(&self) -> bool {
        self.stdout_complete() && self.stderr_complete()
    }
}

/// Handle for driving an interactive process (PTY or pipe).
pub struct ProcessHandle {
    // 0: no cancellation, 1: request accepted without tree proof,
    // 2: tree confirmed, 3: failed/uncertain with control to retain.
    // The killer mutex serializes in-flight control; root exit is independent.
    termination: std::sync::atomic::AtomicU8,
    cleanup_scheduled: AtomicBool,
    finished_for_replay: AtomicBool,
    runtime: tokio::runtime::Handle,
    stdin_close_request: Option<tokio::sync::watch::Sender<bool>>,
    stdin_close_receipt: Option<StdinCloseReceipt>,
    output_capture: OutputCapture,
    writer_tx: StdMutex<Option<crate::StdinSender>>,
    killer: StdMutex<Option<Box<dyn ChildTerminator>>>,
    reader_handle: StdMutex<Option<JoinHandle<()>>>,
    reader_abort_handles: StdMutex<Vec<AbortHandle>>,
    writer_handle: StdMutex<Option<JoinHandle<()>>>,
    wait_handle: StdMutex<Option<JoinHandle<()>>>,
    exit_status: Arc<AtomicBool>,
    exit_code: Arc<StdMutex<Option<i32>>>,
    exit_observation_lost: Option<Arc<AtomicBool>>,
    // Keep the terminal while the root uses it. The Windows waiter may retain
    // independent console custody for attached descendants after root exit.
    pty_handles: SharedPtyHandles,
    // Whether this session was created with local PTY handles, which remain
    // meaningful for resize and reader draining after the handles are released.
    has_pty: bool,
    // Optional resize hook for driver-backed sessions that proxy PTY control to
    // another backend instead of owning local PTY handles.
    resizer: StdMutex<Option<ResizeFn>>,
    // Windows priority class assigned at creation, recorded when the root was
    // started below normal until it is handed real work.
    deferred_priority_class: Option<u32>,
}

impl fmt::Debug for ProcessHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessHandle").finish()
    }
}

impl ProcessHandle {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        writer_tx: crate::StdinSender,
        killer: Box<dyn ChildTerminator>,
        reader_handle: JoinHandle<()>,
        reader_abort_handles: Vec<AbortHandle>,
        writer_handle: JoinHandle<()>,
        wait_handle: JoinHandle<()>,
        exit_status: Arc<AtomicBool>,
        exit_code: Arc<StdMutex<Option<i32>>>,
        pty_handles: Option<SharedPtyHandles>,
        resizer: Option<ResizeFn>,
    ) -> Self {
        // The waiter can release the terminal before this handle is constructed. Backend
        // identity must survive that release so finish still drains the final ConPTY frame.
        let has_pty = pty_handles.is_some();
        Self {
            termination: std::sync::atomic::AtomicU8::new(0),
            cleanup_scheduled: AtomicBool::new(false),
            finished_for_replay: AtomicBool::new(false),
            runtime: tokio::runtime::Handle::current(),
            stdin_close_request: None,
            stdin_close_receipt: None,
            output_capture: OutputCapture::default(),
            writer_tx: StdMutex::new(Some(writer_tx)),
            killer: StdMutex::new(Some(killer)),
            reader_handle: StdMutex::new(Some(reader_handle)),
            reader_abort_handles: StdMutex::new(reader_abort_handles),
            writer_handle: StdMutex::new(Some(writer_handle)),
            wait_handle: StdMutex::new(Some(wait_handle)),
            exit_status,
            exit_code,
            exit_observation_lost: None,
            pty_handles: pty_handles.unwrap_or_default(),
            has_pty,
            resizer: StdMutex::new(resizer),
            deferred_priority_class: None,
        }
    }

    pub(crate) fn with_deferred_priority_class(mut self, class: Option<u32>) -> Self {
        self.deferred_priority_class = class;
        self
    }

    /// The priority class Windows assigned at creation when the root was lowered
    /// to below normal before it first ran; `None` for ordinary launches.
    pub fn deferred_priority_class(&self) -> Option<u32> {
        self.deferred_priority_class
    }

    pub(crate) fn with_output_capture(mut self, capture: OutputCapture) -> Self {
        self.output_capture = capture;
        self
    }

    /// The writer reports when accepted input has drained and its handle closed.
    pub(crate) fn with_stdin_close_receipt(mut self, receipt: StdinCloseReceipt) -> Self {
        self.stdin_close_receipt = Some(receipt);
        self
    }

    pub(crate) fn with_stdin_close_request(
        mut self,
        request: tokio::sync::watch::Sender<bool>,
    ) -> Self {
        self.stdin_close_request = Some(request);
        self
    }

    pub fn output_capture(&self) -> OutputCapture {
        self.output_capture.clone()
    }

    /// Returns a byte-budgeted sender for writing raw bytes to the child stdin.
    pub fn writer_sender(&self) -> crate::StdinSender {
        if let Ok(writer_tx) = self.writer_tx.lock()
            && let Some(writer_tx) = writer_tx.as_ref()
        {
            return writer_tx.clone();
        }

        let (writer_tx, writer_rx) = crate::stdin_channel(1);
        drop(writer_rx);
        writer_tx
    }

    /// True if the child process has exited.
    pub fn has_exited(&self) -> bool {
        self.exit_status.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The native wait owner lost the status permanently. A missing sender
    /// alone is not sufficient: the child might still need cleanup.
    pub fn exit_observation_lost(&self) -> bool {
        self.exit_observation_lost.as_ref().is_some_and(|lost| lost.load(Ordering::Acquire))
    }

    /// Returns the exit code if known.
    pub fn exit_code(&self) -> Option<i32> {
        self.exit_code.lock().ok().and_then(|guard| *guard)
    }

    /// Resize from a runtime task without blocking an async executor worker.
    pub async fn resize_async(self: &Arc<Self>, size: TerminalSize) -> anyhow::Result<()> {
        #[cfg(windows)]
        {
            let session = Arc::clone(self);
            let deadline = tokio::time::Instant::now() + crate::WINDOWS_PROCESS_OPERATION_TIMEOUT;
            crate::managed_process::run_windows_process_operation_before(deadline, move |operation| {
                operation.check()?;
                session.resize(size)
            }).await
        }
        #[cfg(not(windows))]
        {
            let session = Arc::clone(self);
            let task = tokio::task::spawn_blocking(move || session.resize(size));
            let abort = task.abort_handle();
            let result = tokio::time::timeout(std::time::Duration::from_secs(30), task).await;
            match result {
                Ok(result) => result?,
                Err(_) => {
                    // A running native call keeps the master alive until it returns.
                    abort.abort();
                    Err(anyhow!("PTY resize did not return within 30 seconds"))
                }
            }
        }
    }

    /// Resize the PTY in character cells.
    pub fn resize(&self, size: TerminalSize) -> anyhow::Result<()> {
        {
            let master = {
                let handles = self.pty_handles.lock()
                    .map_err(|_| anyhow!("failed to lock PTY handles"))?;
                handles.as_ref().map(|handles| {
                    let PtyMasterHandle::Resizable(master) = &handles._master;
                    Arc::clone(master)
                })
            };
            if let Some(master) = master {
                return master.lock()
                    .map_err(|_| anyhow!("failed to lock PTY master"))?
                    .resize(size.into());
            }
        }
        if self.has_pty {
            // The terminal was released after exit or termination; nothing is left to resize.
            return Ok(());
        }

        let mut resizer = self
            .resizer
            .lock()
            .map_err(|_| anyhow!("failed to lock PTY resizer"))?;
        if let Some(resizer) = resizer.as_mut() {
            resizer(size)
        } else {
            Err(anyhow!("process is not attached to a PTY"))
        }
    }

    /// For native pipes, close admission for all sender clones synchronously.
    /// Already admitted permits may still commit. The native writer drains
    /// accepted input separately; use `close_stdin_ordered` for its receipt.
    /// Other backends only release this handle's sender.
    pub fn close_stdin(&self) {
        let mut writer_tx = self
            .writer_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(request) = &self.stdin_close_request {
            if let Some(writer) = writer_tx.as_ref() {
                writer.close_admission();
            }
            request.send_replace(true);
        }
        writer_tx.take();
    }

    /// Close pipe input after queued bytes and any outstanding permits.
    /// PTYs return Unsupported without closing or synthesizing terminal-control
    /// bytes. Driver-backed callers must release their sender clones before
    /// awaiting this receipt. Without a backend receipt this requests close
    /// but returns Unsupported.
    pub async fn close_stdin_ordered(&self) -> io::Result<()> {
        if self.has_pty || self.resizer.lock().map_or(true, |resizer| resizer.is_some()) {
            return Err(io::Error::new(io::ErrorKind::Unsupported,
                "terminal input cannot be half-closed; pipe EOF is not Ctrl-D"));
        }
        self.close_stdin();
        let Some(mut receipt) = self.stdin_close_receipt.clone() else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "stdin close requested, but the process driver cannot confirm EOF",
            ));
        };
        let result = receipt.wait_for(Option::is_some).await.map_err(|_| {
            io::Error::other("stdin writer stopped before reporting ordered input close")
        })?;
        match result.as_ref() {
            Some(Ok(())) => Ok(()),
            Some(Err((kind, message))) => Err(io::Error::new(*kind, message.clone())),
            // `wait_for(Option::is_some)` never yields an empty result.
            None => Err(io::Error::other(
                "stdin writer stopped before reporting ordered input close",
            )),
        }
    }

    /// Close stdin and release the session's terminal references after root exit.
    ///
    /// The Windows waiter separately owns the native console. A known-empty job
    /// closes it so the primary reader can observe EOF. With live descendants,
    /// that waiter preserves the console and bounds visible capture; a cutoff
    /// leaves the capture receipt incomplete rather than inventing EOF.
    pub fn release_pty_after_exit(&self) {
        self.close_stdin();
        // Root exit is not tree cleanup. Keep the job control handle available
        // for cancellation/reconciliation until the owner explicitly finishes.
        release_pty_handles(&self.pty_handles);
    }

    /// Attempts to kill the child while leaving the reader/writer tasks alive
    /// so callers can still drain output until EOF.
    pub fn request_terminate(&self) -> io::Result<()> {
        let mut killer_opt = self
            .killer
            .lock()
            .map_err(|_| io::Error::other("failed to lock process terminator"))?;
        self.request_terminate_locked(&mut killer_opt, /*finite*/ false).map(|_| ())
    }

    fn request_terminate_locked(
        &self,
        killer_opt: &mut Option<Box<dyn ChildTerminator>>,
        finite: bool,
    ) -> io::Result<bool> {
        if self.termination_is_confirmed() {
            return Ok(true);
        }
        let Some(killer) = killer_opt.as_mut() else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "shutdown uncertain: native control was already released without tree confirmation",
            ));
        };

        let previous = self.termination.swap(1, Ordering::AcqRel);
        let result = if finite {
            match killer.try_kill() {
                Some(result) => result,
                None => {
                    self.termination.store(previous, Ordering::Release);
                    return Ok(false);
                }
            }
        } else {
            killer.kill()
        };
        if let Err(error) = result {
            // Unsupported control cannot become available by retrying (for
            // example a Unix group disarmed before PID release).
            if error.kind() != io::ErrorKind::Unsupported {
                self.termination.store(3, Ordering::Release);
            }
            return Err(error);
        }
        match killer.tree_is_empty() {
            Ok(true) => {
                self.termination.store(2, Ordering::Release);
                Ok(true)
            }
            // These backends only acknowledge a request; a known accounting
            // failure on a backend that does verify emptiness retains control.
            Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(true),
            outcome => {
                self.termination.store(3, Ordering::Release);
                Err(outcome.err().unwrap_or_else(|| {
                    io::Error::other("shutdown uncertain: native tree remains nonempty")
                }))
            }
        }
    }

    pub fn termination_is_confirmed(&self) -> bool {
        self.termination.load(Ordering::Acquire) == 2
    }

    pub fn signal(&self, signal: ProcessSignal) -> io::Result<()> {
        let Ok(mut killer_opt) = self.killer.lock() else {
            return Ok(());
        };
        let Some(killer) = killer_opt.as_mut() else {
            return Ok(());
        };

        killer.signal(signal)
    }

    /// Attempts to kill the child and abort helper tasks.
    pub fn terminate(&self) -> io::Result<()> {
        self.request_terminate()?;
        self.finish();
        Ok(())
    }

    /// Releases a finished child without signalling it and aborts helper tasks.
    ///
    /// A finished root's output readers drain to EOF with a bounded cutoff
    /// independently of whether this backend can account for descendants.
    pub fn finish(&self) {
        self.finish_inner(false);
    }

    /// Release drained I/O, but retain cancellation custody while a completed
    /// root still has descendants. Empty native jobs release admission promptly.
    /// Nonempty jobs retain only cleanup control, not completed-root admission.
    pub fn finish_for_replay(&self) {
        self.try_finish_for_replay();
    }

    /// Returns whether replay handoff completed. A caller that commits replay
    /// lifecycle state must retry after any in-flight control operation settles.
    pub fn try_finish_for_replay(&self) -> bool {
        self.has_exited() && self.finish_inner(true)
    }

    fn finish_inner(&self, for_replay: bool) -> bool {
        // Never wait on an in-flight native termination from an async reader.
        // Checking under this gate also closes the check/drop race with kill.
        let Ok(mut killer_opt) = self.killer.try_lock() else {
            return false;
        };
        if self.termination.load(Ordering::Acquire) == 3 {
            // Actual control failures still need the native handle for retry.
            return false;
        }
        if for_replay && !self.termination_is_confirmed() {
            self.finished_for_replay.store(true, Ordering::Release);
            if killer_opt.as_ref().is_some_and(|killer| killer.tree_is_empty().unwrap_or(false)) {
                self.termination.store(2, Ordering::Release);
                killer_opt.take();
            } else if let Some(control) = killer_opt.as_ref().and_then(|killer| killer.replay_control()) {
                // Keep the job, not its completed root's execution permit.
                *killer_opt = Some(control);
            }
        } else {
            killer_opt.take();
        }
        drop(killer_opt);
        self.release_io();
        true
    }

    fn release_io(&self) {
        // Teardown may come from the independent cleanup thread. Drain and
        // close work still belongs to the runtime that owns the I/O tasks.
        let _runtime = self.runtime.enter();
        self.close_stdin();

        if let Ok(mut h) = self.reader_handle.lock()
            && let Some(handle) = h.take()
        {
            if self.has_pty {
                drain_released_pty_reader(handle);
            } else if self.has_exited() {
                let streams = self
                    .reader_abort_handles
                    .lock()
                    .map(|mut handles| handles.drain(..).collect())
                    .unwrap_or_default();
                drain_released_pipe_readers(handle, streams);
            } else {
                handle.abort();
            }
        }
        if let Ok(mut handles) = self.reader_abort_handles.lock() {
            for handle in handles.drain(..) {
                handle.abort();
            }
        }
        if let Ok(mut h) = self.writer_handle.lock()
            && let Some(handle) = h.take()
        {
            handle.abort();
        }
        if let Ok(mut h) = self.wait_handle.lock() {
            // The waiter must still observe termination and publish the exit
            // status. Dropping its handle detaches it instead of cancelling it.
            h.take();
        }
        release_pty_handles(&self.pty_handles);
        if let Ok(mut resizer) = self.resizer.lock() {
            resizer.take();
        }
    }

    /// Request asynchronous best-effort teardown without a foreground native
    /// wait. Explicit callers that need a disposition use request_terminate.
    pub fn schedule_termination(self: &Arc<Self>) {
        if self.cleanup_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }
        let session = Arc::clone(self);
        let mut reported_failure = false;
        retain_process_reconciliation(
            "codex-process-termination",
            move || {
                let result = {
                    let mut slot = match session.killer.try_lock() {
                        Ok(slot) => slot,
                        Err(std::sync::TryLockError::WouldBlock) => {
                            return Err(io::ErrorKind::WouldBlock.into());
                        }
                        Err(std::sync::TryLockError::Poisoned(_)) => {
                            return Err(io::Error::other("failed to lock process terminator"));
                        }
                    };
                    session.request_terminate_locked(&mut slot, /*finite*/ true)
                };
                match result {
                    Ok(true) => {
                        session.finish();
                        Ok(())
                    }
                    Ok(false) => {
                        let session = Arc::clone(&session);
                        let mut reported_failure = false;
                        retain_blocking_process_reconciliation(
                            "codex-driver-termination",
                            move || reconcile_kill(session.terminate(), &mut reported_failure),
                            |error| log::error!("could not schedule driver termination; owner retained: {error}"),
                        );
                        Ok(())
                    }
                    Err(error) => reconcile_kill(Err(error), &mut reported_failure),
                }
            },
            |error| log::error!("could not start process termination worker; owner retained: {error}"),
        );
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        if self.finished_for_replay.load(Ordering::Acquire)
            && self.termination.load(Ordering::Acquire) == 0
        {
            // Replay expiry is not an explicit cancellation. Preserve legitimate
            // background descendants, just as normal completion did before.
            self.finish();
        }
        let killer = self.killer.get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let Some(killer) = killer {
            retain_terminator(killer);
        }
        self.release_io();
    }
}

type ProcessReconciliation = Box<dyn FnMut() -> io::Result<()> + Send>;

#[derive(Default)]
struct ReconciliationQueue {
    pending: Vec<ProcessReconciliation>,
    worker_started: bool,
    retry_scheduled: bool,
}

fn reconciliation_queue() -> &'static (StdMutex<ReconciliationQueue>, std::sync::Condvar) {
    static QUEUE: std::sync::OnceLock<(StdMutex<ReconciliationQueue>, std::sync::Condvar)> =
        std::sync::OnceLock::new();
    QUEUE.get_or_init(Default::default)
}

fn start_reconciliation_worker() -> io::Result<()> {
    let (queue, ready) = reconciliation_queue();
    let mut state = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !state.worker_started {
        std::thread::Builder::new()
            .name("codex-process-cleanup".into())
            .spawn(reconcile_processes)?;
        state.worker_started = true;
    }
    ready.notify_one();
    Ok(())
}

fn reconcile_processes() {
    use std::time::{Duration, Instant};
    let (queue, ready) = reconciliation_queue();
    let mut retry = Vec::<ProcessReconciliation>::new();
    let mut retry_at = Instant::now();
    loop {
        let mut state = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.pending.is_empty() {
            if retry.is_empty() {
                state = ready.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
            } else {
                let remaining = retry_at.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                state = ready.wait_timeout(state, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner).0;
            }
        }
        let mut work = std::mem::take(&mut state.pending);
        drop(state);
        if Instant::now() >= retry_at && !retry.is_empty() {
            work.append(&mut retry);
            retry_at = Instant::now() + Duration::from_secs(1);
        }
        let first_failure = retry.is_empty();
        for mut operation in work {
            // A driver-supplied callback must not take down the worker or
            // discard unrelated cleanup owners.
            if !matches!(
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut operation)),
                Ok(Ok(()))
            ) {
                retry.push(operation);
            }
        }
        if first_failure && !retry.is_empty() {
            retry_at = Instant::now() + Duration::from_secs(1);
        }
    }
}

fn reconcile_kill(result: io::Result<()>, reported_failure: &mut bool) -> io::Result<()> {
    match result {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(()),
        Err(error) => {
            if error.kind() != io::ErrorKind::WouldBlock && !*reported_failure {
                log::warn!("process shutdown not confirmed; retaining cleanup owner: {error}");
                *reported_failure = true;
            }
            Err(error)
        }
        Ok(()) => Ok(()),
    }
}

#[cfg(windows)]
pub(crate) fn require_tree_empty(result: io::Result<bool>) -> io::Result<()> {
    if result? {
        Ok(())
    } else {
        Err(io::ErrorKind::WouldBlock.into())
    }
}

pub(crate) fn retain_terminator(killer: Box<dyn ChildTerminator>) {
    let mut killer = Some(killer);
    let mut reported_failure = false;
    retain_process_reconciliation(
        "codex-tree-cleanup",
        move || {
            match killer.as_mut().and_then(|killer| killer.try_kill()) {
                Some(result) => reconcile_kill(result, &mut reported_failure),
                None => {
                    if let Some(mut killer) = killer.take() {
                        retain_blocking_process_reconciliation(
                            "codex-driver-tree-cleanup",
                            move || reconcile_kill(killer.kill(), &mut reported_failure),
                            |error| log::error!("could not schedule driver tree cleanup; terminator retained: {error}"),
                        );
                    }
                    Ok(())
                }
            }
        },
        |error| log::error!(
            "could not start tree cleanup reconciliation; shutdown uncertain, terminator retained: {error}"
        ),
    );
}

// Arbitrary driver or observer callbacks may never return. Bound their
// concurrent native threads, but never run them on the finite cleanup worker
// or abandon custody when that separate capacity is full.
pub(crate) fn retain_blocking_process_reconciliation(
    thread_name: &str,
    operation: impl FnMut() -> io::Result<()> + Send + 'static,
    on_spawn_failure: impl FnOnce(io::Error),
) {
    use std::sync::atomic::{AtomicU8, AtomicUsize};

    const MAX_BLOCKING: usize = 4;
    const READY: u8 = 0;
    const RUNNING: u8 = 1;
    const SETTLED: u8 = 2;
    static ACTIVE: AtomicUsize = AtomicUsize::new(0);

    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            ACTIVE.fetch_sub(1, Ordering::Release);
        }
    }

    let name = thread_name.to_owned();
    let status = Arc::new(AtomicU8::new(READY));
    let operation = Arc::new(StdMutex::new(operation));
    retain_process_reconciliation(
        thread_name,
        move || {
            match status.load(Ordering::Acquire) {
                SETTLED => return Ok(()),
                RUNNING => return Err(io::ErrorKind::WouldBlock.into()),
                _ => {}
            }
            ACTIVE.try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_BLOCKING).then_some(active + 1)
            }).map_err(|_| io::ErrorKind::WouldBlock)?;
            let slot = Slot;
            status.store(RUNNING, Ordering::Release);
            let worker_status = Arc::clone(&status);
            let operation = Arc::clone(&operation);
            if let Err(error) = std::thread::Builder::new().name(name.clone()).spawn(move || {
                let _slot = slot;
                let settled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut operation = operation.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    operation()
                }));
                worker_status.store(if matches!(settled, Ok(Ok(()))) { SETTLED } else { READY }, Ordering::Release);
            }) {
                status.store(READY, Ordering::Release);
                return Err(error);
            }
            Err(io::ErrorKind::WouldBlock.into())
        },
        on_spawn_failure,
    );
}

pub(crate) fn retain_process_reconciliation(
    _thread_name: &str,
    operation: impl FnMut() -> io::Result<()> + Send + 'static,
    on_spawn_failure: impl FnOnce(io::Error),
) {
    let (queue, _) = reconciliation_queue();
    queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .pending.push(Box::new(operation));
    if let Err(error) = start_reconciliation_worker() {
        // Every new submission can retry startup. Also retry without needing
        // another process when the current runtime is still available.
        let runtime = tokio::runtime::Handle::try_current().ok();
        if let Some(runtime) = runtime {
            let mut state = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if !state.worker_started && !state.retry_scheduled {
                state.retry_scheduled = true;
                drop(state);
                let retry = ReconciliationStartupRetry;
                runtime.spawn(async move {
                    let _retry = retry;
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                        if start_reconciliation_worker().is_ok() {
                            break;
                        }
                    }
                });
            }
        }
        on_spawn_failure(error);
    }
}

struct ReconciliationStartupRetry;

impl Drop for ReconciliationStartupRetry {
    fn drop(&mut self) {
        reconciliation_queue().0.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).retry_scheduled = false;
    }
}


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

/// Combine split stdout/stderr receivers into a lossy broadcast convenience receiver.
/// Slow consumers may lag and lose chunks; retain split receivers for exact byte delivery.
pub fn combine_output_receivers(
    mut stdout_rx: mpsc::Receiver<Vec<u8>>,
    mut stderr_rx: mpsc::Receiver<Vec<u8>>,
) -> broadcast::Receiver<Vec<u8>> {
    let (combined_tx, combined_rx) = broadcast::channel(256);
    tokio::spawn(async move {
        let mut stdout_open = true;
        let mut stderr_open = true;

        loop {
            tokio::select! {
                stdout = stdout_rx.recv(), if stdout_open => match stdout {
                    Some(chunk) => {
                        let _ = combined_tx.send(chunk);
                    }
                    None => {
                        stdout_open = false;
                    }
                },
                stderr = stderr_rx.recv(), if stderr_open => match stderr {
                    Some(chunk) => {
                        let _ = combined_tx.send(chunk);
                    }
                    None => {
                        stderr_open = false;
                    }
                },
                else => break,
            }
        }
    });
    combined_rx
}

/// Return value from PTY or pipe spawn helpers.
#[derive(Debug)]
pub struct SpawnedProcess {
    pub session: ProcessHandle,
    pub stdout_rx: mpsc::Receiver<Vec<u8>>,
    pub stderr_rx: mpsc::Receiver<Vec<u8>>,
    pub exit_rx: oneshot::Receiver<i32>,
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
