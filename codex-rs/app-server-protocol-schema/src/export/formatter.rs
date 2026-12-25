//! Deadline and process-tree ownership for the optional schema formatter.

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use std::env;
#[cfg(not(unix))]
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::time::Duration;
use std::time::Instant;

const TIMEOUT_ENV: &str = "CODEX_SCHEMA_PRETTIER_TIMEOUT_SECS";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
const REAP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(super) fn run_prettier(prettier_bin: &Path, ts_files: &[PathBuf]) -> Result<()> {
    let prettier_files = match std::env::current_dir() {
        Ok(current_dir) => {
            std::borrow::Cow::Owned(prettier_file_arguments(ts_files, &current_dir))
        }
        Err(_) => std::borrow::Cow::Borrowed(ts_files),
    };
    run_prettier_batches(
        prettier_bin,
        prettier_file_batches(prettier_bin, &prettier_files)?,
    )
}

fn prettier_file_arguments(files: &[PathBuf], current_dir: &Path) -> Vec<PathBuf> {
    files
        .iter()
        .map(|file| {
            // Keep the process cwd unchanged: executable, config, and ignore-file
            // resolution must not change merely to shorten repeated prefixes.
            let Ok(relative) = file.strip_prefix(current_dir) else {
                return file.clone();
            };
            let relative = Path::new(".").join(relative);
            if relative.as_os_str().as_encoded_bytes().len()
                < file.as_os_str().as_encoded_bytes().len()
            {
                relative
            } else {
                file.clone()
            }
        })
        .collect()
}

fn prettier_file_batches<'a>(
    prettier: &Path,
    files: &'a [PathBuf],
) -> Result<Vec<&'a [PathBuf]>> {
    #[cfg(not(unix))]
    let (limit, argument_size) = {
        // Windows quoting/escaping and cmd.exe's lower batch-wrapper ceiling.
        let is_batch = prettier
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("cmd") || extension.eq_ignore_ascii_case("bat")
            });
        let limit = if is_batch { 7_000 } else { 30_000 };
        (limit, |path: &Path| path.as_os_str().as_encoded_bytes().len() * 2 + 3)
    };
    #[cfg(unix)]
    let (limit, argument_size) = {
        // Conservative initial budget, including environment, NUL terminators,
        // and pointer tables. E2BIG at exec time splits the unstarted batch.
        const EXEC_BYTES: usize = 128 * 1024;
        const POINTER_BYTES: usize = std::mem::size_of::<*const ()>();
        let environment_bytes = std::env::vars_os().fold(0usize, |bytes, (key, value)| {
            bytes.saturating_add(
                key.as_encoded_bytes().len() + value.as_encoded_bytes().len() + 2 + POINTER_BYTES,
            )
        });
        (
            EXEC_BYTES.saturating_sub(environment_bytes),
            |path: &Path| path.as_os_str().as_encoded_bytes().len() + 1 + POINTER_BYTES,
        )
    };
    let base = argument_size(prettier) + 64;
    let mut batches = Vec::new();
    let mut start = 0;
    let mut size = base;
    for (index, file) in files.iter().enumerate() {
        let next = argument_size(file);
        #[cfg(not(unix))]
        anyhow::ensure!(
            base + next <= limit,
            "Prettier file argument is too long: {}",
            file.display()
        );
        // On Unix the budget is an estimate, not a hard single-file limit.
        if index > start && size + next > limit {
            batches.push(&files[start..index]);
            start = index;
            size = base;
        }
        size += next;
    }
    if start < files.len() {
        batches.push(&files[start..]);
    }
    Ok(batches)
}

fn timeout_env_invalid() -> String {
    format!("{TIMEOUT_ENV} must be a positive number of seconds")
}

fn run_prettier_batches(prettier: &Path, batches: Vec<&[PathBuf]>) -> Result<()> {
    let timeout = match env::var(TIMEOUT_ENV) {
        Ok(value) => {
            let seconds: u64 = value
                .parse()
                .with_context(timeout_env_invalid)?;
            anyhow::ensure!(
                seconds > 0,
                "{}", timeout_env_invalid()
            );
            Duration::from_secs(seconds)
        }
        Err(env::VarError::NotPresent) => DEFAULT_TIMEOUT,
        Err(error) => return Err(error).context(TIMEOUT_ENV),
    };
    let started = Instant::now();
    let deadline_error = || {
        anyhow!(
            "Prettier timed out after {} seconds at {}",
            timeout.as_secs(),
            prettier.display(),
        )
    };
    for batch in batches {
        if started.elapsed() >= timeout {
            return Err(deadline_error());
        }
        let mut command = Command::new(prettier);
        command.args(["--write", "--log-level", "warn"]).args(batch);
        let mut formatter = FormatterChild::spawn(&mut command)
            .with_context(|| format!("Failed to invoke Prettier at {}", prettier.display()))?;
        match wait_until(|| formatter.try_wait(), started, timeout) {
            Ok(Some(status)) if status.success() => {}
            Ok(Some(status)) => return Err(anyhow!("Prettier failed with status {status}")),
            outcome => {
                let error = outcome.err().map_or_else(deadline_error, |error| {
                    anyhow!(error)
                        .context(format!("Failed to wait for Prettier at {}", prettier.display()))
                });
                return match formatter.stop() {
                    Ok(()) => Err(error),
                    Err(cleanup_error) => Err(error)
                        .context(format!("Failed to stop and reap Prettier: {cleanup_error}")),
                };
            }
        }
    }
    Ok(())
}

struct FormatterChild {
    child: Child,
    #[cfg(windows)]
    managed: codex_utils_pty::ManagedRootProcess,
}

impl FormatterChild {
    fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(windows)]
        let managed = {
            use std::os::windows::process::CommandExt;
            let managed = codex_utils_pty::ManagedRootProcess::reserve()?;
            command.creation_flags(codex_utils_pty::WINDOWS_CREATE_SUSPENDED);
            managed
        };
        let formatter = Self {
            child: command.spawn()?,
            #[cfg(windows)]
            managed,
        };
        #[cfg(windows)]
        let mut formatter = formatter;
        #[cfg(windows)]
        if let Err(error) = formatter.managed.attach_and_resume(formatter.child.id()) {
            // Attachment can fail before the Job actually owns this suspended child.
            let _ = formatter.child.kill();
            if let Err(cleanup_error) = formatter.stop() {
                return Err(io::Error::other(format!(
                    "{error}; failed to stop and reap Prettier: {cleanup_error}"
                )));
            }
            return Err(error);
        }
        Ok(formatter)
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn stop(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        let stop = self.managed.terminate();
        if stop.is_err() {
            let _ = self.child.kill();
        }
        if wait_until(|| self.child.try_wait(), Instant::now(), REAP_TIMEOUT)?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "formatter did not exit after termination",
            ));
        }
        stop
    }
}

fn wait_until(
    mut try_wait: impl FnMut() -> io::Result<Option<ExitStatus>>,
    started: Instant,
    timeout: Duration,
) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = try_wait()? {
            return Ok(Some(status));
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(POLL_INTERVAL.min(remaining));
    }
}
