//! Owns a launched hook's process tree until it is confirmed ended.

use std::io;
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use tokio::process::ChildStderr;
use tokio::process::ChildStdin;
use tokio::process::ChildStdout;
use tokio::task::JoinHandle;
use tokio::time::Instant as TokioInstant;
use tokio::time::timeout_at;
use tracing::Span;

const HOOK_TERMINATION_TIMEOUT: Duration = Duration::from_secs(2);

// This wrapper is transferred from the blocking spawn worker to the waiter.
// Dropping either side without accepting the handoff starts retained cleanup;
// admission does not get released merely because the caller stopped waiting.
type HookChild = tokio::process::Child;

pub(super) struct HookProcess {
    running: Option<RunningHook>,
    runtime: tokio::runtime::Handle,
}

impl HookProcess {
    pub(super) fn new(
        child: HookChild,
        managed: codex_utils_pty::ManagedRootProcess,
        runtime: tokio::runtime::Handle,
        #[cfg(windows)] plugin_snapshot: Option<Arc<super::super::plugin_trust::snapshot::PluginSnapshot>>,
    ) -> Self {
        Self {
            running: Some(RunningHook {
                child,
                #[cfg(windows)]
                managed: HookJobTermination::new(managed),
                #[cfg(windows)]
                _plugin_snapshot: plugin_snapshot,
            }),
            runtime,
        }
    }

    #[cfg(windows)]
    pub(super) fn running(&self) -> &RunningHook {
        self.running.as_ref().unwrap_or_else(|| unreachable!("owned hook process"))
    }

    pub(super) fn running_mut(&mut self) -> &mut RunningHook {
        self.running.as_mut().unwrap_or_else(|| unreachable!("owned hook process"))
    }

    pub(super) fn reaped(&mut self) {
        self.running = None;
    }

    fn spawn_cleanup(&mut self) -> Option<JoinHandle<Option<ExitStatus>>> {
        let running = self.running.take()?;
        Some(self.runtime.spawn(running.terminate_and_reap()))
    }

    pub(super) async fn cleanup(mut self) -> Option<ExitStatus> {
        let elapsed = Instant::now();
        let deadline = TokioInstant::now() + HOOK_TERMINATION_TIMEOUT;
        let mut cleanup = self.spawn_cleanup()?;
        let status = match timeout_at(deadline, &mut cleanup).await {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                tracing::warn!(target: super::LOG_TARGET, "hook process cleanup task failed: {err}");
                None
            }
            Err(_) => {
                tracing::warn!(target: super::LOG_TARGET, "timed out waiting for retained hook process cleanup");
                None
            }
        };
        let duration_ms = elapsed.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        Span::current().record("hook.cleanup_duration_ms", duration_ms);
        status
    }
}

impl Drop for HookProcess {
    fn drop(&mut self) {
        // Dropping the join handle does not cancel the cleanup owner.
        drop(self.spawn_cleanup());
    }
}

pub(super) struct RunningHook {
    pub(super) child: HookChild,
    #[cfg(windows)]
    pub(super) managed: HookJobTermination,
    // The exact version survives a cancelled caller and retained Job cleanup.
    #[cfg(windows)]
    _plugin_snapshot: Option<Arc<super::super::plugin_trust::snapshot::PluginSnapshot>>,
}

pub(super) struct HookPipes {
    pub(super) stdin: Option<ChildStdin>,
    pub(super) stdout: ChildStdout,
    pub(super) stderr: ChildStderr,
}

impl RunningHook {
    pub(super) fn take_pipes(&mut self) -> io::Result<HookPipes> {
        let stdin = self.child.stdin.take();
        let stdout = self
            .child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("stdout was unavailable"))?;
        let stderr = self
            .child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("stderr was unavailable"))?;
        Ok(HookPipes {
            stdin,
            stdout,
            stderr,
        })
    }

    pub(super) async fn wait_for_tree(&mut self, root_status: &mut Option<ExitStatus>) -> io::Result<()> {
        *root_status = Some(self.child.wait().await?);
        #[cfg(windows)]
        self.managed.terminate().await?;
        Ok(())
    }

    async fn terminate_and_reap(mut self) -> Option<ExitStatus> {
        // Send the root kill immediately, rather than waiting out the Job
        // termination budget before trying the fallback. Waiting for both
        // operations happens under one caller budget; this task retains custody.
        // On Windows forced termination can report an ordinary-looking
        // numeric exit code. Only a status observed before our kill is
        // authoritative for interpreting hook decisions.
        let before_kill = self.child.try_wait().ok().flatten();
        Self::log_root_kill(self.child.start_kill());
        #[cfg(windows)]
        if let Err(err) = self.managed.terminate().await {
            tracing::warn!(target: super::LOG_TARGET, "failed to terminate hook process Job Object: {err:?}");
        }
        if let Err(err) = self.child.wait().await {
            tracing::warn!(target: super::LOG_TARGET, "failed to reap hook process: {err:?}");
        }
        before_kill
    }

    fn log_root_kill(result: io::Result<()>) {
        if let Err(err) = result
            && err.kind() != io::ErrorKind::InvalidInput
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(target: super::LOG_TARGET, "failed to kill hook process: {err:?}");
        }
    }
}

// The normal wait and its timeout recovery must observe the same native
// termination attempt. Dropping their wait future leaves the blocking owner
// in custody of the job and its admission.
#[cfg(windows)]
pub(super) struct HookJobTermination {
    pub(super) root: Arc<codex_utils_pty::ManagedRootProcess>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

#[cfg(windows)]
impl HookJobTermination {
    pub(super) fn new(root: codex_utils_pty::ManagedRootProcess) -> Self {
        Self {
            root: Arc::new(root),
            worker: None,
        }
    }

    async fn terminate(&mut self) -> io::Result<()> {
        let worker = self.worker.get_or_insert_with(|| {
            let root = Arc::clone(&self.root);
            tokio::task::spawn_blocking(move || root.terminate())
        });
        let result = worker.await;
        self.worker = None;
        result.map_err(io::Error::other)?
    }
}
