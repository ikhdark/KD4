mod control;
mod run;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_core::exec::ExecExpiration;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::TerminalSize;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::sessions::ConnectionSessionKey;
use crate::sessions::ConnectionSessionMap;
use crate::sessions::ExecRunTasks;
use crate::sessions::SessionReservation;
use crate::controls::{ControlRequest, ProcessControls};
use crate::stdin::StdinWriteRequest;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::capacity_error;
use codex_app_server_rpc::error_code::internal_error;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use codex_app_server_rpc::outgoing_message::ConnectionRequestId;
use codex_app_server_rpc::outgoing_message::OutgoingMessageSender;

pub(crate) const STREAMING_NEEDS_PROCESS_ID: &str =
    "command/exec tty or streaming requires a client-supplied processId";

// Leaves ample room for a coalesced output batch and its envelope, and for
// the connection's control RPC envelope even with JSON escaping.
const MAX_COMMAND_PROCESS_ID_BYTES: usize = 8 * 1024;
type CommandExecSessions = ConnectionSessionMap<ConnectionProcessId, ProcessControls>;

#[derive(Clone)]
pub(crate) struct CommandExecManager {
    sessions: Arc<Mutex<CommandExecSessions>>,
    run_tasks: ExecRunTasks,
    next_generated_process_id: Arc<AtomicI64>,
}

impl Default for CommandExecManager {
    fn default() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(ConnectionSessionMap::default())),
            run_tasks: ExecRunTasks::new(),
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
    fn connection_id(&self) -> ConnectionId {
        self.connection_id
    }

    fn duplicate_error(&self) -> JSONRPCErrorError {
        invalid_request(format!(
            "duplicate active command/exec process id: {}",
            self.process_id.error_repr(),
        ))
    }

    fn capacity_error(scope: &'static str) -> JSONRPCErrorError {
        capacity_error(
            "commandExecCapacity",
            scope,
            "command capacity reached; wait for a command to exit or terminate one before retrying",
        )
    }
}

pub(crate) struct StartCommandExecParams {
    pub(crate) outgoing: Arc<OutgoingMessageSender>,
    pub(crate) request_id: ConnectionRequestId,
    pub(crate) process_id: Option<String>,
    pub(crate) command: Vec<String>,
    pub(crate) cwd: AbsolutePathBuf,
    pub(crate) env: HashMap<String, String>,
    pub(crate) expiration: ExecExpiration,
    pub(crate) tty: bool,
    pub(crate) stream_stdin: bool,
    pub(crate) stream_stdout_stderr: bool,
    pub(crate) output_bytes_cap: crate::output::OutputLimit,
    pub(crate) size: Option<TerminalSize>,
}

struct RunCommandParams {
    outgoing: Arc<OutgoingMessageSender>,
    request_id: ConnectionRequestId,
    process_id: Option<String>,
    spawned: SpawnedProcess,
    control_rx: mpsc::Receiver<ControlRequest>,
    write_rx: mpsc::Receiver<StdinWriteRequest>,
    stream_stdin: bool,
    stream_stdout_stderr: bool,
    expiration: ExecExpiration,
    output_bytes_cap: crate::output::OutputLimit,
    connection_cancellation: CancellationToken,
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
        let (connection_cancellation, run_owner) = self.run_tasks.register(rpc_gate)?;
        if process_id.is_none() && (tty || stream_stdin || stream_stdout_stderr) {
            return Err(invalid_request(
                STREAMING_NEEDS_PROCESS_ID,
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

        let stream_stdin = tty || stream_stdin;
        // Filtered notifications would lose the output, so the reply carries it.
        let stream_stdout_stderr = (tty || stream_stdout_stderr)
            && !outgoing.suppresses_command_output(request_id.connection_id).await;
        let (controls, control_rx, write_rx) = ProcessControls::channels(tty);
        let notification_process_id = match &process_id {
            InternalProcessId::Generated(_) => None,
            InternalProcessId::Client(process_id) => Some(process_id.clone()),
        };

        let terminal_cleanup = SessionReservation::acquire(
            &self.sessions,
            rpc_gate,
            process_key,
            controls,
        )
        .await?;
        // Native spawn and handoff must survive cancellation of the RPC waiter.
        let spawn_owner = tokio::spawn(async move {
            let spawned = match command.split_first() {
                Some((program, args)) => {
                    let result = crate::native_process::spawn_native(
                        program, args, cwd.as_path(), &env,
                        tty.then(|| size.unwrap_or_default()), stream_stdin,
                    ).await;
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
                    crate::publication::command_terminal(
                        &outgoing, request_id, notification_process_id.is_some(), Err(error),
                    ).await;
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

    pub(crate) async fn drain_run_tasks(&self) {
        self.run_tasks.drain().await;
    }
}
