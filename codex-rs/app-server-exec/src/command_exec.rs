mod run;

use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

use codex_app_server_protocol_types::CommandExecResizeParams;
use codex_app_server_protocol_types::CommandExecResizeResponse;
use codex_app_server_protocol_types::CommandExecTerminateParams;
use codex_app_server_protocol_types::CommandExecTerminateResponse;
use codex_app_server_protocol_types::CommandExecWriteParams;
use codex_app_server_protocol_types::CommandExecWriteResponse;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_core::exec::ExecExpiration;
use codex_core::sandboxing::ExecRequest;
use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::TerminalSize;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::native_process::terminal_size_from_protocol;
use crate::sessions::ConnectionSessionKey;
use crate::sessions::ConnectionSessionMap;
use crate::sessions::EXEC_SESSIONS_PER_CONNECTION;
use crate::sessions::EXEC_SESSIONS_PER_SERVER;
use crate::stdin::MAX_PENDING_STDIN_WRITES;
use crate::stdin::StdinWriteRequest;
use crate::stdin::decode_stdin_delta;
use crate::stdin::validate_stdin_close;
use crate::stdin::validate_stdin_delta_length;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::capacity_error;
use codex_app_server_rpc::error_code::internal_error;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;

// Leaves ample room for a coalesced output batch and its envelope, and for
// the connection's control RPC envelope even with JSON escaping.
const MAX_COMMAND_PROCESS_ID_BYTES: usize = 8 * 1024;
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
                run::run_command(RunCommandParams {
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

fn command_no_longer_running_error(process_id: &InternalProcessId) -> JSONRPCErrorError {
    invalid_request(format!(
        "command/exec {} is no longer running",
        process_id.error_repr(),
    ))
}
