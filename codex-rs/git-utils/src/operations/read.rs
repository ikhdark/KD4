//! Owns running one bounded read-only Git command with hooks, grafts, lazy fetch and prompts disabled.

use std::process::Command;

use codex_utils_pty::captured_command::BlockingRun;
use codex_utils_pty::captured_command::CaptureFailure;
use codex_utils_pty::captured_command::CapturePolicy;
use codex_utils_pty::captured_command::CapturedStream;
use codex_utils_pty::captured_command::HelperAdmission;
use codex_utils_pty::captured_command::HelperConsole;
use codex_utils_pty::captured_command::HelperDescendants;
use codex_utils_pty::captured_command::run_blocking;

use crate::operations::GitCommandControl;
use crate::operations::run_git_output_with_input;

/// Remove exactly one Git record delimiter, not whitespace in the pathname.
pub(crate) fn strip_git_line_ending(value: &str) -> &str {
    let Some(line) = value.strip_suffix('\n') else {
        return value;
    };
    #[cfg(windows)]
    return line.strip_suffix('\r').unwrap_or(line);
    #[cfg(not(windows))]
    return line;
}

pub(crate) fn git_diagnostic(bytes: &[u8]) -> String {
    const LIMIT: usize = 2048;
    let truncated = bytes.len() > LIMIT;
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(LIMIT)]);
    let text = text.trim();
    if truncated {
        format!("{text} … (Git diagnostic truncated)")
    } else {
        text.to_string()
    }
}

pub(crate) struct ReadCancellation(pub(crate) GitCommandControl);

impl Drop for ReadCancellation {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

const READ_TIMEOUT: &str = "Git read exceeded its 30-second deadline; no repository writes were requested";

const READ_CANCELLED: &str = "Git read cancelled; no repository writes were requested";
const REPOSITORY_NOT_TRUSTED: &str = "Git refused this repository: it is not trusted by Git's safe.directory (dubious ownership), and Git reads never override that. Only the user should add a safe.directory exception, after confirming they trust its owner.";

fn git_read_control_error(error: std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::Interrupted => {
            READ_CANCELLED.to_string()
        }
        std::io::ErrorKind::TimedOut => READ_TIMEOUT.to_string(),
        _ => error.to_string(),
    }
}

/// Apply the operation deadline to queue admission as well as running Git.
/// A dropped future aborts queued work and signals cancellation if it already started.
pub(crate) async fn spawn_git_read<T: Send + 'static>(
    run: impl FnOnce(&GitCommandControl) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }

    let control = GitCommandControl::new();
    let deadline = tokio::time::Instant::from_std(control.deadline());
    let _cancellation = ReadCancellation(control.clone());
    let mut task = AbortOnDrop(tokio::task::spawn_blocking(move || {
        control.check().map_err(git_read_control_error)?;
        let output = run(&control)?;
        control.check().map_err(git_read_control_error)?;
        Ok(output)
    }));
    tokio::time::timeout_at(deadline, &mut task.0)
        .await
        .map_err(|_| READ_TIMEOUT.to_string())?
        .map_err(|error| error.to_string())?
}

pub(crate) fn read_git(
    dir: &std::path::Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<String, String> {
    String::from_utf8(read_git_bytes(dir, args, limit, control)?)
        .map_err(|_| "Git read requires UTF-8 text".into())
}

/// For output whose free-form metadata (author names, subjects) may use a
/// legacy encoding; ASCII structural fields still decode exactly.
pub(crate) fn read_git_lossy(
    dir: &std::path::Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&read_git_bytes(dir, args, limit, control)?).into_owned())
}

fn read_git_bytes(
    dir: &std::path::Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<Vec<u8>, String> {
    let output = read_git_command(dir, args, limit, control)?;
    if !output.status.success() {
        return Err(format!("Git read failed: {}", git_diagnostic(&output.stderr)));
    }
    Ok(output.stdout)
}

/// The same bounded, hardened read owner, retaining exit status and exact bytes.
pub(crate) fn read_git_command(
    dir: &std::path::Path,
    args: &[&str],
    limit: usize,
    control: &GitCommandControl,
) -> Result<std::process::Output, String> {
    read_git_command_with(dir, args, None, &[], limit, control)
}

/// `index` replaces the live index (GIT_INDEX_FILE) for commands that would
/// otherwise write refreshed stat data back to it. `config` keys are passed
/// verbatim in a fresh GIT_CONFIG_KEY_n frame: `-c` splits at the first
/// `=`, which repository-named keys may contain (filter driver `x=y`).
pub(crate) fn read_git_command_with(
    dir: &std::path::Path,
    args: &[&str],
    index: Option<&std::path::Path>,
    config: &[(String, &str)],
    limit: usize,
    control: &GitCommandControl,
) -> Result<std::process::Output, String> {
    read_git_command_with_input(dir, args, index, config, limit, control, None)
}

pub(crate) fn read_git_command_with_input(
    dir: &std::path::Path,
    args: &[&str],
    index: Option<&std::path::Path>,
    config: &[(String, &str)],
    limit: usize,
    control: &GitCommandControl,
    input: Option<&[u8]>,
) -> Result<std::process::Output, String> {
    let command = git_read_command(dir, args, index, config);
    // The shared owner's cancel/timeout text describes working-file writes.
    let output = run_git_output_with_input(command, limit, control, input)
        .map_err(git_read_control_error)?;
    if crate::info::is_dubious_ownership_stderr(output.status.success(), &output.stderr) {
        return Err(format!(
            "{REPOSITORY_NOT_TRUSTED} Git: {}",
            git_diagnostic(&output.stderr)
        ));
    }
    Ok(output)
}

fn git_read_command(
    dir: &std::path::Path,
    args: &[&str],
    index: Option<&std::path::Path>,
    config: &[(String, &str)],
) -> Command {
    let mut command = Command::new(crate::git_executable());
    crate::operations::configure_git_read(&mut command, dir, index, config);
    command
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        // Disabling replace refs does not disable the legacy graft file.
        .env("GIT_GRAFT_FILE", crate::DISABLED_HOOKS_PATH)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.fsmonitor=false", "-c"])
        .arg(format!("core.hooksPath={}", crate::DISABLED_HOOKS_PATH));
    // No safe.directory override: a repository Git does not trust (e.g. a
    // C:\.git another user planted above cwd) is refused below. Every entry
    // point starts with rev-parse, which fails closed, whereas config,
    // hash-object and diff would silently fall back to non-repository mode.
    command.args(args);
    command
}

/// Stdout of a Git read that was allowed to stop at its limit.
pub enum GitReadPrefix {
    Complete(Vec<u8>),
    /// Git was ended after writing more than the limit; these are the first bytes.
    Truncated(Vec<u8>),
}

/// One hardened Git read before `deadline`. Short lookups run beside the
/// managed-root limit. `None` means that Git failed or time ran out.
pub fn read_git_prefix(
    dir: &std::path::Path,
    args: &[&str],
    input: &[u8],
    limit: usize,
    deadline: std::time::Instant,
) -> Option<GitReadPrefix> {
    let policy = CapturePolicy {
        stdout_limit: limit as u64,
        stderr_limit: None,
        admission: HelperAdmission::Uncounted,
        console: HelperConsole::Shared,
        descendants: HelperDescendants::End,
    };
    let run = BlockingRun {
        input: Some(input),
        deadline: Some(deadline),
        ..Default::default()
    };
    match run_blocking(&mut git_read_command(dir, args, None, &[]), &policy, run) {
        Ok(output) => output
            .status
            .success()
            .then_some(GitReadPrefix::Complete(output.stdout)),
        Err(CaptureFailure::LimitExceeded { captured, .. }) => captured
            .partial(CapturedStream::Stdout)
            .ok()
            .map(GitReadPrefix::Truncated),
        Err(_) => None,
    }
}
