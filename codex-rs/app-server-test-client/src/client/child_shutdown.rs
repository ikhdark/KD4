//! Owns stopping the app-server child that this client started.

use std::process::Child;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;

use crate::client::CodexClient;
use crate::client::transport::ClientTransport;

pub(super) const APP_SERVER_FORCED_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

const APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(100);

impl Drop for CodexClient {
    fn drop(&mut self) {
        let ClientTransport::Stdio { child, stdin, .. } = &mut self.transport else {
            return;
        };

        let _ = stdin.take();
        let mut child = child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Give a normal child EOF first. A finite command reserves time for
        // forced termination within the same absolute cleanup allowance.
        let now = Instant::now();
        let grace = if self.shutdown_deadline.is_some() {
            self.shutdown_grace.min(APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL)
        } else {
            self.shutdown_grace
        };
        let cleanup_limit = self.shutdown_deadline.unwrap_or(
            now + grace + APP_SERVER_FORCED_SHUTDOWN_TIMEOUT,
        );
        let grace_limit = (now + grace).min(cleanup_limit);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let output = self.output.with_deadline(Some(cleanup_limit));
                let _ = output.write(format_args!("[codex app-server exited: {status}]\n"));
                let _ = output.finish();
                return;
            }

            let remaining = grace_limit.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL.min(remaining));
        }

        if let Err(error) = stop_owned_stdio_child(&mut child, cleanup_limit) {
            tracing::warn!(target: crate::TRACE_TARGET, %error, "owned app-server cleanup not confirmed");
        }
    }
}

pub(super) fn stop_owned_stdio_child(child: &mut Child, deadline: Instant) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    if let Err(error) = child.kill()
        && child.try_wait()?.is_none()
    {
        return Err(error).context("terminate owned app-server child");
    }
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "timed out reaping owned app-server child");
        thread::sleep(APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL.min(remaining));
    }
}
