//! Owns running a helper process within a deadline.

use std::process::Command;
#[cfg(windows)]
use std::process::Output;
#[cfg(windows)]
use std::process::Stdio;
#[cfg(windows)]
use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

#[cfg(windows)]
pub(super) fn run_helper_until(mut command: Command, deadline: Instant, capture: bool) -> Result<Output> {
    use std::os::windows::process::CommandExt;
    use std::process::Child;

    // Establish the reaper before spawning, so a timed-out or unreadable
    // helper always has a cleanup owner even if thread creation fails.
    let (reap, pending) = std::sync::mpsc::sync_channel::<Child>(1);
    std::thread::Builder::new()
        .name("app-server-restart-helper-reaper".to_string())
        .spawn(move || {
            if let Ok(mut child) = pending.recv() {
                // On Windows, OS termination continues even if the CLI exits.
                if let Err(error) = child.wait() {
                    tracing::warn!(target: super::LOG_TARGET, pid = child.id(), %error, "restart helper reaping failed");
                }
            }
        })
        .context("start restart helper reaper")?;
    anyhow::ensure!(
        Instant::now() < deadline,
        "restart operation deadline expired before launching helper"
    );
    let mut child = command
        .stdin(Stdio::null())
        .stdout(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(if capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .creation_flags(0x0800_0000)
        .spawn()
        .context("launch restart helper")?;
    let read_output = |reader: Box<dyn std::io::Read + Send>| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            use std::io::Read;
            let mut bytes = Vec::new();
            let result = reader
                .take(8 * 1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .and_then(|_| {
                    if bytes.len() > 8 * 1024 * 1024 {
                        Err(std::io::Error::other("restart helper output exceeds 8 MiB"))
                    } else {
                        Ok(bytes)
                    }
                });
            let _ = sender.send(result);
        });
        receiver
    };
    // Drain while the helper runs, not after waiting for it to exit. Detached
    // readers cannot extend the budget if a descendant retains an output pipe.
    let readers = if capture {
        child.stdout.take().zip(child.stderr.take()).map(|(stdout, stderr)| {
            (read_output(Box::new(stdout)), read_output(Box::new(stderr)))
        })
    } else {
        None
    };
    let status = if capture && readers.is_none() {
        Err(anyhow::anyhow!("restart helper output pipe unavailable"))
    } else {
        wait_helper_until(&mut child, deadline)
    };
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            let pid = child.id();
            // TerminateProcess requests asynchronous termination. Issue it
            // before returning so immediate CLI exit cannot preempt the request.
            let termination = child.kill();
            reap.send(child).context("hand restart helper to reaper")?;
            let state = match termination {
                Ok(()) => format!("termination requested for restart helper pid {pid}; exit not confirmed"),
                Err(error) => format!("termination of restart helper pid {pid} not confirmed: {error}"),
            };
            return Err(error).context(state);
        }
    };
    let Some((stdout, stderr)) = readers else {
        return Ok(Output { status, stdout: Vec::new(), stderr: Vec::new() });
    };
    let read = |receiver: std::sync::mpsc::Receiver<std::io::Result<Vec<u8>>>| -> Result<Vec<u8>> {
        receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .context("restart operation deadline expired draining helper output")?
            .context("read restart helper output")
    };
    Ok(Output {
        status,
        stdout: read(stdout)?,
        stderr: read(stderr)?,
    })
}

#[cfg(windows)]
fn wait_helper_until(
    child: &mut std::process::Child,
    deadline: Instant,
) -> Result<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(
                Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
            ),
            Ok(None) => bail!("restart operation deadline expired"),
            Err(error) => return Err(error).context("inspect restart helper"),
        }
    }
}
