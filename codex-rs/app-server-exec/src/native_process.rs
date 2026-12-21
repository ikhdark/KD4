use std::sync::Arc;
use std::time::Duration;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::PtyTerminalSize;
use codex_utils_pty::ProcessHandle;
use codex_core::exec::ExecExpirationOutcome;
use codex_utils_pty::TerminalSize;
use tokio::sync::oneshot;
use codex_app_server_rpc::error_code::invalid_params;
use codex_app_server_rpc::error_code::invalid_request;

const EXEC_TIMEOUT_EXIT_CODE: i32 = 124;

pub(crate) async fn spawn_native(
    program: &str,
    args: &[String],
    cwd: &std::path::Path,
    env: &std::collections::HashMap<String, String>,
    arg0: &Option<String>,
    terminal: Option<TerminalSize>,
    stream_stdin: bool,
) -> Result<codex_utils_pty::SpawnedProcess, String> {
    match terminal {
        Some(size) => codex_utils_pty::spawn_pty_process(program, args, cwd, env, arg0, size).await,
        None if stream_stdin => codex_utils_pty::spawn_pipe_process(program, args, cwd, env, arg0).await,
        None => codex_utils_pty::spawn_pipe_process_no_stdin(program, args, cwd, env, arg0).await,
    }.map_err(|error| error.to_string())
}

/// The endpoint selects publication and cancellation events in its own order.
/// This owner tracks the native exit/expiration race and termination retries.
#[derive(Default)]
pub(crate) struct Supervision {
    pub(crate) observation_lost: bool,
    expiration: Option<ExecExpirationOutcome>,
    deadline: Option<tokio::time::Instant>,
}

impl Supervision {
    pub(crate) fn observe(&mut self, exit: NativeExitObservation) -> Option<i32> {
        match exit {
            NativeExitObservation::Exited(code) => Some(code),
            NativeExitObservation::Lost => {
                self.observation_lost = true;
                self.deadline = None; // Recovery takes over automatic termination.
                None
            }
        }
    }

    pub(crate) fn can_expire(&self) -> bool {
        !self.observation_lost && self.expiration.is_none()
    }

    pub(crate) fn expire(&mut self, session: &ProcessHandle, outcome: ExecExpirationOutcome) -> Option<i32> {
        if let Some(code) = session.exit_code() {
            return Some(code);
        }
        self.expiration = Some(outcome);
        None
    }

    pub(crate) fn schedule(&mut self, delay: Duration) {
        self.deadline = Some(tokio::time::Instant::now() + delay);
    }

    pub(crate) fn schedule_retry(&mut self) {
        self.schedule(Duration::from_secs(1));
    }

    pub(crate) async fn deadline(&self) {
        match self.deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    }

    pub(crate) async fn retry(&mut self, session: &Arc<ProcessHandle>) -> std::io::Result<()> {
        if self.observation_lost {
            self.deadline = None;
            return Ok(());
        }
        let result = request_terminate_off_runtime(session).await;
        self.schedule_retry();
        result
    }

    pub(crate) fn finish(&self, session: &ProcessHandle, disconnected: bool) {
        if (self.can_expire() && !disconnected)
            || (self.observation_lost && session.termination_is_confirmed())
        {
            session.finish();
        }
    }

    pub(crate) fn reported_exit_code(&self, code: i32) -> i32 {
        match self.expiration {
            Some(ExecExpirationOutcome::TimedOut) => EXEC_TIMEOUT_EXIT_CODE,
            Some(ExecExpirationOutcome::Cancelled) | None => code,
        }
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
                        tracing::warn!(target: "codex_app_server_exec::command_exec", %error, cleanup_pending = true,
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

pub(crate) async fn handle_process_resize(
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
