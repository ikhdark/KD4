mod run;

use std::collections::HashMap;
use std::sync::Arc;

use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::ProcessKillParams;
use codex_app_server_protocol_types::ProcessKillResponse;
use codex_app_server_protocol_types::ProcessResizePtyParams;
use codex_app_server_protocol_types::ProcessResizePtyResponse;
use codex_app_server_protocol_types::ProcessSpawnParams;
use codex_app_server_protocol_types::ProcessSpawnResponse;
use codex_app_server_protocol_types::ProcessWriteStdinParams;
use codex_app_server_protocol_types::ProcessWriteStdinResponse;
use codex_core::exec::ExecExpiration;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::DEFAULT_OUTPUT_BYTES_CAP;
use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::TerminalSize;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::admission::validate_command_argv;
use crate::environment::EnvironmentOverrides;
use crate::native_process::terminal_size_from_protocol;
use crate::sessions::ConnectionSessionMap;
use crate::sessions::EXEC_SESSIONS_PER_CONNECTION;
use crate::sessions::EXEC_SESSIONS_PER_SERVER;
use crate::stdin::MAX_PENDING_STDIN_WRITES;
use crate::stdin::StdinWriteRequest;
use crate::stdin::validate_stdin_close;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::capacity_error;
use codex_app_server_rpc::error_code::internal_error;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;
use codex_app_server_rpc::outgoing_message::RoutePublicationFence;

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
    sessions: Arc<Mutex<ProcessSessions>>,
    run_tasks: tokio_util::task::TaskTracker,
}

impl ProcessExecRequestProcessor {
    pub fn new(
        outgoing: Arc<OutgoingMessageSender>,
        ) -> Self {
        Self {
            outgoing,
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

        crate::admission::enforce_command_admission(&command, cwd.as_path()).await?;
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

}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct ConnectionProcessHandle {
    connection_id: ConnectionId,
    process_handle: String,
}

impl crate::sessions::ConnectionSessionKey for ConnectionProcessHandle {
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
            run::run_process(RunProcessParams {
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
            crate::stdin::validate_stdin_delta_length(encoded)?;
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
        let delta = params.delta_base64.as_deref().map(crate::stdin::decode_stdin_delta).transpose()?.unwrap_or_default();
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
        let shutdowns = {
            let mut sessions = self.sessions.lock().await;
            let controls = sessions.connection_values_mut(connection_id).filter_map(Option::take);
            futures::future::join_all(controls.map(|control| async move {
                let _ = control
                    .control_tx
                    .send(ProcessControlRequest {
                        control: ProcessControl::Kill,
                        response_tx: None,
                    })
                    .await;
            }))
        };
        shutdowns.await;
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

fn no_active_process_error(process_handle: &str) -> JSONRPCErrorError {
    invalid_request(format!(
        "no active process for process handle {process_handle:?}"
    ))
}

fn process_no_longer_running_error(process_handle: &str) -> JSONRPCErrorError {
    invalid_request(format!("process {process_handle:?} is no longer running"))
}

