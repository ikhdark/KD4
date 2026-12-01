//! Deadline and process-tree ownership for the optional schema formatter.

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use std::env;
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

pub(super) fn run_prettier_batches(prettier: &Path, batches: Vec<&[PathBuf]>) -> Result<()> {
    let timeout = match env::var(TIMEOUT_ENV) {
        Ok(value) => {
            let seconds: u64 = value
                .parse()
                .with_context(|| format!("{TIMEOUT_ENV} must be a positive number of seconds"))?;
            anyhow::ensure!(
                seconds > 0,
                "{TIMEOUT_ENV} must be a positive number of seconds"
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
        match wait_until(&mut formatter.child, started, timeout) {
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
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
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

    fn stop(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        let stop = codex_utils_pty::process_group::kill_process_group(self.child.id());
        #[cfg(windows)]
        let stop = self.managed.terminate();
        #[cfg(not(any(unix, windows)))]
        let stop = self.child.kill();
        if stop.is_err() {
            let _ = self.child.kill();
        }
        if wait_until(&mut self.child, Instant::now(), REAP_TIMEOUT)?.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "formatter did not exit after termination",
            ));
        }
        stop
    }
}

fn wait_until(
    child: &mut Child,
    started: Instant,
    timeout: Duration,
) -> io::Result<Option<ExitStatus>> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(POLL_INTERVAL.min(remaining));
    }
}
