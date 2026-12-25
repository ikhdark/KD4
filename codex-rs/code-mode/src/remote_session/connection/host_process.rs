//! Owns the host child process until it is reaped.

use std::future::Future;
use std::io;

use codex_utils_pty::ManagedRootProcess;
use codex_utils_pty::process_observation::ObservedProcess;
use tokio::io::AsyncBufReadExt;
use tokio::io::BufReader;
use tokio::process::Child;
use tokio::runtime::Handle;
use tracing::warn;

pub(super) struct OwnedHostProcess {
    pub(super) child: Child,
    pub(super) managed: ManagedRootProcess,
    pub(super) observation: ObservedProcess,
    pub(super) attached: bool,
}

/// Keep a post-birth cleanup owner through startup and supervision, even if
/// either future is dropped before its explicit retirement path runs.
pub(super) struct HostProcessGuard {
    pub(super) owned: Option<OwnedHostProcess>,
    pub(super) runtime: Handle,
}

impl HostProcessGuard {
    pub(super) fn owned_mut(&mut self) -> &mut OwnedHostProcess {
        self.owned.as_mut().unwrap_or_else(|| unreachable!("code-mode host still owned"))
    }

    fn start_cleanup(&mut self) -> Option<impl Future<Output = io::Result<()>>> {
        let OwnedHostProcess {
            child,
            managed,
            observation,
            attached,
        } = self.owned.take()?;
        // A caller can drop its pending spawn future outside the process's
        // runtime context. Dispatch cleanup on the original runtime.
        let _runtime = self.runtime.enter();
        Some(managed.cleanup_observed_child(child, observation, attached))
    }

    pub(super) async fn cleanup(mut self) {
        if let Some(cleanup) = self.start_cleanup()
            && let Err(error) = cleanup.await
        {
            warn!(target: super::LOG_TARGET, "code-mode host cleanup: {error}");
        }
    }

    pub(super) fn record_reaped(mut self) {
        if let Some(owned) = self.owned.take() {
            owned.observation.root_reaped();
        }
    }
}

impl Drop for HostProcessGuard {
    fn drop(&mut self) {
        // Dispatch is synchronous; only the caller's bounded waiter is dropped.
        drop(self.start_cleanup());
    }
}

pub(super) async fn drain_host_stderr(stderr: tokio::process::ChildStderr, host_process_id: Option<u32>) {
    const MAX_LINE_BYTES: usize = 16 * 1024;
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut truncated = false;
    loop {
        let bytes = match reader.fill_buf().await {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!(target: super::LOG_TARGET, "failed to read code-mode host stderr: {error}");
                return;
            }
        };
        let newline = bytes.iter().position(|&byte| byte == b'\n');
        let end = newline.unwrap_or(bytes.len());
        let kept = end.min(MAX_LINE_BYTES - line.len());
        line.extend_from_slice(&bytes[..kept]);
        truncated |= kept != end;
        let eof = bytes.is_empty();
        reader.consume(end + usize::from(newline.is_some()));
        if newline.is_some() || (eof && !line.is_empty()) {
            let bytes = if truncated { &line[..] } else { line.strip_suffix(b"\r").unwrap_or(&line) };
            let event = String::from_utf8_lossy(bytes);
            let lossy_utf8 = matches!(&event, std::borrow::Cow::Owned(_));
            tracing::info!(
                target: super::LOG_TARGET, { event.name = "codex.code_mode_host.observation",
                ?host_process_id, host_event = %event, truncated, lossy_utf8 },
                "code-mode host stderr observation"
            );
            line.clear();
            truncated = false;
        }
        if eof {
            return;
        }
    }
}

/// Whether this process is attached to a console, with or without a window.
#[cfg(windows)]
pub(super) fn process_has_console() -> bool {
    let mut process_id = 0;
    // SAFETY: the buffer is the one u32 its length declares; the call only
    // reads this process's console attachment.
    unsafe { windows_sys::Win32::System::Console::GetConsoleProcessList(&mut process_id, 1) != 0 }
}
