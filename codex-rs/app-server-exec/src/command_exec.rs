use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol_types::CommandExecOutputDeltaNotification;
use codex_app_server_protocol_types::CommandExecOutputStream;
use codex_app_server_protocol_types::CommandExecResizeParams;
use codex_app_server_protocol_types::CommandExecResizeResponse;
use codex_app_server_protocol_types::CommandExecResponse;
use codex_app_server_protocol_types::CommandExecTerminateParams;
use codex_app_server_protocol_types::CommandExecTerminateResponse;
use codex_app_server_protocol_types::CommandExecWriteParams;
use codex_app_server_protocol_types::CommandExecWriteResponse;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::PtyTerminalSize;
use codex_app_server_protocol_types::ServerNotification;
use codex_core::exec::ExecExpiration;
use codex_core::exec::ExecExpirationOutcome;
use codex_core::exec::IO_DRAIN_TIMEOUT_MS;
use codex_core::sandboxing::ExecRequest;
use codex_protocol::exec_output::bytes_to_string_smart_with_truncation;
use codex_utils_pty::ProcessHandle;
use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::StdinSendError;
use codex_utils_pty::TerminalSize;
use tokio::sync::Mutex;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::capacity_error;
use codex_app_server_rpc::error_code::internal_error;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;
use codex_app_server_rpc::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;

const EXEC_TIMEOUT_EXIT_CODE: i32 = 124;
const MAX_PENDING_STDIN_WRITES: usize = 32;
// Decoded application-RPC input that has not yet reached PTY custody. The
// command and process RPCs share this independently bounded staging budget.
const MAX_PENDING_DECODED_STDIN_BYTES: usize = 32 * 1024 * 1024;
static PENDING_DECODED_STDIN: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_PENDING_DECODED_STDIN_BYTES)));
const OUTPUT_CHUNK_SIZE_HINT: usize = 64 * 1024;
const OUTPUT_DELIVERY_MAX_QUEUED_BYTES: usize = 256 * 1024;
const OUTPUT_DELIVERY_QUEUE_ITEMS: usize = 256;
const OUTPUT_DELIVERY_EVENT_OVERHEAD_BYTES: usize = 1024;
// Leaves ample room for a coalesced output batch and its envelope, and for
// the connection's control RPC envelope even with JSON escaping.
const MAX_COMMAND_PROCESS_ID_BYTES: usize = 8 * 1024;
pub(crate) const EXEC_SESSIONS_PER_CONNECTION: usize = 128;
pub(crate) const EXEC_SESSIONS_PER_SERVER: usize = 1024;

pub(crate) struct OutputByteCap {
    limit: Option<usize>,
    retained: usize,
    truncated: bool,
}

impl OutputByteCap {
    pub(crate) fn new(limit: Option<usize>) -> Self {
        Self {
            limit,
            retained: 0,
            truncated: false,
        }
    }

    pub(crate) fn accept<'a>(&mut self, chunk: &'a [u8]) -> (&'a [u8], bool) {
        let Some(limit) = self.limit else {
            self.retained = self.retained.saturating_add(chunk.len());
            return (chunk, false);
        };
        let retained_len = limit.saturating_sub(self.retained).min(chunk.len());
        self.retained = self.retained.saturating_add(retained_len);
        let observed_excess = retained_len < chunk.len();
        let newly_truncated = observed_excess && !self.truncated;
        self.truncated |= observed_excess;
        (&chunk[..retained_len], newly_truncated)
    }

    pub(crate) fn truncated(&self) -> bool {
        self.truncated
    }
}

/// Requests process-tree termination on the blocking pool.
///
/// On Windows `request_terminate` waits (up to seconds) for the job to empty
/// while holding the terminator lock; supervision loops must not stall a
/// runtime worker shared with unrelated requests. The caller still awaits the
/// outcome, so termination ordering and reported errors are unchanged.
pub(crate) async fn request_terminate_off_runtime(session: &Arc<ProcessHandle>) -> std::io::Result<()> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || session.request_terminate())
        .await
        .unwrap_or_else(|error| {
            Err(std::io::Error::other(format!("process termination worker failed: {error}")))
        })
}

pub(crate) enum NativeExitObservation {
    Exited(i32),
    Lost,
}

pub(crate) async fn observe_process_exit(
    session: &ProcessHandle,
    exit_rx: oneshot::Receiver<i32>,
) -> NativeExitObservation {
    if let Some(code) = session.exit_code() {
        return NativeExitObservation::Exited(code);
    }
    match exit_rx.await.ok().or_else(|| session.exit_code()) {
        Some(code) => NativeExitObservation::Exited(code),
        None => NativeExitObservation::Lost,
    }
}

/// A closed exit-status channel is not a custody receipt. Only an observed
/// root status or confirmed native tree termination can settle this owner.
pub(crate) async fn recover_unobserved_process_exit(session: &Arc<ProcessHandle>) -> Option<i32> {
    let mut can_terminate = true;
    let mut warned = false;
    loop {
        if let Some(code) = session.exit_code() {
            return Some(code);
        }
        if session.termination_is_confirmed() {
            return None;
        }
        if can_terminate {
            match request_terminate_off_runtime(session).await {
                Ok(()) if session.termination_is_confirmed() => return session.exit_code(),
                Ok(()) => {}
                Err(error) => {
                    if !warned {
                        tracing::warn!(%error, cleanup_pending = true,
                            "native exit recovery could not confirm termination");
                        warned = true;
                    }
                    can_terminate = error.kind() != std::io::ErrorKind::Unsupported;
                    if !can_terminate && session.exit_observation_lost() {
                        // Unix ECHILD disarms numeric group control permanently:
                        // signalling a recycled PID/PGID would be unsafe. Keep
                        // the owner and reservation until the server is torn down.
                        return std::future::pending().await;
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Validate command argv at an app-server request boundary.
///
/// Execution managers only accept requests produced by those boundaries and
/// may rely on the first argv entry being present.
pub(crate) fn validate_command_argv(command: &[String]) -> Result<(), JSONRPCErrorError> {
    if command.is_empty() {
        return Err(invalid_request("command must not be empty"));
    }
    Ok(())
}


/// Apply the same workload policy as the model command tools. Request shape,
/// privileges and lifecycle admission remain owned by their existing paths.
pub(crate) async fn enforce_command_admission(
    command: &[String],
    cwd: &std::path::Path,
) -> Result<(), JSONRPCErrorError> {
    if let Some(reason) = codex_core::full_dot_five_argv_refusal(command, Some(cwd))
        .await
        .map_err(|error| internal_error(format!("command policy worker failed: {error}")))?
    {
        return Err(invalid_request(reason));
    }
    Ok(())
}

pub(crate) trait ConnectionSessionKey: Eq + std::hash::Hash {
    fn connection_id(&self) -> ConnectionId;
}

/// Session ownership is indexed by connection so close never scans or clones
/// another connection's process keys under the shared admission lock.
pub(crate) struct ConnectionSessionMap<K, V> {
    connections: HashMap<ConnectionId, HashMap<K, V>>,
    len: usize,
}

impl<K, V> Default for ConnectionSessionMap<K, V> {
    fn default() -> Self {
        Self {
            connections: HashMap::new(),
            len: 0,
        }
    }
}

impl<K: ConnectionSessionKey, V> ConnectionSessionMap<K, V> {
    fn contains_key(&self, key: &K) -> bool { self.get(key).is_some() }
    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.connections.get(&key.connection_id())?.get(key)
    }
    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        let previous = self
            .connections
            .entry(key.connection_id())
            .or_default()
            .insert(key, value);
        if previous.is_none() {
            self.len += 1;
        }
        previous
    }
    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        let connection_id = key.connection_id();
        let entries = self.connections.get_mut(&connection_id)?;
        let removed = entries.remove(key);
        if removed.is_some() {
            self.len -= 1;
        }
        if entries.is_empty() {
            self.connections.remove(&connection_id);
        }
        removed
    }
    /// Names the bound a new entry owned by `connection_id` would exceed, so an
    /// admitting caller can refuse it before registering. Server scope wins.
    pub(crate) fn admission_limit(
        &self,
        connection_id: ConnectionId,
        per_connection: usize,
        per_server: usize,
    ) -> Option<&'static str> {
        if self.len >= per_server {
            Some("server")
        } else if self
            .connections
            .get(&connection_id)
            .is_some_and(|entries| entries.len() >= per_connection)
        {
            Some("connection")
        } else {
            None
        }
    }
    pub(crate) fn connection_values_mut(
        &mut self,
        connection_id: ConnectionId,
    ) -> impl Iterator<Item = &mut V> {
        self.connections
            .get_mut(&connection_id)
            .into_iter()
            .flat_map(HashMap::values_mut)
    }
}

// A closed connection drops its control endpoints but keeps each reservation
// until the owning run has settled.
type CommandExecSessions = ConnectionSessionMap<ConnectionProcessId, Option<CommandExecSession>>;

#[derive(Clone)]
pub(crate) struct CommandExecManager {
    sessions: Arc<Mutex<CommandExecSessions>>,
    run_tasks: tokio_util::task::TaskTracker,
    next_generated_process_id: Arc<AtomicI64>,
}

impl Default for CommandExecManager {
    fn default() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(ConnectionSessionMap::default())),
            run_tasks: tokio_util::task::TaskTracker::new(),
            next_generated_process_id: Arc::new(AtomicI64::new(1)),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ConnectionProcessId {
    connection_id: ConnectionId,
    process_id: InternalProcessId,
}

impl ConnectionSessionKey for ConnectionProcessId {
    fn connection_id(&self) -> ConnectionId { self.connection_id }
}

#[derive(Clone)]
enum CommandExecSession {
    Active {
        control_tx: mpsc::Sender<CommandControlRequest>,
        write_tx: mpsc::Sender<StdinWriteRequest>,
        write_slots: Arc<Semaphore>,
        tty: bool,
    },
}

enum CommandControl {
    Resize { size: TerminalSize },
    Terminate,
}

struct CommandControlRequest {
    control: CommandControl,
    response_tx: Option<oneshot::Sender<Result<(), JSONRPCErrorError>>>,
}

#[derive(Default)]
pub(crate) struct PendingStdinDelta {
    bytes: Vec<u8>,
    pending: Option<OwnedSemaphorePermit>,
}

pub(crate) struct StdinWriteRequest {
    pub(crate) delta: PendingStdinDelta,
    pub(crate) close_stdin: bool,
    pub(crate) response_tx: Option<oneshot::Sender<Result<(), JSONRPCErrorError>>>,
}

pub(crate) struct StartCommandExecParams {
    pub(crate) outgoing: Arc<OutgoingMessageSender>,
    pub(crate) request_id: ConnectionRequestId,
    pub(crate) process_id: Option<String>,
    pub(crate) exec_request: ExecRequest,
    pub(crate) tty: bool,
    pub(crate) stream_stdin: bool,
    pub(crate) stream_stdout_stderr: bool,
    pub(crate) output_bytes_cap: Option<usize>,
    pub(crate) size: Option<TerminalSize>,
}

struct RunCommandParams {
    outgoing: Arc<OutgoingMessageSender>,
    request_id: ConnectionRequestId,
    process_id: Option<String>,
    spawned: SpawnedProcess,
    control_rx: mpsc::Receiver<CommandControlRequest>,
    write_rx: mpsc::Receiver<StdinWriteRequest>,
    stream_stdin: bool,
    stream_stdout_stderr: bool,
    expiration: ExecExpiration,
    output_bytes_cap: Option<usize>,
    connection_cancellation: CancellationToken,
}

struct CommandTerminalCleanup {
    sessions: Arc<Mutex<CommandExecSessions>>,
    process_key: ConnectionProcessId,
}

impl CommandTerminalCleanup {
    async fn release(self) {
        self.sessions.lock().await.remove(&self.process_key);
    }
}

struct SpawnProcessOutputParams {
    process_id: Option<String>,
    output_rx: mpsc::Receiver<Vec<u8>>,
    stdio_timeout_rx: watch::Receiver<bool>,
    abandon_capture: CancellationToken,
    delivery_relay: Option<OutputDeliveryRelay>,
    stream: CommandExecOutputStream,
    stream_output: bool,
    output_bytes_cap: Option<usize>,
}

struct CapturedOutput {
    bytes: Vec<u8>,
    cap_reached: bool,
    drain_timed_out: bool,
    reached_eof: bool,
}

#[derive(Clone)]
struct OutputDeliveryRelay {
    tx: mpsc::Sender<QueuedOutputDelivery>,
    byte_budget: Arc<Semaphore>,
    capacity_changed: Arc<tokio::sync::Notify>,
    settlement: watch::Sender<Option<tokio::time::Instant>>,
    stop_admission: CancellationToken,
}

struct QueuedOutputDelivery {
    notification: CommandExecOutputDeltaNotification,
    _byte_permit: OwnedSemaphorePermit,
}

#[derive(Default)]
struct UndeliveredOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_cap_reached: bool,
    stderr_cap_reached: bool,
}

impl UndeliveredOutput {

    fn append(&mut self, stream: CommandExecOutputStream, bytes: &[u8]) {
        match stream {
            CommandExecOutputStream::Stdout => self.stdout.extend_from_slice(bytes),
            CommandExecOutputStream::Stderr => self.stderr.extend_from_slice(bytes),
        }
    }

    fn append_tail(&mut self, tail: Self) {
        self.stdout_cap_reached |= tail.stdout_cap_reached;
        self.stderr_cap_reached |= tail.stderr_cap_reached;
        if self.stdout.is_empty() { self.stdout = tail.stdout; } else { self.stdout.extend(tail.stdout); }
        if self.stderr.is_empty() { self.stderr = tail.stderr; } else { self.stderr.extend(tail.stderr); }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum InternalProcessId {
    Generated(i64),
    Client(String),
}

impl InternalProcessId {
    fn error_repr(&self) -> String {
        match self {
            Self::Generated(id) => id.to_string(),
            Self::Client(id) => serde_json::to_string(id).unwrap_or_else(|_| format!("{id:?}")),
        }
    }
}

impl CommandExecManager {
    pub(crate) async fn start_with_gate(
        &self,
        params: StartCommandExecParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<(), JSONRPCErrorError> {
        let StartCommandExecParams {
            outgoing,
            request_id,
            process_id,
            exec_request,
            tty,
            stream_stdin,
            stream_stdout_stderr,
            output_bytes_cap,
            size,
        } = params;
        let connection_cancellation = rpc_gate.cancellation_token().child_token();
        // Register before spawning, under the connection's admission fence.
        // The token follows the run owner through child exit, output and reply.
        let run_owner = rpc_gate
            .try_commit(|| self.run_tasks.token())
            .ok_or_else(|| invalid_request("connection is closed"))?;
        if process_id.is_none() && (tty || stream_stdin || stream_stdout_stderr) {
            return Err(invalid_request(
                "command/exec tty or streaming requires a client-supplied processId",
            ));
        }
        if process_id
            .as_ref()
            .is_some_and(|id| id.len() > MAX_COMMAND_PROCESS_ID_BYTES)
        {
            return Err(invalid_params(format!(
                "command/exec processId must be at most {MAX_COMMAND_PROCESS_ID_BYTES} UTF-8 bytes"
            )));
        }
        let process_id = process_id.map_or_else(
            || {
                InternalProcessId::Generated(
                    self.next_generated_process_id
                        .fetch_add(1, Ordering::Relaxed),
                )
            },
            InternalProcessId::Client,
        );
        let process_key = ConnectionProcessId {
            connection_id: request_id.connection_id,
            process_id: process_id.clone(),
        };

        let ExecRequest {
            command,
            cwd,
            env,
            expiration,
            sandbox: _sandbox,
            arg0,
            ..
        } = exec_request;
        // TODO(anp): Keep PathUri through the local command launch boundary.
        let cwd = cwd
            .to_abs_path()
            .map_err(|err| invalid_request(format!("invalid command cwd: {err}")))?;

        let stream_stdin = tty || stream_stdin;
        let stream_stdout_stderr = tty || stream_stdout_stderr;
        let (control_tx, control_rx) = mpsc::channel(32);
        // Stdin writes preserve ordered backpressure on a dedicated worker so a
        // slow child cannot block terminate, resize, expiration, or exit handling.
        let (write_tx, write_rx) = mpsc::channel(MAX_PENDING_STDIN_WRITES);
        let write_slots = Arc::new(Semaphore::new(MAX_PENDING_STDIN_WRITES));
        let notification_process_id = match &process_id {
            InternalProcessId::Generated(_) => None,
            InternalProcessId::Client(process_id) => Some(process_id.clone()),
        };

        let sessions = Arc::clone(&self.sessions);
        {
            let mut sessions = self.sessions.lock().await;
            rpc_gate
                .try_commit(|| {
                    if sessions.contains_key(&process_key) {
                        return Err(invalid_request(format!(
                            "duplicate active command/exec process id: {}",
                            process_key.process_id.error_repr(),
                        )));
                    }
                    if let Some(scope) = sessions.admission_limit(
                        process_key.connection_id,
                        EXEC_SESSIONS_PER_CONNECTION,
                        EXEC_SESSIONS_PER_SERVER,
                    ) {
                        return Err(capacity_error(
                            "commandExecCapacity",
                            scope,
                            "command capacity reached; wait for a command to exit or terminate one before retrying",
                        ));
                    }
                    sessions.insert(
                        process_key.clone(),
                        Some(CommandExecSession::Active {
                            control_tx,
                            write_tx,
                            write_slots,
                            tty,
                        }),
                    );
                    Ok(())
                })
                .ok_or_else(|| invalid_request("connection is closed"))??;
        }
        // Native spawn and handoff must survive cancellation of the RPC waiter.
        let spawn_owner = tokio::spawn(async move {
            let terminal_cleanup = CommandTerminalCleanup {
                sessions,
                process_key,
            };
            let spawned = match command.split_first() {
                Some((program, args)) => {
                    let result = if tty {
                        codex_utils_pty::spawn_pty_process(
                            program,
                            args,
                            cwd.as_path(),
                            &env,
                            &arg0,
                            size.unwrap_or_default(),
                        )
                        .await
                    } else if stream_stdin {
                        codex_utils_pty::spawn_pipe_process(program, args, cwd.as_path(), &env, &arg0)
                            .await
                    } else {
                        codex_utils_pty::spawn_pipe_process_no_stdin(
                            program, args, cwd.as_path(), &env, &arg0,
                        )
                        .await
                    };
                    result.map_err(|err| internal_error(format!("failed to spawn command: {err}")))
                }
                None => Err(internal_error("validated command unexpectedly empty")),
            };
            let spawned = match spawned {
                Ok(spawned) => spawned,
                Err(error) => {
                    let _run_owner = run_owner;
                    drop(control_rx);
                    drop(write_rx);
                    outgoing.send_error(request_id, error).await;
                    terminal_cleanup.release().await;
                    return;
                }
            };

            tokio::spawn(async move {
                let _run_owner = run_owner;
                run_command(RunCommandParams {
                    outgoing,
                    request_id,
                    process_id: notification_process_id,
                    spawned,
                    control_rx,
                    write_rx,
                    stream_stdin,
                    stream_stdout_stderr,
                    expiration,
                    output_bytes_cap,
                    connection_cancellation,
                })
                .await;
                // The terminal send has settled and the run no longer owns the
                // native process. Only now can this connection reuse the ID.
                terminal_cleanup.release().await;
            });
        });
        spawn_owner
            .await
            .map_err(|err| internal_error(format!("command spawn owner failed: {err}")))
    }


    pub(crate) async fn write_with_gate(
        &self,
        outgoing: Arc<OutgoingMessageSender>,
        request_id: ConnectionRequestId,
        params: CommandExecWriteParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<(), JSONRPCErrorError> {
        if params.delta_base64.is_none() && !params.close_stdin {
            return Err(invalid_params(
                "command/exec/write requires deltaBase64 or closeStdin",
            ));
        }

        if let Some(encoded) = params.delta_base64.as_deref() {
            validate_stdin_delta_length(encoded)?;
        }

        let target_process_id = ConnectionProcessId {
            connection_id: request_id.connection_id,
            process_id: InternalProcessId::Client(params.process_id),
        };
        let session = self
            .sessions
            .lock()
            .await
            .get(&target_process_id)
            .and_then(Option::as_ref)
            .cloned()
            .ok_or_else(|| {
                invalid_request(format!(
                    "no active command/exec for process id {}",
                    target_process_id.process_id.error_repr(),
                ))
            })?;
        let CommandExecSession::Active {
            write_tx,
            write_slots,
            tty,
            ..
        } = session;
        validate_stdin_close(tty, params.close_stdin)?;
        let busy = || invalid_request("command/exec stdin write queue is full; retry after a pending write completes");
        let slot = write_slots.try_acquire_owned().map_err(|_| busy())?;
        let write_permit = write_tx.try_reserve_owned().map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => busy(),
            mpsc::error::TrySendError::Closed(_) => command_no_longer_running_error(&target_process_id.process_id),
        })?;
        let delta = params.delta_base64.as_deref().map(decode_stdin_delta).transpose()?.unwrap_or_default();
        let cancellation = rpc_gate.cancellation_token();
        // Admission stays in the same FIFO lane as command start and other writes.
        // Transfer the acknowledgement to the connection's owner under its close
        // fence, so blocked stdin cannot keep termination queued behind this RPC.
        drop(rpc_gate.spawn_with_commit(|| {
            let (response_tx, response_rx) = oneshot::channel();
            write_permit.send(StdinWriteRequest {
                delta,
                close_stdin: params.close_stdin,
                response_tx: Some(response_tx),
            });
            Ok::<_, JSONRPCErrorError>(async move {
                // Count owners awaiting delivery as well as writes awaiting stdin.
                let _slot = slot;
                let result = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return,
                    result = response_rx => result.unwrap_or_else(|_| {
                        Err(command_no_longer_running_error(&target_process_id.process_id))
                    }),
                };
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {},
                    _ = async {
                        match result {
                            Ok(()) => outgoing.send_response(request_id, CommandExecWriteResponse {}).await,
                            Err(error) => outgoing.send_error(request_id, error).await,
                        }
                    } => {},
                }
            })
        })?.ok_or_else(|| invalid_request("connection is closed"))?);
        Ok(())
    }

    pub(crate) async fn terminate(
        &self,
        request_id: ConnectionRequestId,
        params: CommandExecTerminateParams,
    ) -> Result<CommandExecTerminateResponse, JSONRPCErrorError> {
        let target_process_id = ConnectionProcessId {
            connection_id: request_id.connection_id,
            process_id: InternalProcessId::Client(params.process_id),
        };
        self.send_control(target_process_id, CommandControl::Terminate)
            .await?;
        Ok(CommandExecTerminateResponse {})
    }

    pub(crate) async fn resize(
        &self,
        request_id: ConnectionRequestId,
        params: CommandExecResizeParams,
    ) -> Result<CommandExecResizeResponse, JSONRPCErrorError> {
        let target_process_id = ConnectionProcessId {
            connection_id: request_id.connection_id,
            process_id: InternalProcessId::Client(params.process_id),
        };
        self.send_control(
            target_process_id,
            CommandControl::Resize {
                size: terminal_size_from_protocol(params.size.into_inner(), "command/exec")?,
            },
        )
        .await?;
        Ok(CommandExecResizeResponse {})
    }

    pub(crate) async fn connection_closed(&self, connection_id: ConnectionId) {
        let controls: Vec<_> = self
            .sessions
            .lock()
            .await
            .connection_values_mut(connection_id)
            .filter_map(Option::take)
            .collect();

        for control in controls {
            let CommandExecSession::Active { control_tx, .. } = control;
            let _ = control_tx
                .send(CommandControlRequest {
                    control: CommandControl::Terminate,
                    response_tx: None,
                })
                .await;
        }
    }

    pub(crate) async fn drain_run_tasks(&self) {
        self.run_tasks.close();
        self.run_tasks.wait().await;
    }

    async fn send_control(
        &self,
        process_id: ConnectionProcessId,
        control: CommandControl,
    ) -> Result<(), JSONRPCErrorError> {
        let session = {
            self.sessions
                .lock()
                .await
                .get(&process_id)
                .and_then(Option::as_ref)
                .cloned()
                .ok_or_else(|| {
                    invalid_request(format!(
                        "no active command/exec for process id {}",
                        process_id.process_id.error_repr(),
                    ))
                })?
        };
        let CommandExecSession::Active { control_tx, .. } = session;
        let (response_tx, response_rx) = oneshot::channel();
        control_tx
            .send(CommandControlRequest {
                control,
                response_tx: Some(response_tx),
            })
            .await
            .map_err(|_| command_no_longer_running_error(&process_id.process_id))?;
        response_rx
            .await
            .map_err(|_| command_no_longer_running_error(&process_id.process_id))?
    }
}

async fn run_command(params: RunCommandParams) {
    let RunCommandParams {
        outgoing,
        request_id,
        process_id,
        spawned,
        control_rx,
        write_rx,
        stream_stdin,
        stream_stdout_stderr,
        expiration,
        output_bytes_cap,
        connection_cancellation,
    } = params;
    let mut control_rx = control_rx;
    let mut control_open = true;
    let expiration = expiration
        .with_cancellation(connection_cancellation.clone())
        .wait_with_outcome();
    tokio::pin!(expiration);
    let SpawnedProcess {
        session,
        stdout_rx,
        stderr_rx,
        exit_rx,
    } = spawned;
    let session = Arc::new(session);
    let native_exit = observe_process_exit(&session, exit_rx);
    let recovery = recover_unobserved_process_exit(&session);
    tokio::pin!(native_exit, recovery);
    let mut observation_lost = false;
    let mut expiration_outcome = None;
    let mut termination_deadline = None;
    let mut termination_reported = false;
    let mut termination_error = None;
    let mut termination_delivery: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>>> = None;
    let (stdio_timeout_tx, stdio_timeout_rx) = watch::channel(false);
    let stdin_writer_handle = spawn_stdin_writer(
        Arc::clone(&session),
        write_rx,
        stream_stdin,
        "stdin streaming is not enabled for this command/exec",
    );

    let (delivery_relay, delivery_handle, mut output_settled) = if stream_stdout_stderr {
        let (relay, handle, settled) = spawn_output_delivery_relay(
            Arc::clone(&outgoing),
            request_id.connection_id,
            connection_cancellation,
        );
        (Some(relay), Some(handle), Some(settled))
    } else {
        (None, None, None)
    };

    let abandon_capture = CancellationToken::new();
    let stdout_handle = spawn_process_output(SpawnProcessOutputParams {
        process_id: process_id.clone(),
        output_rx: stdout_rx,
        stdio_timeout_rx: stdio_timeout_rx.clone(),
        abandon_capture: abandon_capture.clone(),
        delivery_relay: delivery_relay.clone(),
        stream: CommandExecOutputStream::Stdout,
        stream_output: stream_stdout_stderr,
        output_bytes_cap,
    });
    let stderr_handle = spawn_process_output(SpawnProcessOutputParams {
        process_id: process_id.clone(),
        output_rx: stderr_rx,
        stdio_timeout_rx,
        abandon_capture: abandon_capture.clone(),
        delivery_relay: delivery_relay.clone(),
        stream: CommandExecOutputStream::Stderr,
        stream_output: stream_stdout_stderr,
        output_bytes_cap,
    });

    let exit_code = loop {
        tokio::select! {
            biased;
            exit = &mut native_exit, if !observation_lost => {
                match exit {
                    NativeExitObservation::Exited(code) => break Some(code),
                    NativeExitObservation::Lost => {
                        observation_lost = true;
                        termination_deadline = Some(tokio::time::Instant::now());
                    }
                }
            }
            exit = &mut recovery, if observation_lost && termination_reported => break exit,
            _ = async { if let Some(delivery) = termination_delivery.as_mut() { delivery.await; } },
                if termination_delivery.is_some() => {
                termination_delivery = None;
            }
            outcome = &mut expiration, if expiration_outcome.is_none() && !observation_lost => {
                if let Some(code) = session.exit_code() { break Some(code); }
                expiration_outcome = Some(outcome);
                termination_error = request_terminate_off_runtime(&session).await.err().map(|error| error.to_string());
                termination_deadline = Some(tokio::time::Instant::now() + codex_app_server_rpc::outgoing_message::RESOURCE_DELIVERY_TIMEOUT);
            }
            _ = async {
                if let Some(deadline) = termination_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if termination_deadline.is_some() => {
                // A failed kill remains retryable in ProcessHandle. Report an
                // honest unknown outcome, but keep this run, process ID, native
                // waiter and admission owned until exit is actually observed.
                let retry_error = if observation_lost {
                    // Recovery now owns automatic termination requests.
                    termination_deadline = None;
                    None
                } else {
                    let error = request_terminate_off_runtime(&session)
                        .await
                        .err()
                        .map(|error| error.to_string());
                    termination_deadline =
                        Some(tokio::time::Instant::now() + Duration::from_secs(1));
                    error
                };
                if termination_reported { continue; }
                let reason = if observation_lost {
                    "native command exit observation was lost"
                } else {
                    "command expiration requested termination, but process exit is not confirmed"
                };
                let mut error = internal_error(format!(
                    "{reason}; cleanup remains pending; do not repeat the command"
                ));
                error.data = Some(serde_json::json!({
                    "kind": "process_exit_unconfirmed", "cleanupPending": true,
                    "terminationError": retry_error.or_else(|| termination_error.take()),
                }));
                // Even on a single outgoing lane, the local relay can still
                // enqueue more deltas. Settle it before admitting the terminal
                // error. On split lanes it also waits for route publication.
                if let Some(relay) = &delivery_relay {
                    relay.seal();
                }
                abandon_capture.cancel();
                let settled = output_settled.take();
                let outgoing = Arc::clone(&outgoing);
                let request_id = request_id.clone();
                termination_delivery = Some(Box::pin(async move {
                    if let Some(settled) = settled
                        && settled.await.is_err()
                    {
                        outgoing.fail_connection_delivery(request_id.connection_id).await;
                    }
                    outgoing.send_error(request_id, error).await;
                }));
                termination_reported = true;
            }
            control = control_rx.recv(), if control_open => {
                match control {
                    Some(CommandControlRequest { control, response_tx }) => {
                        let result = match control {
                            CommandControl::Resize { size } => {
                                handle_process_resize(&session, size).await
                            }
                            CommandControl::Terminate => request_terminate_off_runtime(&session)
                                .await
                                .map_err(|error| internal_error(error.to_string())),
                        };
                        if let Some(response_tx) = response_tx {
                            let _ = response_tx.send(result);
                        }
                    },
                    None => {
                        control_open = false;
                        if !observation_lost {
                            let _ = request_terminate_off_runtime(&session).await;
                        }
                    }
                }
            }
        }
    };
    // Retain the identifier for delivery, but reject controls immediately.
    drop(control_rx);
    if let Some(relay) = delivery_relay.as_ref() { relay.begin_settlement(); }
    stdin_writer_handle.abort();
    let _ = stdin_writer_handle.await;

    let timeout_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(IO_DRAIN_TIMEOUT_MS)).await;
        let _ = stdio_timeout_tx.send(true);
    });

    let stdout = stdout_handle.await;
    let stderr = stderr_handle.await;
    let native_capture = session.output_capture();
    let stdout_capture =
        stdout.as_ref().ok().map(
            |output| codex_app_server_protocol_types::ProcessOutputCaptureState {
                reached_eof: output.reached_eof && native_capture.stdout_complete(),
                cap_reached: output.cap_reached,
                drain_timed_out: output.drain_timed_out,
            },
        );
    let stderr_capture =
        stderr.as_ref().ok().map(
            |output| codex_app_server_protocol_types::ProcessOutputCaptureState {
                reached_eof: output.reached_eof && native_capture.stderr_complete(),
                cap_reached: output.cap_reached,
                drain_timed_out: output.drain_timed_out,
            },
        );
    timeout_handle.abort();
    drop(delivery_relay);
    let undelivered = if let Some(delivery_handle) = delivery_handle {
        let result = delivery_handle.await;
        if result.is_err() && outgoing.has_separate_notification_lane() {
            // A lost relay can no longer prove publication of its admissions.
            outgoing.fail_connection_delivery(request_id.connection_id).await;
        }
        result
    } else {
        Ok(UndeliveredOutput::default())
    };
    let undelivered = match undelivered.and_then(|mut output| {
        // Relay failures precede chunks rejected by relay admission. Decode the
        // entire suffix once, including split UTF-8 codepoints.
        output.append_tail(UndeliveredOutput {
            stdout: stdout?.bytes,
            stderr: stderr?.bytes,
            ..UndeliveredOutput::default()
        });
        Ok(output)
    }) {
        Ok(output) => output,
        Err(err) => {
            if termination_reported {
                if let Some(delivery) = termination_delivery.take() { delivery.await; }
            } else {
                outgoing.send_error(request_id, internal_error(format!("command output capture failed: {err}"))).await;
            }
            return;
        }
    };

    if (!observation_lost && expiration_outcome.is_none())
        || (observation_lost && session.termination_is_confirmed())
    {
        session.finish();
    }
    if termination_reported {
        if let Some(delivery) = termination_delivery { delivery.await; }
        return;
    }
    let Some(exit_code) = exit_code else {
        return;
    };
    let exit_code = if matches!(expiration_outcome, Some(ExecExpirationOutcome::TimedOut)) {
        EXEC_TIMEOUT_EXIT_CODE
    } else {
        exit_code
    };
    let stdout_truncated = stdout_capture
        .as_ref()
        .is_some_and(|capture| capture.cap_reached || !capture.reached_eof);
    let stderr_truncated = stderr_capture
        .as_ref()
        .is_some_and(|capture| capture.cap_reached || !capture.reached_eof);
    outgoing
        .send_response(
            request_id,
            CommandExecResponse {
                exit_code,
                stdout_base64: (stream_stdout_stderr && !undelivered.stdout.is_empty())
                    .then(|| STANDARD.encode(&undelivered.stdout)),
                stderr_base64: (stream_stdout_stderr && !undelivered.stderr.is_empty())
                    .then(|| STANDARD.encode(&undelivered.stderr)),
                stdout_capture,
                stderr_capture,
                stdout: bytes_to_string_smart_with_truncation(&undelivered.stdout, stdout_truncated),
                stderr: bytes_to_string_smart_with_truncation(&undelivered.stderr, stderr_truncated),
            },
        )
        .await;
}

#[expect(
    clippy::expect_used,
    reason = "Queued deltas are encoded internally with the same base64 engine"
)]
fn spawn_output_delivery_relay(
    outgoing: Arc<OutgoingMessageSender>,
    connection_id: ConnectionId,
    cancellation: CancellationToken,
) -> (
    OutputDeliveryRelay,
    tokio::task::JoinHandle<UndeliveredOutput>,
    oneshot::Receiver<()>,
) {
    let (tx, mut rx) = mpsc::channel::<QueuedOutputDelivery>(OUTPUT_DELIVERY_QUEUE_ITEMS);
    let (settlement, mut settlement_rx) = watch::channel(None);
    let (settled_tx, settled_rx) = oneshot::channel();
    let stop_admission = CancellationToken::new();
    let capacity_changed = Arc::new(tokio::sync::Notify::new());
    let relay = OutputDeliveryRelay {
        tx,
        byte_budget: Arc::new(Semaphore::new(OUTPUT_DELIVERY_MAX_QUEUED_BYTES)),
        capacity_changed: Arc::clone(&capacity_changed),
        settlement,
        stop_admission: stop_admission.clone(),
    };
    let handle = tokio::spawn(async move {
        let mut undelivered = UndeliveredOutput::default();
        let mut delivery_failed = false;
        let mut last_admitted = None;
        loop {
            let queued = tokio::select! {
                biased;
                _ = stop_admission.cancelled(), if !rx.is_closed() => {
                    rx.close();
                    continue;
                }
                queued = rx.recv() => match queued {
                    Some(queued) => queued,
                    None => break,
                },
            };
            if !delivery_failed {
                let delivery = outgoing.send_server_notification_with_publication_fence(
                        connection_id,
                        ServerNotification::CommandExecOutputDelta(queued.notification.clone()),
                        &cancellation,
                    );
                tokio::pin!(delivery);
                let admitted = loop {
                    let deadline = *settlement_rx.borrow_and_update();
                    tokio::select! {
                        biased;
                        _ = stop_admission.cancelled(), if !rx.is_closed() => {
                            rx.close();
                        }
                        _ = async {
                            if let Some(deadline) = deadline {
                                tokio::time::sleep_until(deadline).await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => break None,
                        result = &mut delivery => break result,
                        changed = settlement_rx.changed(), if deadline.is_none() => {
                            if changed.is_err() {
                                // All producers are gone; queued work still has
                                // the ordinary per-send bound when no exit was signalled.
                                break delivery.await;
                            }
                        }
                    }
                };
                if let Some(fence) = admitted {
                    last_admitted = Some(fence);
                } else {
                    delivery_failed = true;
                }
            }
            if delivery_failed {
                // Publish terminal failure through the existing channel owner.
                // Already-admitted chunks drain in order; later collectors keep
                // raw bytes instead of another Base64 queue round trip.
                rx.close();
                let bytes = STANDARD
                    .decode(&queued.notification.delta_base64)
                    .expect("command output base64 is generated internally");
                undelivered.append(queued.notification.stream, &bytes);
            }
            // After a delivery failure retain every later chunk in order. A
            // successful relay admission alone is not a delivered delta.
            drop(queued);
            capacity_changed.notify_waiters();
        }
        // The embedded event owner processes admissions serially. Only the
        // newest receipt is needed, including when that notification was filtered.
        if let Some(fence) = last_admitted {
            let deadline = (*settlement_rx.borrow())
                .unwrap_or_else(|| tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT);
            let published = tokio::select! {
                biased;
                result = tokio::time::timeout_at(deadline, fence.wait()) => matches!(result, Ok(true)),
                _ = cancellation.cancelled() => false,
            };
            if !published {
                // Enqueued bytes may still publish; returning them as fallback
                // or sending a terminal reply now would duplicate or reorder them.
                tracing::warn!(?connection_id, "command/exec output publication fence failed");
                outgoing.fail_connection_delivery(connection_id).await;
            }
        }
        let _ = settled_tx.send(());
        undelivered
    });
    (relay, handle, settled_rx)
}

impl OutputDeliveryRelay {
    fn seal(&self) {
        self.begin_settlement();
        self.stop_admission.cancel();
    }

    fn begin_settlement(&self) {
        self.settlement.send_if_modified(|deadline| {
            if deadline.is_some() { return false; }
            *deadline = Some(tokio::time::Instant::now() + codex_app_server_rpc::outgoing_message::RESOURCE_DELIVERY_TIMEOUT);
            true
        });
    }

    fn enqueue(
        &self,
        notification: CommandExecOutputDeltaNotification,
        accounted_payload_bytes: usize,
    ) -> Result<(), ()> {
        if self.stop_admission.is_cancelled()
            || accounted_payload_bytes > OUTPUT_DELIVERY_MAX_QUEUED_BYTES
        {
            return Err(());
        }
        let accounted_payload_bytes: u32 = accounted_payload_bytes.try_into().map_err(|_| ())?;
        // Collectors spool on temporary congestion, never wait on transport
        // admission while they own pipe draining.
        let permit = Arc::clone(&self.byte_budget)
            .try_acquire_many_owned(accounted_payload_bytes)
            .map_err(|_| ())?;
        self.tx
            .try_send(QueuedOutputDelivery {
                notification,
                _byte_permit: permit,
            })
            .map_err(|_| ())
    }
}

fn accounted_output_delivery_bytes(delta_base64: &str, process_id: &str) -> usize {
    delta_base64
        .len()
        .saturating_add(process_id.len())
        .saturating_add(OUTPUT_DELIVERY_EVENT_OVERHEAD_BYTES)
}

pub(crate) fn coalesce_output_batch(
    mut chunk: Vec<u8>,
    output_rx: &mut mpsc::Receiver<Vec<u8>>,
    discard: bool,
) -> Vec<u8> {
    let mut batch_bytes = chunk.len();
    while batch_bytes < OUTPUT_CHUNK_SIZE_HINT && let Ok(next_chunk) = output_rx.try_recv() {
        batch_bytes = batch_bytes.saturating_add(next_chunk.len());
        if !discard {
            chunk.extend_from_slice(&next_chunk);
        }
    }
    chunk
}

fn spawn_process_output(
    params: SpawnProcessOutputParams,
) -> tokio::task::JoinHandle<CapturedOutput> {
    let SpawnProcessOutputParams {
        process_id,
        mut output_rx,
        mut stdio_timeout_rx,
        abandon_capture,
        mut delivery_relay,
        stream,
        mut stream_output,
        output_bytes_cap,
    } = params;
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::new();
        // The spool shares the command's cumulative capture cap. Explicitly
        // uncapped commands retain their existing unlimited-capture policy.
        let mut delivered_prefix = 0_usize;
        let mut pending_cap_signal = false;
        let capacity_changed = delivery_relay.as_ref()
            .map(|relay| Arc::clone(&relay.capacity_changed)).unwrap_or_default();
        let mut cap = OutputByteCap::new(output_bytes_cap);
        let mut drain_timed_out = false;
        let mut capture_abandoned = false;
        // Every loop exit decides whether the pipe reached EOF.
        let reached_eof;
        loop {
            if !capture_abandoned && abandon_capture.is_cancelled() {
                // The exceptional terminal error has no output suffix. Keep
                // draining the native pipes without spooling further output.
                capture_abandoned = true;
                delivery_relay = None;
                stream_output = false;
                buffer = Vec::new();
                delivered_prefix = 0;
            }
            if delivery_relay.as_ref().is_some_and(|relay| relay.tx.is_closed()) {
                delivery_relay = None;
                stream_output = false;
            }
            let capacity_ready = Arc::clone(&capacity_changed).notified_owned();
            tokio::pin!(capacity_ready);
            capacity_ready.as_mut().enable();
            if !drain_timed_out
                && *stdio_timeout_rx.borrow()
                && (!output_rx.is_closed() || !output_rx.is_empty())
            {
                // Stop new admission at the deadline, but retain the finite
                // queued suffix through the same byte-cap and delivery path.
                drain_timed_out = true;
                output_rx.close();
                tracing::debug!(
                    ?stream,
                    queued_chunks = output_rx.len(),
                    "command/exec output drain deadline"
                );
            }
            if stream_output && (delivered_prefix < buffer.len() || pending_cap_signal)
                && let (Some(relay), Some(process_id)) = (delivery_relay.as_ref(), process_id.as_ref())
            {
                let end = delivered_prefix.saturating_add(OUTPUT_CHUNK_SIZE_HINT).min(buffer.len());
                let encoded_len = (end - delivered_prefix).div_ceil(3).saturating_mul(4);
                let accounted = encoded_len.saturating_add(process_id.len())
                    .saturating_add(OUTPUT_DELIVERY_EVENT_OVERHEAD_BYTES);
                // Do not encode the same blocked suffix on every pipe read.
                if accounted <= relay.byte_budget.available_permits() && relay.tx.capacity() > 0 {
                    let delta_base64 = STANDARD.encode(&buffer[delivered_prefix..end]);
                    if relay.enqueue(CommandExecOutputDeltaNotification {
                        process_id: process_id.clone(), stream, delta_base64,
                        cap_reached: pending_cap_signal && end == buffer.len(),
                    }, accounted).is_ok() {
                        delivered_prefix = end;
                        if end == buffer.len() {
                            buffer.clear();
                            delivered_prefix = 0;
                            pending_cap_signal = false;
                        } else if delivered_prefix >= buffer.len() - delivered_prefix {
                            // Amortized compaction bounds consumed-prefix retention
                            // by the pending suffix rather than total process output.
                            buffer.drain(..delivered_prefix);
                            delivered_prefix = 0;
                        }
                        continue;
                    }
                }
                if accounted > OUTPUT_DELIVERY_MAX_QUEUED_BYTES || relay.byte_budget.is_closed() || relay.tx.is_closed() {
                    delivery_relay = None;
                    stream_output = false;
                }
            }
            let chunk = tokio::select! {
                _ = abandon_capture.cancelled(), if !capture_abandoned => continue,
                _ = &mut capacity_ready, if stream_output && (delivered_prefix < buffer.len() || pending_cap_signal) => continue,
                chunk = output_rx.recv() => match chunk {
                    Some(chunk) => chunk,
                    None => { reached_eof = !drain_timed_out; break; },
                },
                _ = stdio_timeout_rx.wait_for(|&v| v),
                    if !drain_timed_out && (!output_rx.is_closed() || !output_rx.is_empty()) => continue,
            };
            // Once excess is observed, drain a bounded batch without copying
            // bytes the cap can never retain. Equality alone is not truncation.
            let discard = capture_abandoned || cap.truncated();
            let chunk = coalesce_output_batch(chunk, &mut output_rx, discard);
            if discard { continue; }
            let (capped_chunk, cap_reached) = cap.accept(&chunk);
            if let (true, Some(process_id)) = (stream_output, process_id.as_ref()) {
                if capped_chunk.is_empty() && !cap_reached {
                    continue;
                }
                if delivered_prefix < buffer.len() || pending_cap_signal {
                    buffer.extend_from_slice(capped_chunk);
                    pending_cap_signal |= cap_reached;
                    continue;
                }
                let delta_base64 = STANDARD.encode(capped_chunk);
                let accounted_payload_bytes =
                    accounted_output_delivery_bytes(&delta_base64, process_id);
                if let Some(relay) = delivery_relay.as_ref()
                    && relay
                        .enqueue(
                            CommandExecOutputDeltaNotification {
                                process_id: process_id.clone(),
                                stream,
                                delta_base64,
                                cap_reached,
                            },
                            accounted_payload_bytes,
                        )
                        .is_err()
                {
                    buffer.extend_from_slice(capped_chunk);
                    pending_cap_signal |= cap_reached;
                    if accounted_payload_bytes > OUTPUT_DELIVERY_MAX_QUEUED_BYTES || relay.byte_budget.is_closed() || relay.tx.is_closed() {
                        delivery_relay = None;
                        stream_output = false;
                    }
                }
            } else if !stream_output {
                buffer.extend_from_slice(capped_chunk);
            }
        }
        if delivered_prefix > 0 {
            buffer.drain(..delivered_prefix);
        }
        CapturedOutput {
            bytes: buffer,
            cap_reached: cap.truncated(),
            drain_timed_out,
            reached_eof,
        }
    })
}

/// Reject unsupported PTY close before admitting any payload from the same RPC.
pub(crate) fn validate_stdin_close(tty: bool, close_stdin: bool) -> Result<(), JSONRPCErrorError> {
    if tty && close_stdin {
        return Err(invalid_request(
            "terminal input cannot be half-closed; pipe EOF is not Ctrl-D",
        ));
    }
    Ok(())
}

pub(crate) fn validate_stdin_delta_length(delta_base64: &str) -> Result<(), JSONRPCErrorError> {
    if delta_base64.len() > codex_utils_pty::MAX_STDIN_CHUNK_BYTES.div_ceil(3) * 4 {
        return Err(invalid_params("stdin chunk exceeds the 4 MiB limit"));
    }
    Ok(())
}

pub(crate) fn decode_stdin_delta(delta_base64: &str) -> Result<PendingStdinDelta, JSONRPCErrorError> {
    validate_stdin_delta_length(delta_base64)?;
    if delta_base64.is_empty() {
        return Ok(PendingStdinDelta::default());
    }
    // Reserve the allocation's upper bound before decoding. Do not suspend in
    // the per-process RPC lane; callers already handle a full write queue.
    let allocation = delta_base64.len().div_ceil(4) * 3;
    let pending = Arc::clone(&*PENDING_DECODED_STDIN)
        .try_acquire_many_owned(allocation as u32)
        .map_err(|_| {
            invalid_request("stdin write queue is full; retry after a pending write completes")
        })?;
    let mut bytes = vec![0; allocation];
    let actual = STANDARD
        .decode_slice(delta_base64, &mut bytes)
        .map_err(|err| invalid_params(format!("invalid deltaBase64: {err}")))?;
    let limit = codex_utils_pty::MAX_STDIN_CHUNK_BYTES;
    if actual > limit {
        return Err(invalid_params(stdin_chunk_too_large(actual, limit)));
    }
    bytes.truncate(actual);
    Ok(PendingStdinDelta {
        bytes,
        pending: Some(pending),
    })
}

fn stdin_chunk_too_large(actual: usize, limit: usize) -> String {
    format!("stdin chunk contains {actual} bytes; limit is {limit} bytes; input was not accepted")
}

pub(crate) fn spawn_stdin_writer(
    session: Arc<ProcessHandle>,
    mut write_rx: mpsc::Receiver<StdinWriteRequest>,
    stream_stdin: bool,
    streaming_disabled_message: &'static str,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(StdinWriteRequest {
            delta,
            close_stdin,
            response_tx,
        }) = write_rx.recv().await
        {
            let result = handle_process_write(
                &session,
                stream_stdin,
                delta,
                close_stdin,
                streaming_disabled_message,
            )
            .await;
            if let Some(response_tx) = response_tx {
                let _ = response_tx.send(result);
            }
        }
    })
}

async fn handle_process_write(
    session: &ProcessHandle,
    stream_stdin: bool,
    delta: PendingStdinDelta,
    close_stdin: bool,
    streaming_disabled_message: &'static str,
) -> Result<(), JSONRPCErrorError> {
    if !stream_stdin {
        return Err(invalid_request(streaming_disabled_message));
    }
    {
        let PendingStdinDelta {
            bytes,
            pending: _pending,
        } = delta;
        // Keep the staging charge until PTY custody takes over (or the write
        // fails), but not while waiting to confirm EOF or send the RPC response.
        if !bytes.is_empty() {
            session
                .writer_sender()
                .send(bytes)
                .await
                .map_err(|error| match error {
                    StdinSendError::Closed(_) => invalid_request("stdin is already closed"),
                    StdinSendError::TooLarge { actual, limit, .. } => {
                        invalid_params(stdin_chunk_too_large(actual, limit))
                    }
                })?;
        }
    }
    if close_stdin {
        session
            .close_stdin_ordered()
            .await
            .map_err(|error| invalid_request(error.to_string()))?;
    }
    Ok(())
}

async fn handle_process_resize(
    session: &Arc<ProcessHandle>,
    size: TerminalSize,
) -> Result<(), JSONRPCErrorError> {
    session
        .resize_async(size)
        .await
        .map_err(|err| invalid_request(format!("failed to resize PTY: {err}")))
}

pub(crate) fn terminal_size_from_protocol(
    size: PtyTerminalSize,
    request_name: &str,
) -> Result<TerminalSize, JSONRPCErrorError> {
    if size.rows == 0 || size.cols == 0 {
        return Err(invalid_params(format!(
            "{request_name} size rows and cols must be greater than 0"
        )));
    }
    Ok(TerminalSize {
        rows: size.rows,
        cols: size.cols,
    })
}

fn command_no_longer_running_error(process_id: &InternalProcessId) -> JSONRPCErrorError {
    invalid_request(format!(
        "command/exec {} is no longer running",
        process_id.error_repr(),
    ))
}
