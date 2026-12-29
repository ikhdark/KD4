//! One supervised host connection.

use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_code_mode_protocol::host::FramedReader;
use codex_code_mode_protocol::host::FramedWriter;
use codex_code_mode_protocol::host::LifecycleStage;
use codex_code_mode_protocol::host::MAX_IN_FLIGHT_REQUESTS;
use codex_code_mode_protocol::host::MAX_PENDING_DELEGATE_REQUESTS;
use codex_utils_pty::ManagedRootProcess;
use codex_utils_pty::process_observation::ObservedProcess;
use tokio::process::Command;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use self::driver::ConnectionDriver;
use self::driver::DriverCommand;
use self::driver::DriverEvent;
use self::driver::DriverOutgoingFrame;
use self::driver::ExecuteClaims;
pub(super) use self::driver::RemoteSession;
pub(super) use self::driver::SessionCleanup;
pub(super) use self::requests::ControlRequestError;
use self::transport::drive_reader;
use self::transport::drive_writer;
use backend_stall::within_host_budget;
use host_process::HostProcessGuard;
use host_process::OwnedHostProcess;
use host_process::drain_host_stderr;
use host_process::process_has_console;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

mod backend_stall;
mod driver;
mod host_process;
mod requests;
mod transport;

const CONNECTION_DRIVER_CLOSED: &str = "code-mode connection driver closed";
const HOST_CONNECTION_CLOSED: &str = "code-mode host connection closed";

const IPC_CHANNEL_CAPACITY: usize = 128;
// Frames the client can owe the host for work the host admits: a request and
// its cancellation per operation the host runs at once, and a response per
// delegate request it leaves pending. A full queue fails every session on the
// connection, so it must not fill below that bound.
const OUTGOING_FRAME_CAPACITY: usize = 2 * MAX_IN_FLIGHT_REQUESTS + MAX_PENDING_DELEGATE_REQUESTS + 1;
const HOST_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const HOST_RESPONSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const OPEN_SESSION_TIMEOUT: Duration = Duration::from_secs(10);
const TERMINATE_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_SESSION_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct Connection {
    observation: ObservedProcess,
    command_tx: mpsc::Sender<DriverCommand>,
    execute_claims: Arc<ExecuteClaims>,
    idle_shutdown: CancellationToken,
    supervisor: JoinHandle<()>,
    lifecycle: Arc<ConnectionLifecycle>,
}

// Admission closes before the supervisor drains accepted responses. A forced
// retirement also cancels I/O; both paths preserve the first failure.
struct ConnectionLifecycle {
    alive: AtomicBool,
    failure: std::sync::Mutex<Option<String>>,
    cancellation: CancellationToken,
}

struct ConnectionSupervisor {
    process: HostProcessGuard,
    idle_shutdown: CancellationToken,
    event_tx: mpsc::Sender<DriverEvent>,
    lifecycle: Arc<ConnectionLifecycle>,
    driver_task: JoinHandle<()>,
    reader_task: JoinHandle<Result<(), String>>,
    writer_task: JoinHandle<Result<(), String>>,
}

impl Connection {
    pub(super) fn observe_reference(&self) {
        self.observation.reference();
    }

    pub(super) async fn spawn(host_program: &Path) -> Result<Self, String> {
        let mut command = Command::new(host_program);
        // Without a console to inherit, as under a console-less Desktop
        // app-server, Windows opens a visible console for the host (~250 ms
        // per spawn). Inheriting one is ~5 ms faster than a hidden console.
        if !process_has_console() {
            command.creation_flags(/*flags*/ 0x0800_0000); // CREATE_NO_WINDOW
        }
        // The host has no runtime home of its own: it journals where its
        // owner does.
        if let Some(directory) = codex_protocol::timing::observations::journal_directory() {
            command
                .env("CODEX_RUNTIME_OBSERVATIONS", "1")
                .env("CODEX_RUNTIME_OBSERVATIONS_DIR", directory);
        }

        let managed = ManagedRootProcess::reserve_with_reclaim()
            .await
            .map_err(|err| format!("failed to reserve code-mode host process: {err}"))?;
        let runtime = Handle::current();
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| {
                format!(
                    "failed to spawn code-mode host {}: {err}",
                    host_program.display()
                )
            })?;
        let observation = codex_utils_pty::process_observation::observe_process_start(
            "code_mode_host",
            codex_utils_pty::process_observation::ProcessRole::AuxiliaryRoot,
            child.id(),
        );
        let mut process = HostProcessGuard {
            owned: Some(OwnedHostProcess {
                child,
                managed,
                observation: observation.clone(),
                attached: false,
            }),
            runtime,
        };
        let host = process.owned_mut();
        let process_id = host
            .child
            .id()
            .ok_or_else(|| "spawned code-mode host has no process id".to_string())?;

        if let Err(err) = host.managed.attach(process_id) {
            process.cleanup().await;
            return Err(format!(
                "failed to contain code-mode host {}: {err}",
                host_program.display()
            ));
        }
        host.attached = true;

        let host_process_id = host.child.id();
        tracing::debug!(?host_process_id, host_program = %host_program.display(),
            stage = LifecycleStage::Spawned.as_str(), "code-mode host lifecycle");
        if let Some(stderr) = host.child.stderr.take() {
            tokio::spawn(async move {
                drain_host_stderr(stderr, host_process_id).await;
            });
        }

        let stdin = host
            .child
            .stdin
            .take()
            .ok_or_else(|| "spawned code-mode host has no stdin".to_string())?;
        let stdout = host
            .child
            .stdout
            .take()
            .ok_or_else(|| "spawned code-mode host has no stdout".to_string())?;
        let mut reader = FramedReader::new(stdout);
        let mut writer = FramedWriter::new(stdin);
        let handshake = transport::handshake(&mut reader, &mut writer);
        let handshake = within_host_budget("handshake", HOST_HANDSHAKE_TIMEOUT, handshake);
        let handshake_result = match handshake.await {
            Some(result) => result,
            None => {
                process.cleanup().await;
                return Err("timed out in the handshake with the code-mode host".to_string());
            }
        };
        if let Err(err) = handshake_result {
            process.cleanup().await;
            return Err(err);
        }

        tracing::debug!(?host_process_id, stage = LifecycleStage::HandshakeReady.as_str(),
            "code-mode host lifecycle");
        let (command_tx, command_rx) = mpsc::channel(IPC_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(IPC_CHANNEL_CAPACITY);
        let (outgoing_tx, outgoing_rx) = mpsc::channel::<DriverOutgoingFrame>(OUTGOING_FRAME_CAPACITY);
        let lifecycle = Arc::new(ConnectionLifecycle {
            alive: AtomicBool::new(true),
            failure: std::sync::Mutex::new(None),
            cancellation: CancellationToken::new(),
        });

        let writer_cancellation = lifecycle.cancellation.clone();
        let writer_task = tokio::spawn(drive_writer(writer, outgoing_rx, writer_cancellation));

        let reader_events = event_tx.clone();
        let reader_cancellation = lifecycle.cancellation.clone();
        let reader_task =
            tokio::spawn(
                async move { drive_reader(reader, reader_events, reader_cancellation).await },
            );

        let (driver, execute_claims) = ConnectionDriver::new(
            command_rx,
            event_rx,
            event_tx.clone(),
            outgoing_tx,
            Arc::clone(&lifecycle),
        );
        let driver_task = tokio::spawn(driver.run());
        let idle_shutdown = CancellationToken::new();
        let supervisor = tokio::spawn(
            ConnectionSupervisor {
                process,
                idle_shutdown: idle_shutdown.clone(),
                event_tx,
                lifecycle: Arc::clone(&lifecycle),
                driver_task,
                reader_task,
                writer_task,
            }
            .run(),
        );

        Ok(Self {
            observation,
            command_tx,
            execute_claims,
            idle_shutdown,
            supervisor,
            lifecycle,
        })
    }

    /// Only the final binding, after an acknowledged session shutdown and pool
    /// release, can close the host's input. Other bindings still own their IPC.
    pub(super) async fn finish_if_idle(self: Arc<Self>) {
        if let Some(mut connection) = Arc::into_inner(self) {
            connection.idle_shutdown.cancel();
            if let Err(error) = (&mut connection.supervisor).await {
                tracing::warn!(%error, "code-mode host supervisor stopped during shutdown");
            }
        }
    }

    pub(super) fn is_alive(&self) -> bool {
        if self.command_tx.is_closed() {
            self.lifecycle
                .mark_dead(CONNECTION_DRIVER_CLOSED.to_string());
        }
        self.lifecycle.is_alive()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.lifecycle
            .retire(HOST_CONNECTION_CLOSED.to_string());
    }
}

impl ConnectionSupervisor {
    async fn run(mut self) {
        let mut root_reaped = false;
        let mut reader_finished = false;
        let mut driver_finished = false;
        let reason = tokio::select! {
            biased;
            _ = self.lifecycle.cancellation.cancelled() => self.lifecycle.failure_message(),
            _ = self.idle_shutdown.cancelled() => {
                // Dropping the writer gives the idle host EOF. Forced cleanup below
                // still owns a stalled host; never reinterpret its exit code.
                self.lifecycle.retire(HOST_CONNECTION_CLOSED.to_string());
                root_reaped = matches!(
                    tokio::time::timeout(HOST_RESPONSE_DRAIN_TIMEOUT, self.process.owned_mut().child.wait()).await,
                    Ok(Ok(_))
                );
                self.lifecycle.failure_message()
            }
            result = &mut self.driver_task => {
                driver_finished = true;
                match result {
                    Ok(()) => "code-mode connection driver exited unexpectedly".to_string(),
                    Err(err) => format!("code-mode connection driver task failed: {err}"),
                }
            },
            result = &mut self.reader_task => {
                reader_finished = true;
                task_failure("reader", result)
            },
            result = &mut self.writer_task => task_failure("writer", result),
            result = self.process.owned_mut().child.wait() => {
                match result {
                    Ok(status) => {
                        root_reaped = true;
                        format!("code-mode host exited with status {status}")
                    }
                    Err(err) => format!("failed waiting for code-mode host: {err}"),
                }
            }
        };
        self.lifecycle.mark_dead(reason.clone());
        if !driver_finished && !self.lifecycle.cancellation.is_cancelled() {
            // Exit closes admission, not response custody. Drain stdout before
            // queueing retirement behind the reader's already-decoded messages.
            // Inherited pipes or a stuck driver must not delay explicit teardown.
            let drain = drain_host_responses(
                reader_finished, &mut self.reader_task, &self.event_tx,
                &mut self.driver_task, reason,
            );
            tokio::select! {
                biased;
                _ = self.lifecycle.cancellation.cancelled() => {},
                _ = tokio::time::timeout(HOST_RESPONSE_DRAIN_TIMEOUT, drain) => {},
            }
        }
        self.lifecycle.cancellation.cancel();
        if root_reaped {
            self.process.record_reaped();
        } else {
            self.process.cleanup().await;
        }
    }
}

async fn drain_host_responses(
    reader_finished: bool,
    reader_task: &mut JoinHandle<Result<(), String>>,
    events: &mpsc::Sender<DriverEvent>,
    driver_task: &mut JoinHandle<()>,
    reason: String,
) {
    if !reader_finished {
        let _ = reader_task.await;
    }
    let _ = events.send(DriverEvent::Failed(reason)).await;
    let _ = driver_task.await;
}

fn task_failure(
    task_name: &str,
    result: Result<Result<(), String>, tokio::task::JoinError>,
) -> String {
    match result {
        Ok(Ok(())) => format!("code-mode connection {task_name} exited unexpectedly"),
        Ok(Err(err)) => err,
        Err(err) => format!("code-mode connection {task_name} task failed: {err}"),
    }
}

impl ConnectionLifecycle {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn mark_dead(&self, reason: String) -> String {
        let mut failure = self
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let reason = failure.get_or_insert(reason);
        self.alive.store(false, Ordering::Release);
        reason.clone()
    }

    fn retire(&self, reason: String) {
        self.mark_dead(reason);
        self.cancellation.cancel();
    }

    fn failure_message(&self) -> String {
        self.failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| HOST_CONNECTION_CLOSED.to_string())
    }
}
