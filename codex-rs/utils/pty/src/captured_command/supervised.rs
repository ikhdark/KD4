//! Owns driving a captured command from an async caller, without holding a
//! thread of the blocking pool while the command runs.

use std::io;
use std::process::Command;
use std::process::Output;
use std::time::Duration;

use tokio::process::Child;

use crate::ManagedRootProcess;

use super::CaptureFailure;
use super::CapturePolicy;
use super::CapturedOutput;
use super::CapturedStream;
use super::HelperAdmission;

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Run `command` to its end within `timeout`, which also covers the wait for a
/// managed-root slot. Its stdio and creation flags are set here; stdin is closed.
///
/// `accept_stdout` sees the length of stdout as it grows and refuses the run by
/// returning false. Dropping the future ends the process tree.
pub async fn run_supervised(
    command: Command,
    policy: &CapturePolicy,
    timeout: Duration,
    accept_stdout: impl FnMut(u64) -> bool + Send,
) -> Result<Output, CaptureFailure> {
    tokio::time::timeout(timeout, supervise(command, *policy, accept_stdout))
        .await
        .unwrap_or(Err(CaptureFailure::TimedOut { after: timeout, captured: None }))
}

async fn supervise(
    mut command: Command,
    policy: CapturePolicy,
    mut accept_stdout: impl FnMut(u64) -> bool + Send,
) -> Result<Output, CaptureFailure> {
    let managed = match policy.admission {
        HelperAdmission::Counted => Some(
            ManagedRootProcess::reserve_with_reclaim()
                .await
                .map_err(CaptureFailure::Contain)?,
        ),
        HelperAdmission::Uncounted => None,
    };
    let runtime = tokio::runtime::Handle::current();
    let (caller_closed, setup_interest) = tokio::sync::oneshot::channel::<()>();
    // Keep the entire native setup under one blocking owner. A timed-out
    // caller cannot abandon an already-started root without retained cleanup.
    let (mut root, mut captured) = tokio::task::spawn_blocking(move || {
        let managed = match managed {
            Some(managed) => managed,
            None => ManagedRootProcess::contain_uncharged().map_err(CaptureFailure::Contain)?,
        };
        let captured = CapturedOutput::create(&policy).map_err(CaptureFailure::Prepare)?;
        command.stdin(std::process::Stdio::null());
        captured.redirect(&mut command).map_err(CaptureFailure::Prepare)?;
        let check_interest = || {
            if caller_closed.is_closed() {
                Err(CaptureFailure::Cancelled)
            } else {
                Ok(())
            }
        };
        check_interest()?;
        let mut command = tokio::process::Command::from(command);
        command
            .kill_on_drop(true)
            .creation_flags(policy.console.creation_flags());
        let child = command.spawn().map_err(CaptureFailure::Spawn)?;
        let mut root = SupervisedRoot {
            owned: Some((managed, child)),
            attached: false,
            runtime,
        };
        check_interest()?;
        root.attach_and_resume().map_err(CaptureFailure::Contain)?;
        Ok((root, captured))
    })
    .await
    .map_err(|error| CaptureFailure::Prepare(io::Error::other(error)))??;
    drop(setup_interest);

    let (_, child) = root.owned().map_err(CaptureFailure::Poll)?;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status.map_err(CaptureFailure::Poll)?,
            _ = tokio::time::sleep(POLL_INTERVAL) => {
                let extents;
                (captured, extents) = captured.within_limits(None)?;
                if !accept_stdout(extents.stdout) {
                    return Err(CaptureFailure::OutputRefused);
                }
            }
        }
    };
    let (captured, extents) = captured.within_limits(Some(status))?;
    if !accept_stdout(extents.stdout) {
        return Err(CaptureFailure::OutputRefused);
    }
    let output = tokio::task::spawn_blocking(move || captured.read(status, &extents))
        .await
        .map_err(|error| CaptureFailure::Read(CapturedStream::Stdout, io::Error::other(error)))??;
    if policy.descendants.outlive(status) {
        // Timeout and cancellation never reach this transfer of ownership.
        let (managed, _) = root.owned().map_err(CaptureFailure::Release)?;
        managed.preserve_descendants().map_err(CaptureFailure::Release)?;
    }
    // A successful collection already reaped the root. Ordinary Job close
    // still ends descendants unless the policy preserved them.
    drop(root.owned.take());
    Ok(output)
}

struct SupervisedRoot {
    owned: Option<(ManagedRootProcess, Child)>,
    attached: bool,
    runtime: tokio::runtime::Handle,
}

impl SupervisedRoot {
    fn owned(&mut self) -> io::Result<&mut (ManagedRootProcess, Child)> {
        self.owned
            .as_mut()
            .ok_or_else(|| io::Error::other("helper root no longer owned"))
    }

    fn attach_and_resume(&mut self) -> io::Result<()> {
        let (managed, child) = self.owned()?;
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("missing helper process id"))?;
        managed.attach_and_resume(pid)?;
        self.attached = true;
        Ok(())
    }
}

impl Drop for SupervisedRoot {
    fn drop(&mut self) {
        let Some((managed, child)) = self.owned.take() else {
            return;
        };
        // A cancelled observer may drop the guard outside the launch runtime.
        // Both helpers transfer child and admission before returning the wait
        // future. Dropping that future never aborts retained cleanup.
        let _runtime = self.runtime.enter();
        if self.attached {
            drop(managed.terminate_and_reap(child));
        } else {
            drop(managed.cleanup_after_failed_attach(child));
        }
    }
}
