//! Owns the deadline that bounds one client operation.

use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;

use crate::client::CodexClient;
use crate::client::child_shutdown::APP_SERVER_FORCED_SHUTDOWN_TIMEOUT;
use crate::client::child_shutdown::stop_owned_stdio_child;
use crate::client::transport::ClientTransport;

impl CodexClient {
    /// Bounds a finite client operation, including its synchronous child RPC/turn IO.
    /// Expiry terminates this owned stdio server; callers must not treat its remote state as known.
    pub(crate) fn with_operation_deadline<T>(
        &mut self,
        deadline: Instant,
        operation: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let deadline = self
            .operation_deadline
            .map_or(deadline, |prior| prior.min(deadline));
        deadline
            .checked_duration_since(Instant::now())
            .context("smoke operation deadline expired before starting IO")?;
        // Reuse an enclosing watchdog when it already enforces this budget.
        if self
            .operation_deadline
            .is_some_and(|prior| prior <= deadline)
        {
            return operation(self);
        }
        let scoped_output = self.output.with_deadline(Some(deadline));
        let previous_output = std::mem::replace(&mut self.output, scoped_output);
        let result = self.with_new_operation_deadline(deadline, |client| {
            let result = operation(client);
            let displayed = client.output.finish();
            result.and_then(|value| displayed.map(|()| value))
        });
        self.output = previous_output;
        result
    }

    fn with_new_operation_deadline<T>(
        &mut self,
        deadline: Instant,
        operation: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let ClientTransport::Stdio { child, .. } = &self.transport else {
            let previous = self.operation_deadline.replace(deadline);
            let result = operation(self);
            self.operation_deadline = previous;
            anyhow::ensure!(Instant::now() < deadline, "smoke operation deadline expired");
            return result;
        };
        let child = std::sync::Arc::clone(child);
        let cleanup_limit = self.shutdown_deadline;
        let previous = self.operation_deadline.replace(deadline);
        let result = thread::scope(|scope| {
            let (stop_tx, stop_rx) = std::sync::mpsc::channel::<bool>();
            let watchdog = scope.spawn(move || -> Result<()> {
                if matches!(
                    stop_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                    Ok(true) | Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    let mut child = child
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let force_limit = Instant::now() + APP_SERVER_FORCED_SHUTDOWN_TIMEOUT;
                    let force_limit = cleanup_limit.map_or(force_limit, |limit| limit.min(force_limit));
                    stop_owned_stdio_child(&mut child, force_limit)
                        .context("stop timed-out smoke app-server")?;
                }
                Ok(())
            });
            let result = operation(self);
            let expired = Instant::now() >= deadline;
            let _ = stop_tx.send(expired);
            let cleanup = watchdog
                .join()
                .map_err(|_| anyhow::anyhow!("smoke deadline watchdog panicked"))
                .and_then(|result| result);
            if let Err(error) = cleanup {
                tracing::warn!(target: crate::TRACE_TARGET, %error, "operation watchdog cleanup incomplete");
            }
            if expired {
                bail!("smoke operation deadline expired; app-server state may be unknown");
            }
            result
        });
        self.operation_deadline = previous;
        if Instant::now() >= deadline {
            self.shutdown_grace = Duration::ZERO;
        }
        result
    }

    pub(in crate::client) fn check_operation_deadline(&self) -> Result<()> {
        if self
            .operation_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            bail!("smoke operation deadline expired before further IO");
        }
        Ok(())
    }
}
