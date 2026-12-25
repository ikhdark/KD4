//! Owns termination of one stdio server process.

use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_exec_server::ExecProcess;
use codex_utils_pty::WINDOWS_PROCESS_OPERATION_TIMEOUT;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio::time::timeout_at;
use tracing::warn;

// This handle coordinates MCP close, retirement, and drop. All native process
// control and reaping remain with the same executor process identity.
#[derive(Clone)]
pub(crate) struct StdioServerProcessHandle {
    pub(super) inner: Arc<StdioServerProcessHandleInner>,
}

pub(super) struct StdioServerProcessHandleInner {
    program_name: Arc<str>,
    pub(super) process: Arc<dyn ExecProcess>,
    terminated: AtomicBool,
    termination_gate: Arc<Semaphore>,
}

impl StdioServerProcessHandle {
    pub(super) fn new(program_name: Arc<str>, process: Arc<dyn ExecProcess>) -> Self {
        Self {
            inner: Arc::new(StdioServerProcessHandleInner {
                program_name,
                process,
                terminated: AtomicBool::new(false),
                termination_gate: Arc::new(Semaphore::new(1)),
            }),
        }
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
            match inner.process.terminate().await {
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

fn termination_timeout() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "MCP stdio process termination was not confirmed before the deadline",
    )
}

impl Drop for StdioServerProcessHandleInner {
    fn drop(&mut self) {
        if self.terminated.load(Ordering::Acquire) {
            return;
        }

        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(target: super::LOG_TARGET, program_name = %self.program_name, "Could not schedule MCP stdio process termination on drop");
            return;
        };
        let process = Arc::clone(&self.process);
        let program_name = Arc::clone(&self.program_name);
        drop(runtime.spawn(async move {
            if let Err(error) = process.terminate().await {
                warn!(target: super::LOG_TARGET, %program_name, %error, "MCP stdio process termination on drop was not confirmed");
            }
        }));
    }
}
