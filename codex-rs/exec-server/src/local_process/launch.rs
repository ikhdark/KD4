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
    command: Vec<String>,
    cwd: AbsolutePathBuf,
    env: HashMap<String, String>,
    arg0: Option<String>,
}

impl PreparedExecRequest {
    pub(crate) async fn spawn(self, tty: bool, pipe_stdin: bool) -> Result<SpawnedProcess, ExecServerError> {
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
        let spawned = codex_utils_pty::NativeLaunch {
            program,
            args,
            cwd: self.cwd.as_path(),
            env: &self.env,
            arg0: &self.arg0,
            inherited_fds: &[],
            terminal: tty.then(TerminalSize::default),
            pipe_stdin,
        }
        .spawn()
        .await;
        spawned.map_err(|err| {
            let message = format!(
                "process spawn failed: stage=spawn program={program:?} cwd={} tty={tty}: {err}",
                self.cwd.as_path().display()
            );
            #[cfg(windows)]
            if let Some(kind) = codex_utils_pty::creation_error_kind(&err) {
                return process_launch_io_error(kind, "process_launch", message);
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
    params: ExecParams,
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
    // Fold the complete caller layer once, before either native backend sees it.
    let mut env = HashMap::new();
    codex_protocol::shell_environment::apply_env_overlay(&mut env, params.env);
    check_cancelled()?;
    if params.enforce_managed_network || params.managed_network.is_some() {
        return Err(invalid_params(
            "managed network proxy support was removed; refusing unsupported network enforcement".to_string(),
        ));
    }
    // Legacy sandbox contexts are accepted as compatibility metadata. They
    // never require native paths, policy validation, helpers or setup.
    Ok(PreparedExecRequest {
        command: params.argv,
        cwd: native_path(&params.cwd, "cwd")?,
        env,
        arg0: params.arg0,
    })
}

fn native_path(path: &PathUri, label: &str) -> Result<AbsolutePathBuf, ExecServerError> {
    path.to_abs_path().map_err(|err| {
        invalid_params(format!(
            "{label} URI `{path}` is not valid on this exec-server host: {err}"
        ))
    })
}
