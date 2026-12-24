use std::collections::HashMap;
use std::path::Path;

use crate::SpawnedProcess;
use crate::TerminalSize;
use crate::pipe;
use crate::pty;

/// Prepared native launch. Admission, cancellation and process custody remain
/// with the selected backend; callers await that backend directly.
pub struct NativeLaunch<'a> {
    pub program: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub env: &'a HashMap<String, String>,
    pub arg0: &'a Option<String>,
    pub inherited_fds: &'a [i32],
    pub terminal: Option<TerminalSize>,
    pub pipe_stdin: bool,
}

impl NativeLaunch<'_> {
    pub async fn spawn(self) -> anyhow::Result<SpawnedProcess> {
        let Self {
            program,
            args,
            cwd,
            env,
            arg0,
            inherited_fds,
            terminal,
            pipe_stdin,
        } = self;
        // Streaming terminal input is not a separate pipe.
        match (terminal, pipe_stdin) {
            (Some(size), _) => {
                pty::spawn_process_with_inherited_fds(program, args, cwd, env, arg0, size, inherited_fds)
                    .await
            }
            (None, true) => {
                pipe::spawn_process_with_inherited_fds(program, args, cwd, env, arg0, inherited_fds)
                    .await
            }
            (None, false) => {
                pipe::spawn_process_no_stdin_with_inherited_fds(
                    program, args, cwd, env, arg0, inherited_fds,
                )
                .await
            }
        }
    }
}

/// Only the native creation markers prove an OS refusal. Setup, deadline
/// and post-creation failures may also contain I/O errors.
#[cfg(windows)]
pub fn creation_error_kind(error: &anyhow::Error) -> Option<std::io::ErrorKind> {
    if let Some(error) = error.downcast_ref::<pipe::PipeSpawnError>() {
        return Some(error.0.kind());
    }
    error
        .downcast_ref::<pty::ConPtySpawnError>()
        .map(|error| error.0.kind())
}
