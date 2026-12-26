use crate::APP_SERVER_LOG_TARGET;
use crate::outgoing_message::ConnectionId;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;

pub(super) enum NormalDrain {
    Restart,
    Stdio(ConnectionId),
}

#[derive(Default)]
pub(super) struct ShutdownState {
    requested: bool,
    pub(super) forced: bool,
    pub(super) timed_out: bool,
    pub(super) signal_listener_failed: bool,
    pub(super) deadline: Option<tokio::time::Instant>,
    last_logged_running_turn_count: Option<usize>,
}

pub(super) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) enum ShutdownAction {
    Noop,
    Finish,
}

#[derive(Clone, Copy)]
pub(super) enum ShutdownSignal {
    Forceable,
}

pub(super) async fn shutdown_signal() -> IoResult<ShutdownSignal> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {},
        }
        Ok(ShutdownSignal::Forceable)
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .map(|_| ShutdownSignal::Forceable)
}

pub(super) async fn startup_shutdown_signal(
    signal: impl std::future::Future<Output = IoResult<()>>,
) {
    if let Err(error) = signal.await {
        tracing::warn!(target: APP_SERVER_LOG_TARGET, %error, "startup shutdown signal listener failed; continuing admission without it");
        std::future::pending::<()>().await;
    }
}

impl ShutdownState {
    pub(super) fn requested(&self) -> bool {
        self.requested
    }

    pub(super) fn forced(&self) -> bool {
        self.forced
    }

    pub(super) fn on_signal(
        &mut self,
        signal: ShutdownSignal,
        connection_count: usize,
        running_turn_count: usize,
    ) {
        if self.requested {
            if matches!(signal, ShutdownSignal::Forceable) {
                self.forced = true;
            }
            return;
        }

        self.requested = true;
        self.deadline = Some(tokio::time::Instant::now() + SHUTDOWN_TIMEOUT);
        self.last_logged_running_turn_count = None;
        info!(
            target: APP_SERVER_LOG_TARGET,
            "received shutdown signal; entering graceful restart drain (connections={}, runningAssistantTurns={}, new work rejected; completion controls remain available)",
            connection_count, running_turn_count,
        );
    }

    pub(super) fn update(
        &mut self,
        running_turn_count: usize,
        connection_count: usize,
    ) -> ShutdownAction {
        if !self.requested {
            return ShutdownAction::Noop;
        }

        if self
            .deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
        {
            self.forced = true;
            self.timed_out = true;
            warn!(target: APP_SERVER_LOG_TARGET, "app-server shared shutdown deadline expired; forcing cleanup");
        }
        if self.forced || running_turn_count == 0 {
            if self.forced {
                info!(
                    target: APP_SERVER_LOG_TARGET,
                    "forcing restart with {running_turn_count} running assistant turn(s) and {connection_count} connection(s)"
                );
            } else {
                info!(
                    target: APP_SERVER_LOG_TARGET,
                    "shutdown signal restart: no assistant turns running; stopping acceptor and disconnecting {connection_count} connection(s)"
                );
            }
            return ShutdownAction::Finish;
        }

        if self.last_logged_running_turn_count != Some(running_turn_count) {
            info!(
                target: APP_SERVER_LOG_TARGET,
                "shutdown signal restart: waiting for {running_turn_count} running assistant turn(s) to finish"
            );
            self.last_logged_running_turn_count = Some(running_turn_count);
        }

        ShutdownAction::Noop
    }

    pub(super) async fn finish_cleanup(
        &mut self,
        cleanup: impl std::future::Future<Output = ()>,
        signal: impl std::future::Future<Output = IoResult<ShutdownSignal>>,
    ) {
        if self.forced {
            return;
        }
        let deadline = *self
            .deadline
            .get_or_insert_with(|| tokio::time::Instant::now() + SHUTDOWN_TIMEOUT);
        tokio::pin!(cleanup);
        tokio::pin!(signal);
        tokio::select! {
            biased;
            result = &mut signal, if !self.signal_listener_failed => {
                match result {
                    Ok(ShutdownSignal::Forceable) => {
                        self.forced = true;
                        warn!(target: APP_SERVER_LOG_TARGET, "shutdown signal during cleanup; forcing restart");
                    }
                    Err(error) => {
                        self.signal_listener_failed = true;
                        warn!(target: APP_SERVER_LOG_TARGET, %error, "shutdown signal listener failed during cleanup; retaining shared deadline");
                        self.timed_out = tokio::time::timeout_at(deadline, &mut cleanup).await.is_err();
                        self.forced = self.timed_out;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                self.forced = true;
                self.timed_out = true;
                warn!(target: APP_SERVER_LOG_TARGET, "app-server shared shutdown deadline expired during cleanup");
            }
            _ = &mut cleanup => {}
        }
    }
}

pub(super) enum RuntimeTaskOwners {
    Running {
        processor: JoinHandle<()>,
        outbound: JoinHandle<()>,
    },
    StartupFailed {
        error: std::io::Error,
        outbound: Option<JoinHandle<()>>,
    },
}

pub(super) enum RuntimeTaskOwner {
    Stdio(JoinHandle<IoResult<()>>),
    Ordinary(JoinHandle<()>),
}

impl From<JoinHandle<()>> for RuntimeTaskOwner {
    fn from(handle: JoinHandle<()>) -> Self {
        Self::Ordinary(handle)
    }
}

#[derive(Clone, Copy)]
enum RuntimeTask {
    Processor,
    OutboundRouter,
    Transport,
    StdioTransport,
}

impl RuntimeTask {
    fn name(self) -> &'static str {
        match self {
            Self::Processor => "processor",
            Self::OutboundRouter => "outbound router",
            Self::Transport => "transport",
            Self::StdioTransport => "stdio transport",
        }
    }
}

impl RuntimeTaskOwner {
    fn abort_handle(&self) -> tokio::task::AbortHandle {
        match self {
            Self::Ordinary(handle) => handle.abort_handle(),
            Self::Stdio(handle) => handle.abort_handle(),
        }
    }

    async fn join(self) -> Result<IoResult<()>, tokio::task::JoinError> {
        match self {
            Self::Ordinary(handle) => handle.await.map(Ok),
            Self::Stdio(handle) => handle.await,
        }
    }
}

const RUNTIME_FAILURE_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) async fn finish_runtime_task_groups(
    primary: RuntimeTaskOwners,
    transport_shutdown: CancellationToken,
    transport_handles: Vec<RuntimeTaskOwner>,
    force_shutdown: CancellationToken,
    shutdown_timed_out: Arc<AtomicBool>,
    shutdown_observation: impl std::future::Future<Output = bool>,
) -> IoResult<()> {
    use futures::StreamExt;
    use futures::stream::FuturesUnordered;

    let mut owners = FuturesUnordered::new();
    let mut abort_handles = Vec::new();
    let (processor, outbound, mut first_error) = match primary {
        RuntimeTaskOwners::Running {
            processor,
            outbound,
        } => (Some(processor), Some(outbound), None),
        RuntimeTaskOwners::StartupFailed { error, outbound } => {
            transport_shutdown.cancel();
            (None, outbound, Some(error))
        }
    };
    let mut primary_owners = processor.iter().count() + outbound.iter().count();
    let mut failure_deadline = first_error
        .as_ref()
        .map(|_| tokio::time::Instant::now() + RUNTIME_FAILURE_DRAIN_TIMEOUT);
    for (task, handle) in processor
        .map(|handle| (RuntimeTask::Processor, handle.into()))
        .into_iter()
        .chain(outbound.map(|handle| (RuntimeTask::OutboundRouter, handle.into())))
        .chain(transport_handles.into_iter().map(|handle| {
            let task = match &handle {
                RuntimeTaskOwner::Ordinary(_) => RuntimeTask::Transport,
                RuntimeTaskOwner::Stdio(_) => RuntimeTask::StdioTransport,
            };
            (task, handle)
        }))
    {
        abort_handles.push(handle.abort_handle());
        owners.push(async move { (task, handle.join().await) });
    }
    let mut forced = false;
    tokio::pin!(shutdown_observation);
    while !owners.is_empty() {
        let next_owner = async {
            if let Some(deadline) = failure_deadline {
                match tokio::time::timeout_at(deadline, owners.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        for handle in &abort_handles {
                            handle.abort();
                        }
                        failure_deadline = None;
                        owners.next().await
                    }
                }
            } else {
                owners.next().await
            }
        };
        let next = tokio::select! {
            biased;
            timed_out = async {
                tokio::select! {
                    _ = force_shutdown.cancelled() => shutdown_timed_out.load(std::sync::atomic::Ordering::Acquire),
                    timed_out = &mut shutdown_observation => timed_out,
                }
            }, if !forced => {
                forced = true;
                if first_error.is_none() {
                    first_error = Some(std::io::Error::new(
                        if timed_out { ErrorKind::TimedOut } else { ErrorKind::Interrupted },
                        if timed_out {
                            "app-server cleanup deadline expired; cleanup was forced"
                        } else {
                            "app-server cleanup was interrupted by forced shutdown"
                        },
                    ));
                }
                force_shutdown.cancel();
                transport_shutdown.cancel();
                for handle in &abort_handles {
                    handle.abort();
                }
                continue;
            }
            next = next_owner => next,
        };
        let Some((task, result)) = next else { break };
        if matches!(task, RuntimeTask::Processor | RuntimeTask::OutboundRouter) {
            primary_owners -= 1;
        }
        let error = match result {
            Ok(Ok(())) => {
                if primary_owners == 0 {
                    // Healthy processor shutdown still drains outbound terminal output.
                    transport_shutdown.cancel();
                }
                continue;
            }
            Ok(Err(error)) => error,
            Err(error) if forced && error.is_cancelled() => continue,
            Err(error) => std::io::Error::other(error),
        };
        let task = task.name();
        warn!(target: APP_SERVER_LOG_TARGET, task, %error, "app-server runtime task failed");
        if first_error.is_none() {
            first_error = Some(std::io::Error::new(
                error.kind(),
                format!("app-server {task} task failed: {error}"),
            ));
            failure_deadline =
                Some(tokio::time::Instant::now() + RUNTIME_FAILURE_DRAIN_TIMEOUT);
        }
        transport_shutdown.cancel();
    }
    // Retire all task owners before exposing an infrastructure failure to the
    // caller. run_main also shuts down telemetry before propagating this result.
    first_error.map_or(Ok(()), Err)
}

/// Whether the drain finished and the stdio peer, if any, received all output.
pub(super) async fn normal_drain_completed(
    normal_drain_rx: oneshot::Receiver<Option<NormalDrain>>,
    stdio_transport_drain_rx: Option<oneshot::Receiver<ConnectionId>>,
    stdio_outbound_drain_rx: oneshot::Receiver<ConnectionId>,
) -> bool {
    match normal_drain_rx.await.ok().flatten() {
        Some(NormalDrain::Restart) => true,
        Some(NormalDrain::Stdio(connection_id)) => {
            // The owners have joined, so these positive-only receipts cannot
            // wait for another producer. Match this runtime's native generation.
            if let Some(transport_drain) = stdio_transport_drain_rx {
                transport_drain.await.ok() == Some(connection_id)
                    && stdio_outbound_drain_rx.await.ok() == Some(connection_id)
            } else {
                false
            }
        }
        None => false,
    }
}
