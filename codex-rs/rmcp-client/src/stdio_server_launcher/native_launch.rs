//! Owns checking and starting the native process of an MCP stdio server.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_pty::NativeLaunch;
use codex_utils_pty::SpawnedProcess;
use codex_utils_pty::creation_error_kind;
use tokio::time::Instant;
use tokio::time::timeout_at;

use crate::stdio_process_error::RefusalCode;
use crate::stdio_process_error::StdioProcessError;

pub(super) struct ServerCommand {
    pub(super) program: String,
    pub(super) args: Vec<String>,
    pub(super) cwd: AbsolutePathBuf,
    pub(super) env: HashMap<String, String>,
}

impl ServerCommand {
    /// Prefer expiry over a ready result. Dropping the unfinished start, or the
    /// process of a start that finished too late, cleans up the native tree.
    pub(super) async fn start_before(
        self,
        deadline: Instant,
    ) -> Result<SpawnedProcess, StdioProcessError> {
        if Instant::now() >= deadline {
            return Err(StdioProcessError::StartTimedOut);
        }
        let started = timeout_at(deadline, self.start()).await;
        if Instant::now() >= deadline {
            return Err(StdioProcessError::StartTimedOut);
        }
        started.unwrap_or(Err(StdioProcessError::StartTimedOut))
    }

    async fn start(self) -> Result<SpawnedProcess, StdioProcessError> {
        let cwd = self.cwd.as_path();
        let program = &self.program;
        let cwd_metadata = tokio::fs::metadata(cwd).await.map_err(|error| {
            io_refusal(
                error.kind(),
                format!(
                    "process not started: stage=cwd_metadata cwd={} program={program:?}: {error}",
                    cwd.display()
                ),
            )
        })?;
        if !cwd_metadata.is_dir() {
            return Err(StdioProcessError::internal(format!(
                "process not started: stage=cwd_metadata cwd={} is not a directory",
                cwd.display()
            )));
        }
        let with_exe = with_implicit_exe(program).await;
        let program = with_exe.as_ref().unwrap_or(program);
        if Path::new(program).is_absolute() {
            let metadata = tokio::fs::metadata(program).await.map_err(|error| {
                io_refusal(
                    error.kind(),
                    format!(
                        "process not started: stage=executable_metadata program={program:?}: {error}"
                    ),
                )
            })?;
            if !metadata.is_file() {
                return Err(StdioProcessError::internal(format!(
                    "process not started: stage=executable_metadata program={program:?} is not a file"
                )));
            }
        }
        NativeLaunch {
            program,
            args: &self.args,
            cwd,
            env: &self.env,
            arg0: &None,
            inherited_fds: &[],
            terminal: None,
            pipe_stdin: true,
        }
        .spawn()
        .await
        .map_err(|error| {
            io_refusal(
                creation_error_kind(&error).unwrap_or(ErrorKind::Other),
                format!(
                    "process spawn failed: stage=spawn program={program:?} cwd={} tty=false: {error}",
                    cwd.display()
                ),
            )
        })
    }
}

/// The implicit `.exe` spelling of an absolute program without an extension.
/// `None` keeps the exact spelling when there is no such file.
async fn with_implicit_exe(program: &str) -> Option<String> {
    let path = Path::new(program);
    if !path.is_absolute() || path.extension().is_some() {
        return None;
    }
    let with_exe = format!("{program}.exe");
    match tokio::fs::metadata(&with_exe).await {
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        _ => Some(with_exe),
    }
}

fn io_refusal(kind: ErrorKind, message: String) -> StdioProcessError {
    let code = if kind == ErrorKind::PermissionDenied {
        RefusalCode::StartRefused
    } else {
        RefusalCode::Internal
    };
    StdioProcessError::Refused { code, message }
}