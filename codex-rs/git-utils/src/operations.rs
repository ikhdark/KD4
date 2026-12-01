use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::DISABLED_HOOKS_PATH;
use crate::GitToolingError;
use crate::historical::GIT_ROUTING_ENV;
use crate::historical::git_diagnostic;
use crate::historical::strip_git_line_ending;
use crate::info::get_git_repo_root;
use crate::info::is_dubious_ownership_stderr;

pub(crate) fn ensure_git_repository_with_control(
    path: &Path,
    control: &GitCommandControl,
) -> Result<(), GitToolingError> {
    match run_git_for_stdout_with_control(
        path,
        vec![
            OsString::from("rev-parse"),
            OsString::from("--is-inside-work-tree"),
        ],
        /*env*/ None,
        control,
    ) {
        Ok(output) if output.trim() == "true" => Ok(()),
        Ok(_) => Err(GitToolingError::NotAGitRepository {
            path: path.to_path_buf(),
        }),
        Err(GitToolingError::GitCommand { status, .. }) if status.code() == Some(128) => {
            Err(GitToolingError::NotAGitRepository {
                path: path.to_path_buf(),
            })
        }
        Err(err) => Err(err),
    }
}

/// Resolves `HEAD`, returning `Ok(None)` only when it does not resolve yet
/// (an unborn branch).
///
/// `rev-parse --verify --quiet` exits with status 1 when the name does not
/// resolve and with 128 for every fatal failure, so a corrupt or unreadable
/// repository is reported as an error rather than as "no HEAD yet".
pub(crate) fn resolve_head(path: &Path) -> Result<Option<String>, GitToolingError> {
    resolve_head_with_control(path, &GitCommandControl::new())
}

/// Controlled variant retains the same distinction between unborn HEAD and fatal Git errors.
pub(crate) fn resolve_head_with_control(
    path: &Path,
    control: &GitCommandControl,
) -> Result<Option<String>, GitToolingError> {
    match run_git_for_stdout_with_control(
        path,
        vec![
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from("--quiet"),
            OsString::from("HEAD"),
        ],
        /*env*/ None,
        control,
    ) {
        Ok(sha) => Ok(Some(sha)),
        Err(GitToolingError::GitCommand { status, .. }) if status.code() == Some(1) => Ok(None),
        Err(other) => Err(other),
    }
}

pub(crate) fn resolve_repository_root(path: &Path) -> Result<PathBuf, GitToolingError> {
    resolve_repository_root_with_control(path, &GitCommandControl::new())
}

pub(crate) fn resolve_repository_root_with_control(
    path: &Path,
    control: &GitCommandControl,
) -> Result<PathBuf, GitToolingError> {
    let root = run_git_for_stdout_exact_limited_with_control(
        path,
        vec![
            OsString::from("rev-parse"),
            OsString::from("--show-toplevel"),
        ],
        /*env*/ None,
        DEFAULT_GIT_OUTPUT_LIMIT,
        control,
    )?;
    Ok(PathBuf::from(strip_git_line_ending(&root)))
}

pub(crate) fn run_git_for_stdout<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_for_stdout_exact(dir, args, env).map(|value| value.trim().to_string())
}

pub(crate) fn run_git_for_stdout_with_control<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
    control: &GitCommandControl,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_for_stdout_exact_limited_with_control(dir, args, env, DEFAULT_GIT_OUTPUT_LIMIT, control)
        .map(|value| value.trim().to_string())
}

/// Source bytes and NUL-delimited path inventories must not be whitespace-trimmed.
pub(crate) fn run_git_for_stdout_exact<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_for_stdout_exact_limited(dir, args, env, DEFAULT_GIT_OUTPUT_LIMIT)
}

pub(crate) fn run_git_for_stdout_exact_limited<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
    stdout_limit: usize,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_for_stdout_exact_limited_with_control(
        dir,
        args,
        env,
        stdout_limit,
        &GitCommandControl::new(),
    )
}

fn run_git_for_stdout_exact_limited_with_control<I, S>(
    dir: &Path,
    args: I,
    env: Option<&[(OsString, OsString)]>,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> Result<String, GitToolingError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    control.check()?;
    let run = run_git(
        crate::git_executable(),
        dir,
        collect_git_args(args),
        env,
        stdout_limit,
        control,
    )?;
    let stdout = String::from_utf8(run.output.stdout).map_err(|source| {
        GitToolingError::GitOutputUtf8 {
            command: build_command_string(&run.command),
            source,
        }
    })?;
    control.check()?;
    Ok(stdout)
}

fn collect_git_args<I, S>(args: I) -> Vec<OsString>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    args.into_iter()
        .map(|arg| OsString::from(arg.as_ref()))
        .collect()
}

fn run_git(
    git: &Path,
    dir: &Path,
    args: Vec<OsString>,
    env: Option<&[(OsString, OsString)]>,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> Result<GitRun, GitToolingError> {
    let args_vec = git_args_with_hardening(&args, None);
    let output = run_git_attempt(git, dir, &args_vec, env, stdout_limit, control)?;
    if output.status.success() {
        return Ok(GitRun {
            command: args_vec,
            output,
        });
    }

    let mut command_args = args_vec;
    let mut status = output.status;
    let mut stderr = output.stderr;
    if is_dubious_ownership_stderr(status.success(), &stderr)
        && let Some(repo_root) = get_git_repo_root(dir)
    {
        let retry_args = git_args_with_hardening(&args, Some(repo_root.as_path()));
        let retry_output = run_git_attempt(git, dir, &retry_args, env, stdout_limit, control)?;
        if retry_output.status.success() {
            return Ok(GitRun {
                command: retry_args,
                output: retry_output,
            });
        }
        command_args = retry_args;
        status = retry_output.status;
        stderr = retry_output.stderr;
    }

    Err(GitToolingError::GitCommand {
        command: build_command_string(&command_args),
        status,
        stderr: git_diagnostic(&stderr),
    })
}

fn git_args_with_hardening(args: &[OsString], safe_directory: Option<&Path>) -> Vec<OsString> {
    let mut args_vec = Vec::with_capacity(args.len() + 4);
    // Keep internal Git helper commands independent of configured hook directories.
    args_vec.push(OsString::from("-c"));
    args_vec.push(OsString::from(format!(
        "core.hooksPath={DISABLED_HOOKS_PATH}"
    )));
    if let Some(safe_directory) = safe_directory {
        args_vec.push(OsString::from("-c"));
        args_vec.push(OsString::from(format!(
            "safe.directory={}",
            safe_directory.to_string_lossy()
        )));
    }
    args_vec.extend(args.iter().cloned());
    args_vec
}

fn run_git_attempt(
    git: &Path,
    dir: &Path,
    args: &[OsString],
    env: Option<&[(OsString, OsString)]>,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> Result<std::process::Output, GitToolingError> {
    let mut command = Command::new(git);
    command.current_dir(dir);
    for &name in GIT_ROUTING_ENV {
        command.env_remove(name);
    }
    if let Some(envs) = env {
        for (key, value) in envs {
            command.env(key, value);
        }
    }
    command.args(args);
    Ok(run_git_output(command, stdout_limit, control)?)
}

fn build_command_string(args: &[OsString]) -> String {
    if args.is_empty() {
        return "git".to_string();
    }
    let joined = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    format!("git {joined}")
}

struct GitRun {
    command: Vec<OsString>,
    output: std::process::Output,
}

pub(crate) const DEFAULT_GIT_OUTPUT_LIMIT: usize = 64 * 1024 * 1024;
const GIT_STDERR_LIMIT: usize = 1024 * 1024;

/// One deadline/cancellation owner across the subprocesses of a Git operation.
#[derive(Clone)]
pub(crate) struct GitCommandControl {
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
}

impl GitCommandControl {
    pub(crate) fn new() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(30),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(crate) fn check(&self) -> std::io::Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Git operation cancelled; working files may be partially changed; inspect before retrying",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "Git operation exceeded 30 seconds; working files may be partially changed; inspect before retrying",
            ));
        }
        Ok(())
    }
}

pub(crate) fn check_git_output_limits(
    stdout: &std::fs::File,
    stderr: &std::fs::File,
    stdout_limit: usize,
) -> std::io::Result<()> {
    if stdout.metadata()?.len() > stdout_limit as u64
        || stderr.metadata()?.len() > GIT_STDERR_LIMIT as u64
    {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,
            "Git output exceeds the supported capture limit"));
    }
    Ok(())
}

pub(crate) fn read_git_output(
    mut stdout: std::fs::File,
    mut stderr: std::fs::File,
    status: std::process::ExitStatus,
    stdout_limit: usize,
) -> std::io::Result<std::process::Output> {
    use std::io::Read;
    use std::io::Seek;
    check_git_output_limits(&stdout, &stderr, stdout_limit)?;
    stdout.rewind()?;
    stderr.rewind()?;
    let mut stdout_bytes = Vec::new();
    let mut stderr_bytes = Vec::new();
    // Recheck actual bytes too: an inherited writer can grow a file after stat.
    stdout.take(stdout_limit as u64 + 1).read_to_end(&mut stdout_bytes)?;
    stderr.take(GIT_STDERR_LIMIT as u64 + 1).read_to_end(&mut stderr_bytes)?;
    if stdout_bytes.len() > stdout_limit || stderr_bytes.len() > GIT_STDERR_LIMIT {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData,
            "Git output grew beyond the supported capture limit"));
    }
    Ok(std::process::Output { status, stdout: stdout_bytes, stderr: stderr_bytes })
}

/// Use temporary files, not pipe-reader threads which can outlive cancellation.
/// The existing Windows Job owner contains filters/helpers before they can run.
pub(crate) fn run_git_output(
    command: Command,
    stdout_limit: usize,
    control: &GitCommandControl,
) -> std::io::Result<std::process::Output> {
    run_git_output_with_input(command, stdout_limit, control, None)
}

/// File-backed stdin preserves the same bounded process lifetime without a
/// pipe writer that could block or outlive cancellation.
pub(crate) fn run_git_output_with_input(
    mut command: Command,
    stdout_limit: usize,
    control: &GitCommandControl,
    input: Option<&[u8]>,
) -> std::io::Result<std::process::Output> {
    control.check()?;
    let stdin = if let Some(input) = input {
        use std::io::Seek;
        use std::io::Write;
        let mut file = tempfile::tempfile()?;
        file.write_all(input)?;
        file.rewind()?;
        std::process::Stdio::from(file)
    } else {
        std::process::Stdio::null()
    };
    let stdout = tempfile::tempfile()?;
    let stderr = tempfile::tempfile()?;
    command
        .stdin(stdin)
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    let managed = {
        use std::os::windows::process::CommandExt;
        command.creation_flags(codex_utils_pty::WINDOWS_CREATE_SUSPENDED);
        codex_utils_pty::ManagedRootProcess::reserve()?
    };
    control.check()?;
    let mut child = SyncGitChild {
        child: command.spawn()?,
        #[cfg(unix)]
        group_settled: false,
        #[cfg(windows)]
        managed,
    };
    #[cfg(windows)]
    {
        control.check()?;
        child.managed.attach_and_resume(child.child.id())?;
    }
    let status = loop {
        control.check()?;
        check_git_output_limits(&stdout, &stderr, stdout_limit)?;
        #[cfg(unix)]
        if codex_utils_pty::process_group::has_exited_without_reaping(child.child.id())? {
            // Signal the remaining group while the root still reserves its
            // numeric PID; never signal a reusable PID after wait reaps it.
            child.terminate_group()?;
            let status = child.child.wait()?;
            control.check()?;
            break status;
        }
        #[cfg(not(unix))]
        if let Some(status) = child.child.try_wait()? {
            control.check()?;
            break status;
        }
        let remaining = control.deadline.saturating_duration_since(Instant::now());
        let interval = Duration::from_millis(5).min(remaining);
        if !interval.is_zero() {
            #[cfg(windows)]
            codex_utils_pty::process_group::wait_for_child_exit_timeout(
                &child.child,
                interval.as_millis() as u32,
            )?;
            #[cfg(not(windows))]
            std::thread::sleep(interval);
        }
    };
    let output = read_git_output(stdout, stderr, status, stdout_limit)?;
    control.check()?;
    Ok(output)
}

struct SyncGitChild {
    child: std::process::Child,
    #[cfg(unix)]
    group_settled: bool,
    #[cfg(windows)]
    managed: codex_utils_pty::ManagedRootProcess,
}

#[cfg(unix)]
impl SyncGitChild {
    fn terminate_group(&mut self) -> std::io::Result<()> {
        if !self.group_settled {
            codex_utils_pty::process_group::kill_process_group(self.child.id())?;
            self.group_settled = true;
        }
        Ok(())
    }
}

impl Drop for SyncGitChild {
    fn drop(&mut self) {
        #[cfg(unix)]
        let _ = self.terminate_group();
        #[cfg(windows)]
        let _ = self.managed.terminate();
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            // Bound the cleanup observer too; the Job retains kill-on-close.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && self.child.try_wait().ok().flatten().is_none() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(5)));
            }
        }
    }
}

