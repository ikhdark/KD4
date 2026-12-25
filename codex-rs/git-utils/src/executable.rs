use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use codex_utils_pty::captured_command::BlockingRun;
use codex_utils_pty::captured_command::CapturePolicy;
use codex_utils_pty::captured_command::HelperAdmission;
use codex_utils_pty::captured_command::HelperConsole;
use codex_utils_pty::captured_command::HelperDescendants;
use codex_utils_pty::captured_command::run_blocking;

const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

static GIT_EXECUTABLE: OnceLock<PathBuf> = OnceLock::new();

/// Resolve Git for Windows' real executable once, without changing inherited PATH.
/// Commands launched by the user and explicitly supplied test executables are unaffected.
pub fn git_executable() -> &'static Path {
    GIT_EXECUTABLE.get_or_init(|| resolve_git_executable().unwrap_or_else(|| PathBuf::from("git")))
}

pub async fn git_executable_async() -> &'static Path {
    if let Some(path) = GIT_EXECUTABLE.get() {
        return path;
    }
    // Resolution must not wait indefinitely for an occupied blocking pool before
    // the caller can enter its own Git-command deadline. Do not cache this fallback.
    let mut task = tokio::task::spawn_blocking(git_executable);
    match tokio::time::timeout(PROBE_TIMEOUT, &mut task).await {
        Ok(Ok(path)) => path,
        _ => {
            task.abort();
            Path::new("git")
        }
    }
}

#[cfg(not(windows))]
fn resolve_git_executable() -> Option<PathBuf> {
    None
}

#[cfg(windows)]
fn resolve_git_executable() -> Option<PathBuf> {
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let policy = CapturePolicy {
        stdout_limit: 32 * 1024,
        stderr_limit: None,
        admission: HelperAdmission::Counted,
        console: HelperConsole::Shared,
        descendants: HelperDescendants::End,
    };
    let run = BlockingRun { deadline: Some(deadline), ..Default::default() };
    let mut command = std::process::Command::new("git");
    command.arg("--exec-path");
    let output = run_blocking(&mut command, &policy, run).ok()?;
    if !output.status.success() {
        return None;
    }
    let path = executable_from_exec_path(&output.stdout)?;
    (Instant::now() < deadline).then_some(path)
}

#[cfg(windows)]
fn executable_from_exec_path(output: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(output)
        .ok()?
        .trim_end_matches(['\r', '\n']);
    let directory = Path::new(text);
    if !directory.is_absolute() || text.contains(['\r', '\n']) {
        return None;
    }
    let executable = directory.join("git.exe");
    executable.is_file().then_some(executable)
}

