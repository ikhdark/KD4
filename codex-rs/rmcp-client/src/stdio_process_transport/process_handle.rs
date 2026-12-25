//! Owns the native process of one stdio server: its exit observation, stdin and termination.

use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_utils_pty::ProcessHandle;
use codex_utils_pty::StdinSender;
use codex_utils_pty::WINDOWS_PROCESS_OPERATION_TIMEOUT;
use tokio::sync::Semaphore;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::timeout;
use tokio::time::timeout_at;
use tracing::warn;

use crate::stdio_process_error::StdioProcessError;

/// How the observation of the root process ended.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RootExit {
    Exited,
    /// The waiter disappeared without a status. This does not prove an exit.
    Lost,
}

// This handle coordinates MCP close, retirement, and drop. All native process
// control and reaping remain with the same process identity.
#[derive(Clone)]
pub(crate) struct StdioServerProcessHandle {
    inner: Arc<StdioServerProcessHandleInner>,
}

struct StdioServerProcessHandleInner {
    program_name: Arc<str>,
    process: Arc<ProcessHandle>,
    root_exit: watch::Receiver<Option<RootExit>>,
    terminated: AtomicBool,
    termination_gate: Arc<Semaphore>,
}

impl StdioServerProcessHandle {
    pub(super) fn new(
        program_name: Arc<str>,
        process: ProcessHandle,
        exit_rx: oneshot::Receiver<i32>,
    ) -> Self {
        let process = Arc::new(process);
        let (root_exit_tx, root_exit) = watch::channel(None);
        tokio::spawn(watch_root_exit(
            Arc::clone(&program_name),
            Arc::clone(&process),
            exit_rx,
            root_exit_tx,
        ));
        Self {
            inner: Arc::new(StdioServerProcessHandleInner {
                program_name,
                process,
                root_exit,
                terminated: AtomicBool::new(false),
                termination_gate: Arc::new(Semaphore::new(1)),
            }),
        }
    }

    pub(super) fn stdin(&self) -> StdinSender {
        self.inner.process.writer_sender()
    }

    pub(super) async fn root_exit(&self) -> RootExit {
        self.inner.root_exit().await
    }

    /// Completes only if the exit of the root can no longer be observed.
    pub(super) async fn root_exit_lost(&self) {
        if self.root_exit().await != RootExit::Lost {
            std::future::pending().await
        }
    }

    pub(super) fn stdout_complete(&self) -> bool {
        self.inner.process.output_capture().stdout_complete()
    }

    /// Release what a completed root no longer needs. Control over descendants
    /// stays with this handle until `terminate`.
    pub(super) fn release_completed_root(&self) {
        self.inner.process.finish_for_replay();
    }

    pub(crate) async fn terminate(&self) -> io::Result<()> {
        let inner = &self.inner;
        if inner.terminated.load(Ordering::Acquire) {
            return Ok(());
        }

        let deadline = Instant::now() + WINDOWS_PROCESS_OPERATION_TIMEOUT;
        let permit = timeout_at(deadline, Arc::clone(&inner.termination_gate).acquire_owned())
            .await
            .map_err(|_| termination_timeout())?
            .map_err(io::Error::other)?;
        if inner.terminated.load(Ordering::Acquire) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(termination_timeout());
        }

        // Caller cancellation or deadline does not release termination custody.
        let inner = Arc::clone(inner);
        let termination = tokio::spawn(async move {
            let _permit = permit;
            match inner.terminate_tree().await {
                Ok(()) => {
                    inner.terminated.store(true, Ordering::Release);
                    Ok(())
                }
                Err(error) => {
                    // The original waiter may no longer be observing this task.
                    warn!(target: super::LOG_TARGET, program_name = %inner.program_name, %error,
                        "MCP stdio process termination was not confirmed");
                    Err(io::Error::other(error))
                }
            }
        });

        timeout_at(deadline, termination)
            .await
            .map_err(|_| termination_timeout())?
            .map_err(io::Error::other)?
    }
}

impl StdioServerProcessHandleInner {
    async fn root_exit(&self) -> RootExit {
        let mut observed = self.root_exit.clone();
        // A watcher that stopped without publishing has lost the exit too.
        observed
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|exit| *exit)
            .unwrap_or(RootExit::Lost)
    }

    async fn terminate_tree(&self) -> Result<(), StdioProcessError> {
        // Fence input first, so a blocked write cannot outlive the shutdown.
        self.process.begin_termination();
        timeout(WINDOWS_PROCESS_OPERATION_TIMEOUT, async {
            let process = Arc::clone(&self.process);
            tokio::task::spawn_blocking(move || process.request_terminate())
                .await
                .map_err(|error| {
                    StdioProcessError::internal(format!(
                        "shutdown uncertain: termination worker failed: {error}"
                    ))
                })?
                .map_err(|error| {
                    StdioProcessError::internal(format!(
                        "shutdown uncertain: failed to confirm process tree cleanup: {error}"
                    ))
                })?;
            if !self.process.termination_is_confirmed() {
                return Err(StdioProcessError::internal(
                    "shutdown uncertain: native cancellation did not confirm tree shutdown"
                        .to_string(),
                ));
            }
            // Finishing before the exit is published would cut off the last output.
            self.root_exit().await;
            self.process.finish();
            Ok(())
        })
        .await
        .unwrap_or(Err(StdioProcessError::TerminationTimedOut))
    }
}

async fn watch_root_exit(
    program_name: Arc<str>,
    process: Arc<ProcessHandle>,
    exit_rx: oneshot::Receiver<i32>,
    root_exit: watch::Sender<Option<RootExit>>,
) {
    if exit_rx.await.is_ok() {
        root_exit.send_replace(Some(RootExit::Exited));
        return;
    }
    process.record_exit_observation_lost();
    warn!(target: super::LOG_TARGET, "MCP server process failed ({program_name}): process exit observation lost");
    root_exit.send_replace(Some(RootExit::Lost));
    process.schedule_termination();
}

fn termination_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "MCP stdio process termination was not confirmed before the deadline",
    )
}

impl Drop for StdioServerProcessHandleInner {
    fn drop(&mut self) {
        // The cleanup owner retries until the tree is gone and needs no runtime.
        if !self.terminated.load(Ordering::Acquire) {
            self.process.schedule_termination();
        }
    }
}