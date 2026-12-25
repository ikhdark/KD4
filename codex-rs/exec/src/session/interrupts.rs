//! Owns how the first and second interrupt bound every later wait of a session.

use codex_app_server_protocol_types::TurnInterruptResponse;
use tokio::sync::mpsc;
use tracing::Instrument;
use tracing::warn;

pub(super) type PendingInterrupt = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<TurnInterruptResponse, String>> + Send>,
>;

#[derive(Debug)]
pub(crate) struct ExecForcedShutdown(pub(super) String);

impl std::fmt::Display for ExecForcedShutdown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ExecForcedShutdown {}

pub(super) struct ExecInterrupts {
    interrupt_rx: mpsc::Receiver<()>,
    pub(super) requested: bool,
    channel_closed: bool,
    interrupt_dispatched: bool,
    pending: Option<PendingInterrupt>,
    deadline: Option<tokio::time::Instant>,
    pub(super) forced: Option<String>,
}

impl ExecInterrupts {
    /// Watch for interrupts until this owner is dropped.
    pub(super) fn listen() -> Self {
        // Only the first and second pending signals change shutdown behavior.
        let (interrupt_tx, interrupt_rx) = mpsc::channel::<()>(2);
        tokio::spawn(
            async move {
                while tokio::signal::ctrl_c().await.is_ok() {
                    tracing::debug!(target: crate::EXEC_LOG_TARGET, "Keyboard interrupt");
                    match interrupt_tx.try_send(()) {
                        Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                        Err(mpsc::error::TrySendError::Closed(())) => break,
                    }
                }
            }
            .in_current_span(),
        );
        Self {
            interrupt_rx,
            requested: false,
            channel_closed: false,
            interrupt_dispatched: false,
            pending: None,
            deadline: None,
            forced: None,
        }
    }

    /// All post-listener waits share the same deadline. If the first signal
    /// arrives during turn/start, arm the deadline immediately; dispatch
    /// turn/interrupt once the newly reserved ID is known.
    pub(super) async fn wait_for<T>(
        &mut self,
        operation: impl std::future::Future<Output = T>,
        mut request_interrupt: impl FnMut() -> Option<PendingInterrupt>,
    ) -> Result<T, String> {
        if let Some(reason) = &self.forced {
            return Err(reason.clone());
        }
        tokio::pin!(operation);
        let reason = loop {
            if self.requested && !self.interrupt_dispatched
                && let Some(request) = request_interrupt()
            {
                self.interrupt_dispatched = true;
                self.pending = Some(request);
            }
            tokio::select! {
                biased;
                _ = async {
                    match self.deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => break "interruption deadline expired; turn or shutdown settlement remains unconfirmed",
                signal = self.interrupt_rx.recv(), if !self.channel_closed => {
                    if signal.is_none() {
                        self.channel_closed = true;
                    } else if self.requested {
                        break "second interrupt requested forced shutdown; turn or shutdown settlement remains unconfirmed";
                    } else {
                        self.requested = true;
                        self.deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(10));
                    }
                }
                result = async {
                    match self.pending.as_mut() {
                        Some(interrupt) => interrupt.await,
                        None => std::future::pending().await,
                    }
                }, if self.pending.is_some() => {
                    self.pending = None;
                    if let Err(error) = result { warn!(target: crate::EXEC_LOG_TARGET, "turn/interrupt failed: {error}"); }
                }
                result = &mut operation => return Ok(result),
            }
        };
        self.forced = Some(reason.to_owned());
        Err(reason.to_owned())
    }
}
