use std::collections::HashMap;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::TerminalSize;

use crate::ExecServerError;
use crate::protocol::ExecParams;
use crate::error::internal_error;
use crate::error::invalid_params;
use crate::error::process_start_permission_denied;

pub(crate) struct PreparedExecRequest {
    pub(crate) command: Vec<String>,
    pub(crate) cwd: AbsolutePathBuf,
    pub(crate) env: HashMap<String, String>,
    pub(crate) arg0: Option<String>,
}

impl PreparedExecRequest {
    pub(crate) async fn spawn(self, tty: bool, pipe_stdin: bool) -> Result<SpawnedProcess, ExecServerError> {
        let mut request = self;
        // Canonicalize the final map before either pipe or PTY launch consumes it.
        codex_protocol::shell_environment::apply_env_overlay(&mut request.env, HashMap::new());
        request.spawn_direct(tty, pipe_stdin).await
    }

    async fn spawn_direct(self, tty: bool, pipe_stdin: bool) -> Result<SpawnedProcess, ExecServerError> {
        let (program, args) = self
            .command
            .split_first()
            .ok_or_else(|| internal_error("argv must not be empty".to_string()))?;
        let cwd_metadata = tokio::fs::metadata(self.cwd.as_path())
            .await
            .map_err(|error| {
                let message = format!(
                    "process not started: stage=cwd_metadata cwd={} program={program:?}: {error}",
                    self.cwd.as_path().display()
                );
                process_launch_io_error(error.kind(), "process_cwd", message)
            })?;
        if !cwd_metadata.is_dir() {
            return Err(internal_error(format!(
                "process not started: stage=cwd_metadata cwd={} is not a directory",
                self.cwd.as_path().display()
            )));
        }
        #[cfg(windows)]
        let resolved_program = {
            let path = std::path::Path::new(program);
            if path.is_absolute() && path.extension().is_none() {
                // Resolve the implicit .exe spelling for every launcher. Keep
                // the exact spelling as the fallback when there is no .exe.
                let with_exe = format!("{program}.exe");
                match tokio::fs::metadata(&with_exe).await {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                    _ => Some(with_exe),
                }
            } else {
                None
            }
        };
        #[cfg(windows)]
        let program = resolved_program.as_ref().unwrap_or(program);
        if std::path::Path::new(program).is_absolute() {
            let metadata = tokio::fs::metadata(program).await.map_err(|error| {
                let message = format!(
                    "process not started: stage=executable_metadata program={program:?}: {error}"
                );
                process_launch_io_error(error.kind(), "process_executable", message)
            })?;
            if !metadata.is_file() {
                return Err(internal_error(format!(
                    "process not started: stage=executable_metadata program={program:?} is not a file"
                )));
            }
        }
        let spawned = if tty {
            codex_utils_pty::spawn_pty_process(
                program,
                args,
                self.cwd.as_path(),
                &self.env,
                &self.arg0,
                TerminalSize::default(),
            )
            .await
        } else if pipe_stdin {
            codex_utils_pty::spawn_pipe_process(
                program,
                args,
                self.cwd.as_path(),
                &self.env,
                &self.arg0,
            )
            .await
        } else {
            codex_utils_pty::spawn_pipe_process_no_stdin(
                program,
                args,
                self.cwd.as_path(),
                &self.env,
                &self.arg0,
            )
            .await
        };
        spawned.map_err(|err| {
            let message = format!(
                "process spawn failed: stage=spawn program={program:?} cwd={} tty={tty}: {err}",
                self.cwd.as_path().display()
            );
            // Only the typed Windows creation errors prove that no process
            // started. Setup and post-creation errors must remain distinct.
            #[cfg(windows)]
            if let Some(error) = err.downcast_ref::<codex_utils_pty::pipe::PipeSpawnError>() {
                return process_launch_io_error(error.0.kind(), "process_launch", message);
            }
            #[cfg(windows)]
            if let Some(error) = err.downcast_ref::<codex_utils_pty::pty::ConPtySpawnError>() {
                return process_launch_io_error(error.0.kind(), "process_launch", message);
            }
            internal_error(message)
        })
    }
}

fn process_launch_io_error(
    kind: std::io::ErrorKind,
    scope: &'static str,
    message: String,
) -> ExecServerError {
    if kind != std::io::ErrorKind::PermissionDenied {
        return internal_error(message);
    }
    process_start_permission_denied(scope, message)
}

pub(crate) fn prepare_exec_request_cancellable(
    params: &ExecParams,
    env: HashMap<String, String>,
    cancelled: &tokio_util::sync::CancellationToken,
) -> Result<PreparedExecRequest, ExecServerError> {
    let check_cancelled = || {
        if cancelled.is_cancelled() {
            Err(crate::error::process_start_cancelled_before_launch(format!(
                "process {} start was cancelled", params.process_id,
            )))
        } else {
            Ok(())
        }
    };
    check_cancelled()?;
    if params.enforce_managed_network || params.managed_network.is_some() {
        return Err(invalid_params(
            "managed network proxy support was removed; refusing unsupported network enforcement".to_string(),
        ));
    }
    // Legacy sandbox contexts are accepted as compatibility metadata. They
    // never require native paths, policy validation, helpers or setup.
    Ok(PreparedExecRequest {
        command: params.argv.clone(),
        cwd: native_path(&params.cwd, "cwd")?,
        env,
        arg0: params.arg0.clone(),
    })
}

fn native_path(path: &PathUri, label: &str) -> Result<AbsolutePathBuf, ExecServerError> {
    path.to_abs_path().map_err(|err| {
        invalid_params(format!(
            "{label} URI `{path}` is not valid on this exec-server host: {err}"
        ))
    })
}
