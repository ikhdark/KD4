#[cfg(windows)]
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::ProcessExitUnconfirmedNotification;
use codex_app_server_protocol_types::ProcessExitedNotification;
use codex_app_server_protocol_types::ProcessKillParams;
use codex_app_server_protocol_types::ProcessKillResponse;
use codex_app_server_protocol_types::ProcessOutputDeltaNotification;
use codex_app_server_protocol_types::ProcessOutputStream;
use codex_app_server_protocol_types::ProcessResizePtyParams;
use codex_app_server_protocol_types::ProcessResizePtyResponse;
use codex_app_server_protocol_types::ProcessSpawnParams;
use codex_app_server_protocol_types::ProcessSpawnResponse;
use codex_app_server_protocol_types::ProcessWriteStdinParams;
use codex_app_server_protocol_types::ProcessWriteStdinResponse;
use codex_app_server_protocol_types::ServerNotification;
use codex_core::exec::ExecExpiration;
use codex_core::exec::ExecExpirationOutcome;
use codex_core::exec::IO_DRAIN_TIMEOUT_MS;
use codex_exec_server::EnvironmentManager;
use codex_protocol::exec_output::bytes_to_string_smart_with_truncation;
#[cfg(windows)]
use codex_protocol::shell_environment::WindowsEnvironmentKey;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;
use codex_utils_pty::ProcessHandle;
use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::TerminalSize;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::command_exec::ConnectionSessionMap;
use crate::command_exec::EXEC_SESSIONS_PER_CONNECTION;
use crate::command_exec::EXEC_SESSIONS_PER_SERVER;
use crate::command_exec::NativeExitObservation;
use crate::command_exec::OutputByteCap;
use crate::command_exec::StdinWriteRequest;
use crate::command_exec::observe_process_exit;
use crate::command_exec::recover_unobserved_process_exit;
use crate::command_exec::request_terminate_off_runtime;
use crate::command_exec::spawn_stdin_writer;
use crate::command_exec::terminal_size_from_protocol;
use crate::command_exec::validate_command_argv;
use crate::command_exec::validate_stdin_close;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::capacity_error;
use codex_app_server_rpc::error_code::internal_error;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use codex_app_server_rpc::outgoing_message::OutgoingEnvelope;
use codex_app_server_rpc::outgoing_message::OutgoingMessage;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;
use codex_app_server_rpc::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
use codex_app_server_rpc::outgoing_message::RoutePublicationFence;

const EXEC_TIMEOUT_EXIT_CODE: i32 = 124;
const MAX_PENDING_STDIN_WRITES: usize = 32;
const OUTPUT_CHUNK_SIZE_HINT: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessSpawnLogMetadata {
    argv_count: usize,
    env_key_count: usize,
    tty: bool,
    stream_stdin: bool,
    stream_stdout_stderr: bool,
    output_cap_present: bool,
    timeout_present: bool,
    size_present: bool,
}

fn process_spawn_log_metadata(params: &ProcessSpawnParams) -> ProcessSpawnLogMetadata {
    ProcessSpawnLogMetadata {
        argv_count: params.command.len(),
        env_key_count: params.env.as_ref().map_or(0, HashMap::len),
        tty: params.tty,
        stream_stdin: params.stream_stdin,
        stream_stdout_stderr: params.stream_stdout_stderr,
        output_cap_present: params.output_bytes_cap.is_some(),
        timeout_present: params.timeout_ms.is_some(),
        size_present: params.size.is_some(),
    }
}

fn log_process_spawn_request(params: &ProcessSpawnParams) {
    let metadata = process_spawn_log_metadata(params);
    tracing::debug!(
        rpc.method = "process/spawn",
        argv_count = metadata.argv_count,
        env_key_count = metadata.env_key_count,
        tty = metadata.tty,
        stream_stdin = metadata.stream_stdin,
        stream_stdout_stderr = metadata.stream_stdout_stderr,
        output_cap_present = metadata.output_cap_present,
        timeout_present = metadata.timeout_present,
        size_present = metadata.size_present,
        "command request"
    );
}

#[derive(Clone)]
pub struct ProcessExecRequestProcessor {
    outgoing: Arc<OutgoingMessageSender>,
    environment_manager: Arc<EnvironmentManager>,
    sessions: Arc<Mutex<ProcessSessions>>,
    run_tasks: tokio_util::task::TaskTracker,
}

impl ProcessExecRequestProcessor {
    pub fn new(
        outgoing: Arc<OutgoingMessageSender>,
        environment_manager: Arc<EnvironmentManager>,
    ) -> Self {
        Self {
            outgoing,
            environment_manager,
            sessions: Arc::default(),
            run_tasks: tokio_util::task::TaskTracker::new(),
        }
    }

    pub async fn process_spawn(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessSpawnParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<(), JSONRPCErrorError> {
        self.require_local_environment()?;
        log_process_spawn_request(&params);
        let ProcessSpawnParams {
            command,
            process_handle,
            cwd,
            tty,
            stream_stdin,
            stream_stdout_stderr,
            output_bytes_cap,
            timeout_ms,
            env: env_overrides,
            size,
        } = params;
        let method_name = "process/spawn";
        validate_command_argv(&command)?;
        if process_handle.is_empty() {
            return Err(invalid_request("processHandle must not be empty"));
        }
        if size.is_some() && !tty {
            return Err(invalid_params("process/spawn size requires tty: true"));
        }
        let overrides = EnvironmentOverrides::new(env_overrides.unwrap_or_default(), method_name)?;
        // An explicit removal or replacement can repair an inherited value
        // the string-based native launch interface cannot represent.
        let mut env = std::env::vars_os()
            .filter(|(key, _)| !overrides.replaces(key))
            .map(|(key, value)| {
                let key = key.into_string().map_err(|_| {
                    internal_error("inherited environment contains a non-Unicode name")
                })?;
                let value = value.into_string().map_err(|_| {
                    internal_error("inherited environment contains a non-Unicode value")
                })?;
                Ok((key, value))
            })
            .collect::<Result<HashMap<_, _>, JSONRPCErrorError>>()?;
        overrides.insert_replacements(&mut env);
        let expiration = match timeout_ms {
            Some(Some(timeout_ms)) => match u64::try_from(timeout_ms) {
                Ok(timeout_ms) => timeout_ms.into(),
                Err(_) => {
                    return Err(invalid_params(format!(
                        "{method_name} timeoutMs must be non-negative, got {timeout_ms}"
                    )));
                }
            },
            Some(None) => ExecExpiration::Cancellation(CancellationToken::new()),
            None => ExecExpiration::DefaultTimeout,
        };
        let output_bytes_cap = output_bytes_cap.unwrap_or(Some(DEFAULT_OUTPUT_BYTES_CAP));
        let size = size
            .map(|size| terminal_size_from_protocol(size.into_inner(), "process"))
            .transpose()?;

        crate::command_exec::enforce_command_admission(&command, cwd.as_path()).await?;
        self.start(
            StartProcessParams {
                outgoing: self.outgoing.clone(),
                request_id,
                process_handle,
                command,
                cwd,
                env,
                expiration,
                tty,
                stream_stdin,
                stream_stdout_stderr,
                output_bytes_cap,
                size,
            },
            rpc_gate,
        )
        .await?;

        Ok(())
    }

    pub async fn process_write_stdin(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessWriteStdinParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.write_stdin(request_id, params, rpc_gate)
            .await
            .map(|()| None)
    }

    pub async fn process_resize_pty(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessResizePtyParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.resize_pty(request_id, params)
            .await
            .map(|response| Some(response.into()))
    }

    pub async fn process_kill(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessKillParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.kill(request_id, params)
            .await
            .map(|response| Some(response.into()))
    }

    pub async fn connection_closed(&self, connection_id: ConnectionId) {
        self.close_connection_processes(connection_id).await;
    }

    pub async fn drain_run_tasks(&self) {
        self.run_tasks.close();
        self.run_tasks.wait().await;
    }

    fn require_local_environment(&self) -> Result<(), JSONRPCErrorError> {
        self.environment_manager
            .try_local_environment()
            .is_some()
            .then_some(())
            .ok_or_else(|| internal_error("local environment is not configured"))
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ConnectionProcessHandle {
    connection_id: ConnectionId,
    process_handle: String,
}

impl crate::command_exec::ConnectionSessionKey for ConnectionProcessHandle {
    fn connection_id(&self) -> ConnectionId { self.connection_id }
}

#[derive(Clone)]
struct ProcessSession {
    control_tx: mpsc::Sender<ProcessControlRequest>,
    write_tx: mpsc::Sender<StdinWriteRequest>,
    write_slots: Arc<Semaphore>,
    tty: bool,
}

// Closing a connection detaches controls without returning the reservation.
type ProcessSessions = ConnectionSessionMap<ConnectionProcessHandle, Option<ProcessSession>>;

enum ProcessControl {
    Resize { size: TerminalSize },
    Kill,
}

struct ProcessControlRequest {
    control: ProcessControl,
    response_tx: Option<oneshot::Sender<Result<(), JSONRPCErrorError>>>,
}

struct StartProcessParams {
    outgoing: Arc<OutgoingMessageSender>,
    request_id: ConnectionRequestId,
    process_handle: String,
    command: Vec<String>,
    cwd: AbsolutePathBuf,
    env: HashMap<String, String>,
    expiration: ExecExpiration,
    tty: bool,
    stream_stdin: bool,
    stream_stdout_stderr: bool,
    output_bytes_cap: Option<usize>,
    size: Option<TerminalSize>,
}

struct RunProcessParams {
    outgoing: Arc<OutgoingMessageSender>,
    request_id: ConnectionRequestId,
    process_handle: String,
    spawned: SpawnedProcess,
    control_rx: mpsc::Receiver<ProcessControlRequest>,
    write_rx: mpsc::Receiver<StdinWriteRequest>,
    stream_stdin: bool,
    stream_stdout_stderr: bool,
    expiration: ExecExpiration,
    output_bytes_cap: Option<usize>,
    connection_cancellation: CancellationToken,
    terminal_cleanup: ProcessTerminalCleanup,
    response_publication: oneshot::Receiver<Option<RoutePublicationFence>>,
}

struct ProcessTerminalCleanup {
    sessions: Arc<Mutex<ProcessSessions>>,
    process_key: ConnectionProcessHandle,
}

struct SpawnProcessOutputParams {
    connection_id: ConnectionId,
    process_handle: String,
    output_rx: mpsc::Receiver<Vec<u8>>,
    stdio_timeout_rx: watch::Receiver<bool>,
    outgoing: Arc<OutgoingMessageSender>,
    stream: ProcessOutputStream,
    stream_output: bool,
    output_bytes_cap: Option<usize>,
    connection_cancellation: CancellationToken,
    response_ready: CancellationToken,
}

#[derive(Default)]
struct ProcessOutputCapture {
    text: String,
    cap_reached: bool,
    base64: Option<String>,
    drain_timed_out: bool,
    reached_eof: bool,
}

impl ProcessExecRequestProcessor {
    async fn start(
        &self,
        params: StartProcessParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<(), JSONRPCErrorError> {
        let StartProcessParams {
            outgoing,
            request_id,
            process_handle,
            command,
            cwd,
            env,
            expiration,
            tty,
            stream_stdin,
            stream_stdout_stderr,
            output_bytes_cap,
            size,
        } = params;
        let connection_cancellation = rpc_gate.cancellation_token().child_token();
        let run_owner = rpc_gate
            .try_commit(|| self.run_tasks.token())
            .ok_or_else(|| invalid_request("connection is closed"))?;

        let stream_stdin = tty || stream_stdin;
        let stream_stdout_stderr = tty || stream_stdout_stderr;
        let arg0 = None;
        let (control_tx, control_rx) = mpsc::channel(32);
        // Stdin writes preserve ordered backpressure on a dedicated worker so a
        // slow child cannot block kill, resize, expiration, or exit handling.
        let (write_tx, write_rx) = mpsc::channel(MAX_PENDING_STDIN_WRITES);
        let write_slots = Arc::new(Semaphore::new(MAX_PENDING_STDIN_WRITES));
        let process_key = ConnectionProcessHandle {
            connection_id: request_id.connection_id,
            process_handle: process_handle.clone(),
        };

        {
            let mut sessions = self.sessions.lock().await;
            rpc_gate
                .try_commit(|| {
                    if sessions.get(&process_key).is_some() {
                        return Err(invalid_request(format!(
                            "duplicate active process handle: {process_handle:?}",
                        )));
                    }
                    // Count retained sessions, including exited processes whose
                    // terminal cleanup is pending. Refuse before creating a bucket.
                    if let Some(scope) = sessions.admission_limit(
                        process_key.connection_id,
                        EXEC_SESSIONS_PER_CONNECTION,
                        EXEC_SESSIONS_PER_SERVER,
                    ) {
                        return Err(capacity_error(
                            "processSpawnCapacity",
                            scope,
                            "process capacity reached; wait for a process to exit or kill one before retrying",
                        ));
                    }
                    sessions.insert(
                        process_key.clone(),
                        Some(ProcessSession {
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

        let sessions = Arc::clone(&self.sessions);
        // An RPC cancellation drops only the waiter, never the reservation owner.
        let spawn_owner = tokio::spawn(async move {
        let Some((program, args)) = command.split_first() else {
            sessions.lock().await.remove(&process_key);
            return Err(internal_error("validated process command unexpectedly empty"));
        };
        let spawned = if tty {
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
            codex_utils_pty::spawn_pipe_process(program, args, cwd.as_path(), &env, &arg0).await
        } else {
            codex_utils_pty::spawn_pipe_process_no_stdin(program, args, cwd.as_path(), &env, &arg0)
                .await
        };
        let spawned = match spawned {
            Ok(spawned) => spawned,
            Err(err) => {
                sessions.lock().await.remove(&process_key);
                return Err(internal_error(format!("failed to spawn process: {err}")));
            }
        };

        let response_outgoing = Arc::clone(&outgoing);
        let response_request_id = request_id.clone();
        let (response_publication_tx, response_publication_rx) = oneshot::channel();
        tokio::spawn(async move {
            let _run_owner = run_owner;
            run_process(RunProcessParams {
                outgoing,
                request_id,
                process_handle,
                spawned,
                control_rx,
                write_rx,
                stream_stdin,
                stream_stdout_stderr,
                expiration,
                output_bytes_cap,
                connection_cancellation,
                terminal_cleanup: ProcessTerminalCleanup {
                    sessions,
                    process_key,
                },
                response_publication: response_publication_rx,
            })
            .await;
        });

        let publication = response_outgoing
            .send_response_with_publication_fence(response_request_id, ProcessSpawnResponse {})
            .await;
        let _ = response_publication_tx.send(publication);

        Ok::<_, JSONRPCErrorError>(())
        });
        spawn_owner.await.map_err(|err| internal_error(format!("process spawn owner failed: {err}")))?
    }

    async fn write_stdin(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessWriteStdinParams,
        rpc_gate: &ConnectionRpcGate,
    ) -> Result<(), JSONRPCErrorError> {
        if params.delta_base64.is_none() && !params.close_stdin {
            return Err(invalid_params(
                "process/writeStdin requires deltaBase64 or closeStdin",
            ));
        }

        if let Some(encoded) = params.delta_base64.as_deref() {
            crate::command_exec::validate_stdin_delta_length(encoded)?;
        }

        let process_key = ConnectionProcessHandle {
            connection_id: request_id.connection_id,
            process_handle: params.process_handle,
        };
        let session = self
            .sessions
            .lock()
            .await
            .get(&process_key)
            .and_then(Option::as_ref)
            .cloned()
            .ok_or_else(|| no_active_process_error(&process_key.process_handle))?;
        validate_stdin_close(session.tty, params.close_stdin)?;
        let busy = || invalid_request("process stdin write queue is full; retry after a pending write completes");
        let slot = session.write_slots.try_acquire_owned().map_err(|_| busy())?;
        let write_permit = session.write_tx.try_reserve_owned().map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => busy(),
            mpsc::error::TrySendError::Closed(_) => process_no_longer_running_error(&process_key.process_handle),
        })?;
        let delta = params.delta_base64.as_deref().map(crate::command_exec::decode_stdin_delta).transpose()?.unwrap_or_default();
        let outgoing = Arc::clone(&self.outgoing);
        let cancellation = rpc_gate.cancellation_token();
        // Keep FIFO admission in the process lane, then transfer the potentially
        // backpressured acknowledgement to the existing connection task owner.
        drop(rpc_gate.spawn_with_commit(|| {
            let (response_tx, response_rx) = oneshot::channel();
            write_permit.send(StdinWriteRequest {
                delta,
                close_stdin: params.close_stdin,
                response_tx: Some(response_tx),
            });
            Ok::<_, JSONRPCErrorError>(async move {
                // Waiting response deliveries count against the same finite limit.
                let _slot = slot;
                let result = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return,
                    result = response_rx => result.unwrap_or_else(|_| {
                        Err(process_no_longer_running_error(&process_key.process_handle))
                    }),
                };
                tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => {},
                    _ = async {
                        match result {
                            Ok(()) => outgoing.send_response(request_id, ProcessWriteStdinResponse {}).await,
                            Err(error) => outgoing.send_error(request_id, error).await,
                        }
                    } => {},
                }
            })
        })?.ok_or_else(|| invalid_request("connection is closed"))?);
        Ok(())
    }

    async fn kill(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessKillParams,
    ) -> Result<ProcessKillResponse, JSONRPCErrorError> {
        self.send_control(
            request_id.connection_id,
            params.process_handle,
            ProcessControl::Kill,
        )
        .await?;
        Ok(ProcessKillResponse {})
    }

    async fn resize_pty(
        &self,
        request_id: ConnectionRequestId,
        params: ProcessResizePtyParams,
    ) -> Result<ProcessResizePtyResponse, JSONRPCErrorError> {
        self.send_control(
            request_id.connection_id,
            params.process_handle,
            ProcessControl::Resize {
                size: terminal_size_from_protocol(params.size.into_inner(), "process")?,
            },
        )
        .await?;
        Ok(ProcessResizePtyResponse {})
    }

    async fn close_connection_processes(&self, connection_id: ConnectionId) {
        let controls: Vec<_> = self
            .sessions
            .lock()
            .await
            .connection_values_mut(connection_id)
            .filter_map(Option::take)
            .collect();

        futures::future::join_all(controls.into_iter().map(|control| async move {
            let _ = control
                .control_tx
                .send(ProcessControlRequest {
                    control: ProcessControl::Kill,
                    response_tx: None,
                })
                .await;
        })).await;
    }

    async fn send_control(
        &self,
        connection_id: ConnectionId,
        process_handle: String,
        control: ProcessControl,
    ) -> Result<(), JSONRPCErrorError> {
        let process_key = ConnectionProcessHandle {
            connection_id,
            process_handle,
        };
        let session = self
            .sessions
            .lock()
            .await
            .get(&process_key)
            .and_then(Option::as_ref)
            .cloned()
            .ok_or_else(|| no_active_process_error(&process_key.process_handle))?;
        let (response_tx, response_rx) = oneshot::channel();
        session
            .control_tx
            .send(ProcessControlRequest {
                control,
                response_tx: Some(response_tx),
            })
            .await
            .map_err(|_| process_no_longer_running_error(&process_key.process_handle))?;
        response_rx
            .await
            .map_err(|_| process_no_longer_running_error(&process_key.process_handle))?
    }
}

async fn run_process(params: RunProcessParams) {
    let RunProcessParams {
        outgoing,
        request_id,
        process_handle,
        spawned,
        control_rx,
        write_rx,
        stream_stdin,
        stream_stdout_stderr,
        expiration,
        output_bytes_cap,
        connection_cancellation,
        terminal_cleanup,
        response_publication,
    } = params;
    let response_ready = CancellationToken::new();
    let response_barrier = async {
        let Ok(Some(fence)) = response_publication.await else {
            return false;
        };
        if matches!(
            tokio::time::timeout(RESOURCE_DELIVERY_TIMEOUT, fence.wait()).await,
            Ok(true)
        ) {
            return true;
        }
        tracing::warn!(connection_id = ?request_id.connection_id,
            "process/spawn response did not reach the requester route");
        outgoing.fail_connection_delivery(request_id.connection_id).await;
        false
    };
    tokio::pin!(response_barrier);
    let mut response_processed = false;
    let mut control_rx = control_rx;
    let mut control_open = true;
    let mut connection_cancelled = false;
    let expiration = expiration.wait_with_outcome();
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
    let unknown_exit_delivery = async {
        tokio::select! {
            biased;
            _ = connection_cancellation.cancelled() => return,
            _ = response_ready.cancelled() => {}
        }
        publish_process_exit_unconfirmed(
            &outgoing,
            request_id.connection_id,
            &process_handle,
            &connection_cancellation,
            /*cleanup_pending*/ true,
        )
        .await;
    };
    tokio::pin!(native_exit, recovery, unknown_exit_delivery);
    let mut observation_lost = false;
    let mut unknown_exit_reported = false;
    let mut expiration_outcome = None;
    let mut termination_retry = None;
    let (stdio_timeout_tx, stdio_timeout_rx) = watch::channel(false);
    let stdin_writer_handle = spawn_stdin_writer(
        Arc::clone(&session),
        write_rx,
        stream_stdin,
        "stdin streaming is not enabled for this process",
    );

    let stdout_handle = collect_spawn_process_output(SpawnProcessOutputParams {
        connection_id: request_id.connection_id,
        process_handle: process_handle.clone(),
        output_rx: stdout_rx,
        stdio_timeout_rx: stdio_timeout_rx.clone(),
        outgoing: Arc::clone(&outgoing),
        stream: ProcessOutputStream::Stdout,
        stream_output: stream_stdout_stderr,
        output_bytes_cap,
        connection_cancellation: connection_cancellation.clone(),
        response_ready: response_ready.clone(),
    });
    let stderr_handle = collect_spawn_process_output(SpawnProcessOutputParams {
        connection_id: request_id.connection_id,
        process_handle: process_handle.clone(),
        output_rx: stderr_rx,
        stdio_timeout_rx,
        outgoing: Arc::clone(&outgoing),
        stream: ProcessOutputStream::Stderr,
        stream_output: stream_stdout_stderr,
        output_bytes_cap,
        connection_cancellation: connection_cancellation.clone(),
        response_ready: response_ready.clone(),
    });

    let exit_code = loop {
        tokio::select! {
            biased;
            exit = &mut native_exit, if !observation_lost => {
                match exit {
                    NativeExitObservation::Exited(code) => break Some(code),
                    NativeExitObservation::Lost => {
                        observation_lost = true;
                        termination_retry = None;
                    }
                }
            }
            () = &mut unknown_exit_delivery, if observation_lost && !unknown_exit_reported => {
                unknown_exit_reported = true;
            }
            exit = &mut recovery, if observation_lost => break exit,
            outcome = &mut expiration, if expiration_outcome.is_none() && !observation_lost => {
                if let Some(code) = session.exit_code() { break Some(code); }
                expiration_outcome = Some(outcome);
                termination_retry = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                if let Err(error) = request_terminate_off_runtime(&session).await {
                    tracing::warn!(%process_handle, %error, cleanup_pending = true,
                        "expired process termination failed; native exit remains unconfirmed");
                }
            }
            _ = async {
                if let Some(deadline) = termination_retry {
                    tokio::time::sleep_until(deadline).await;
                } else { std::future::pending::<()>().await; }
            }, if termination_retry.is_some() => {
                if let Err(error) = request_terminate_off_runtime(&session).await {
                    tracing::warn!(%process_handle, %error, cleanup_pending = true,
                        "automatic process termination failed; native exit remains unconfirmed and cleanup will retry");
                }
                termination_retry = Some(tokio::time::Instant::now() + Duration::from_secs(1));
            }
            delivered = &mut response_barrier, if !response_processed => {
                response_processed = true;
                if delivered {
                    response_ready.cancel();
                } else {
                    connection_cancellation.cancel();
                }
            }
            _ = connection_cancellation.cancelled(), if !connection_cancelled && !observation_lost => {
                connection_cancelled = true;
                termination_retry = Some(tokio::time::Instant::now() + Duration::from_secs(1));
                if let Err(error) = request_terminate_off_runtime(&session).await {
                    tracing::warn!(
                        process_handle = %process_handle,
                        %error,
                        "failed to terminate process after connection cancellation"
                    );
                }
            }
            control = control_rx.recv(), if control_open => {
                match control {
                    Some(ProcessControlRequest { control, response_tx }) => {
                        let result = match control {
                            ProcessControl::Resize { size } => {
                                handle_process_resize(&session, size).await
                            }
                            ProcessControl::Kill => request_terminate_off_runtime(&session)
                                .await
                                .map_err(|error| internal_error(error.to_string())),
                        };
                        if let Some(response_tx) = response_tx
                            && response_tx.send(result).is_err()
                        {
                            tracing::debug!(
                                process_handle = %process_handle,
                                "process control response receiver dropped"
                            );
                        }
                    },
                    None => {
                        control_open = false;
                        if !observation_lost {
                            termination_retry =
                                Some(tokio::time::Instant::now() + Duration::from_secs(1));
                            let _ = request_terminate_off_runtime(&session).await;
                        }
                    }
                }
            }
        }
    };
    drop(control_rx);
    stdin_writer_handle.abort();
    let _ = stdin_writer_handle.await;

    // Give stdout/stderr readers a bounded grace period to drain after process exit.
    let timeout_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(IO_DRAIN_TIMEOUT_MS)).await;
        let _ = stdio_timeout_tx.send(true);
    });

    let stdout = stdout_handle.await.unwrap_or_default();
    let stderr = stderr_handle.await.unwrap_or_default();
    timeout_handle.abort();

    // Supervision and capped pipe draining must not wait for response delivery.
    // Only notification publication is ordered behind the spawn response.
    if !response_processed {
        let delivered = tokio::select! {
            delivered = &mut response_barrier => delivered,
            _ = connection_cancellation.cancelled() => false,
        };
        if delivered {
            response_ready.cancel();
        } else {
            connection_cancellation.cancel();
        }
    }

    if observation_lost && !unknown_exit_reported {
        unknown_exit_delivery.await;
    }

    // Keep the client handle reserved until the terminal is accepted or its
    // connection explicitly fails; a successor must not overtake this result.
    if let Some(exit_code) = exit_code {
        let exit_code = if matches!(expiration_outcome, Some(ExecExpirationOutcome::TimedOut)) {
            EXEC_TIMEOUT_EXIT_CODE
        } else {
            exit_code
        };
        let native_capture = session.output_capture();
        let notification = ServerNotification::ProcessExited(ProcessExitedNotification {
            process_handle: process_handle.clone(),
            exit_code,
            stdout_base64: stdout.base64,
            stderr_base64: stderr.base64,
            stdout_capture: Some(codex_app_server_protocol_types::ProcessOutputCaptureState {
                reached_eof: stdout.reached_eof && native_capture.stdout_complete(),
                cap_reached: stdout.cap_reached,
                drain_timed_out: stdout.drain_timed_out,
            }),
            stderr_capture: Some(codex_app_server_protocol_types::ProcessOutputCaptureState {
                reached_eof: stderr.reached_eof && native_capture.stderr_complete(),
                cap_reached: stderr.cap_reached,
                drain_timed_out: stderr.drain_timed_out,
            }),
            stdout: stdout.text,
            stdout_cap_reached: stdout.cap_reached,
            stderr: stderr.text,
            stderr_cap_reached: stderr.cap_reached,
        });
        let delivered = outgoing
            .send_server_notification_to_connection_bounded(
                request_id.connection_id,
                notification,
                &connection_cancellation,
            )
            .await;
        if !delivered {
            outgoing.fail_connection_delivery(request_id.connection_id).await;
        }
    } else {
        // The native tree is confirmed empty, but its lost status must never
        // be represented as a fabricated process/exited code.
        publish_process_exit_unconfirmed(
            &outgoing,
            request_id.connection_id,
            &process_handle,
            &connection_cancellation,
            /*cleanup_pending*/ false,
        )
        .await;
    }
    // Root exit and output settlement are observed; release without signalling
    // intentionally surviving descendants on the normal completion path.
    if (!observation_lost
        && expiration_outcome.is_none()
        && !connection_cancellation.is_cancelled())
        || (observation_lost && session.termination_is_confirmed())
    {
        session.finish();
    }
    terminal_cleanup
        .sessions
        .lock()
        .await
        .remove(&terminal_cleanup.process_key);
}

async fn publish_process_exit_unconfirmed(
    outgoing: &OutgoingMessageSender,
    connection_id: ConnectionId,
    process_handle: &str,
    cancellation: &CancellationToken,
    cleanup_pending: bool,
) {
    let delivered = outgoing
        .send_server_notification_to_connection_bounded(
            connection_id,
            ServerNotification::ProcessExitUnconfirmed(ProcessExitUnconfirmedNotification {
                process_handle: process_handle.to_string(),
                cleanup_pending,
            }),
            cancellation,
        )
        .await;
    if !delivered {
        outgoing.fail_connection_delivery(connection_id).await;
    }
}

fn collect_spawn_process_output(
    params: SpawnProcessOutputParams,
) -> tokio::task::JoinHandle<ProcessOutputCapture> {
    let SpawnProcessOutputParams {
        connection_id,
        process_handle,
        mut output_rx,
        mut stdio_timeout_rx,
        outgoing,
        stream,
        mut stream_output,
        output_bytes_cap,
        connection_cancellation,
        response_ready,
    } = params;
    tokio::spawn(async move {
        let mut buffer: Vec<u8> = Vec::new();
        let mut cap = OutputByteCap::new(output_bytes_cap);
        let mut delivered_prefix = 0;
        let streaming_requested = stream_output;
        let mut response_processed = response_ready.is_cancelled();
        let mut pending_cap_signal = false;
        let capacity = outgoing.reserve_server_notification_capacity(&connection_cancellation);
        tokio::pin!(capacity);
        let mut drain_timed_out = false;
        // Every loop exit decides whether the pipe reached EOF.
        let reached_eof;
        loop {
            if *stdio_timeout_rx.borrow() && !output_rx.is_closed() {
                // Stop admission at the deadline, not collection of bytes already
                // admitted. Closing also releases a reader blocked on its send.
                drain_timed_out = true;
                output_rx.close();
                tracing::debug!(
                    ?stream,
                    queued_chunks = output_rx.len(),
                    "process/spawn output drain deadline"
                );
            }
            let mut chunk = tokio::select! {
                permit = &mut capacity, if stream_output && response_processed
                    && (delivered_prefix < buffer.len() || pending_cap_signal) => {
                    if let Some(permit) = permit {
                        let end = (delivered_prefix + OUTPUT_CHUNK_SIZE_HINT).min(buffer.len());
                        permit.send(OutgoingEnvelope::ToConnection {
                            connection_id,
                            message: OutgoingMessage::AppServerNotification(
                                ServerNotification::ProcessOutputDelta(ProcessOutputDeltaNotification {
                                    process_handle: process_handle.clone(),
                                    stream,
                                    delta_base64: STANDARD.encode(&buffer[delivered_prefix..end]),
                                    cap_reached: pending_cap_signal && end == buffer.len(),
                                }),
                            ),
                            write_complete_tx: None,
                        });
                        // Admission and suffix retirement have no intervening await.
                        delivered_prefix = end;
                        if end == buffer.len() {
                            buffer.clear();
                            delivered_prefix = 0;
                            pending_cap_signal = false;
                        } else if delivered_prefix >= buffer.len() - delivered_prefix {
                            buffer.drain(..delivered_prefix);
                            delivered_prefix = 0;
                        }
                        capacity.set(outgoing.reserve_server_notification_capacity(&connection_cancellation));
                    } else {
                        // Cancellation/shutdown/queue closure is terminal. Temporary
                        // saturation only keeps this reservation pending while pipes drain.
                        stream_output = false;
                    }
                    continue;
                },
                // Flush a buffered prompt as soon as the spawn response is
                // routed to the requester, even if the child is now waiting for stdin.
                _ = response_ready.cancelled(), if stream_output && !response_processed => {
                    response_processed = true;
                    continue;
                },
                chunk = output_rx.recv() => match chunk {
                    Some(chunk) => chunk,
                    None => { reached_eof = !drain_timed_out; break; },
                },
                _ = stdio_timeout_rx.wait_for(|&v| v), if !output_rx.is_closed() => {
                    // The next iteration closes admission and drains the finite
                    // queued suffix through the same byte-cap and delivery owner.
                    continue;
                },
            };
            let discard = cap.truncated();
            chunk = crate::command_exec::coalesce_output_batch(chunk, &mut output_rx, discard);
            if discard { continue; }
            let (capped_chunk, cap_reached) = cap.accept(&chunk);
            buffer.extend_from_slice(capped_chunk);
            pending_cap_signal |= cap_reached;
        }
        if delivered_prefix > 0 { buffer.drain(..delivered_prefix); }
        ProcessOutputCapture {
            reached_eof,
            base64: (streaming_requested && !buffer.is_empty()).then(|| STANDARD.encode(&buffer)),
            drain_timed_out,
            text: bytes_to_string_smart_with_truncation(&buffer, cap.truncated() || !reached_eof),
            cap_reached: cap.truncated(),
        }
    })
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

#[cfg(windows)]
type EnvironmentOverrideMap = BTreeMap<WindowsEnvironmentKey, (String, Option<String>)>;
#[cfg(not(windows))]
type EnvironmentOverrideMap = HashMap<String, Option<String>>;

/// Shared name identity, validation and precedence for both exec endpoints.
pub(super) struct EnvironmentOverrides(EnvironmentOverrideMap);

impl EnvironmentOverrides {
    pub(super) fn new(
        overrides: HashMap<String, Option<String>>,
        method_name: &str,
    ) -> Result<Self, JSONRPCErrorError> {
        #[cfg(windows)]
        let overrides = index_environment_overrides(overrides, method_name)?;
        #[cfg(not(windows))]
        let _ = method_name;
        Ok(Self(overrides))
    }

    fn replaces(&self, key: &OsStr) -> bool {
        if self.0.is_empty() {
            return false;
        }
        #[cfg(windows)]
        {
            self.0.contains_key(&WindowsEnvironmentKey::new(key))
        }
        #[cfg(not(windows))]
        {
            key.to_str().is_some_and(|name| self.0.contains_key(name))
        }
    }

    fn insert_replacements(self, env: &mut HashMap<String, String>) {
        #[cfg(windows)]
        let overrides = self.0.into_values();
        #[cfg(not(windows))]
        let overrides = self.0;
        env.extend(
            overrides
                .into_iter()
                .filter_map(|(name, value)| value.map(|value| (name, value))),
        );
    }

    pub(super) fn apply(self, env: &mut HashMap<String, String>) {
        #[cfg(windows)]
        {
            // Remove all inherited spellings before inserting replacements;
            // one pass covers both deletions and replacements.
            if !self.0.is_empty() {
                env.retain(|name, _| !self.replaces(name.as_ref()));
                self.insert_replacements(env);
            }
        }
        #[cfg(not(windows))]
        for (name, value) in self.0 {
            match value {
                Some(value) => {
                    env.insert(name, value);
                }
                None => {
                    env.remove(&name);
                }
            }
        }
    }
}

#[cfg(windows)]
fn index_environment_overrides(
    overrides: HashMap<String, Option<String>>,
    method_name: &str,
) -> Result<EnvironmentOverrideMap, JSONRPCErrorError> {
    use std::collections::btree_map::Entry;

    // Keep the native name-length check ahead of the duplicate-name check.
    let encoded = overrides
        .into_iter()
        .map(|(name, value)| {
            let key = WindowsEnvironmentKey::new(name.as_ref());
            if key.utf16_len() > 32767 {
                return Err(invalid_params(format!(
                    "{method_name} environment name is too long"
                )));
            }
            Ok((key, (name, value)))
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut indexed = BTreeMap::new();
    for (key, (name, value)) in encoded {
        match indexed.entry(key) {
            Entry::Occupied(_) => {
                return Err(invalid_params(format!(
                    "{method_name} env contains conflicting case-insensitive key {name:?}"
                )));
            }
            Entry::Vacant(entry) => {
                entry.insert((name, value));
            }
        }
    }
    Ok(indexed)
}

fn no_active_process_error(process_handle: &str) -> JSONRPCErrorError {
    invalid_request(format!(
        "no active process for process handle {process_handle:?}"
    ))
}

fn process_no_longer_running_error(process_handle: &str) -> JSONRPCErrorError {
    invalid_request(format!("process {process_handle:?} is no longer running"))
}

