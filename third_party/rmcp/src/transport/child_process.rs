use std::process::Stdio;

use futures::future::Future;
use process_wrap::tokio::{ChildWrapper, CommandWrap};
use tokio::process::{ChildStderr, ChildStdin, ChildStdout};

use super::{RxJsonRpcMessage, Transport, TxJsonRpcMessage, async_rw::AsyncRwTransport};
use crate::RoleClient;

const MAX_WAIT_ON_DROP_SECS: u64 = 3;
/// The parts of a child process.
type ChildProcessParts = (
    ChildWithCleanup,
    ChildStdout,
    ChildStdin,
    Option<ChildStderr>,
);

/// Extract the stdio handles from a spawned child.
/// Returns `(child, stdout, stdin, stderr)` where `stderr` is `Some` only
/// if the process was spawned with `Stdio::piped()`.
#[inline]
fn child_process(child: Box<dyn ChildWrapper>) -> std::io::Result<ChildProcessParts> {
    // A successfully spawned child is already ours even if a caller supplied
    // an unsupported stdio configuration or a wrapper took a pipe.
    let mut child = ChildWithCleanup { inner: Some(child) };
    let pipes = child
        .inner
        .as_mut()
        .expect("child just installed")
        .inner_mut();
    let child_stdin = pipes
        .stdin()
        .take()
        .ok_or_else(|| std::io::Error::other("MCP child stdin must be a piped handle"))?;
    let child_stdout = pipes
        .stdout()
        .take()
        .ok_or_else(|| std::io::Error::other("MCP child stdout must be a piped handle"))?;
    let child_stderr = pipes.stderr().take();
    Ok((child, child_stdout, child_stdin, child_stderr))
}

pub struct TokioChildProcess {
    child: ChildWithCleanup,
    transport: AsyncRwTransport<RoleClient, ChildStdout, ChildStdin>,
}

pub struct ChildWithCleanup {
    inner: Option<Box<dyn ChildWrapper>>,
}

impl Drop for ChildWithCleanup {
    fn drop(&mut self) {
        let Some(mut inner) = self.inner.take() else {
            return;
        };
        if matches!(inner.try_wait(), Ok(Some(_))) {
            return;
        }
        // Request termination now, not from a Tokio task that might never run
        // (outside a runtime or during runtime shutdown). Use the outer wrapper
        // so Windows job-object children get group termination.
        if let Err(error) = inner.start_kill() {
            tracing::warn!(%error, "Error killing child process");
        }
        // Reap even when no Tokio runtime is active. Polling try_wait is
        // bounded and independent of any runtime that was driving child I/O.
        if let Err(error) = std::thread::Builder::new()
            .name("mcp-child-reaper".into())
            .spawn(move || {
                let deadline = std::time::Instant::now()
                    + std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS);
                loop {
                    match inner.try_wait() {
                        Ok(Some(_)) => return,
                        Ok(None) if std::time::Instant::now() < deadline => {
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                        Ok(None) => {
                            tracing::warn!("Timed out reaping MCP child process");
                            return;
                        }
                        Err(error) => {
                            tracing::warn!(%error, "Error reaping MCP child process");
                            return;
                        }
                    }
                }
            })
        {
            tracing::warn!(%error, "Could not start MCP child reaper");
        }
    }
}

/// Wait up to `MAX_WAIT_ON_DROP_SECS` for the child to exit.
/// Returns `Ok(None)` if it is still running when the timeout expires.
async fn wait_for_exit(
    child: &mut Box<dyn ChildWrapper>,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let timeout = std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS);
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(status)) => {
            tracing::info!("Child exited gracefully {}", status);
            Ok(Some(status))
        }
        Ok(Err(e)) => {
            tracing::warn!("Error waiting for child: {e}");
            Err(e)
        }
        Err(_) => Ok(None),
    }
}

/// Discard output while waiting instead of requiring it to be valid MCP
/// messages. A descendant can hold stdout open after child exit, so EOF must
/// not be required to finish the wait.
async fn while_draining_stdout<T>(
    transport: &mut AsyncRwTransport<RoleClient, ChildStdout, ChildStdin>,
    wait: impl Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    tokio::pin!(wait);
    tokio::select! {
        result = &mut wait => result,
        drained = transport.drain_child_stdout() => {
            if let Err(error) = drained {
                tracing::debug!(%error, "Stopped draining MCP child stdout");
            }
            wait.await
        }
    }
}

impl TokioChildProcess {
    /// Convenience: spawn with default `piped` stdio
    pub fn new(command: impl Into<CommandWrap>) -> std::io::Result<Self> {
        let (proc, _ignored) = TokioChildProcessBuilder::new(command).spawn()?;
        Ok(proc)
    }

    /// Builder entry-point allowing fine-grained stdio control.
    pub fn builder(command: impl Into<CommandWrap>) -> TokioChildProcessBuilder {
        TokioChildProcessBuilder::new(command)
    }

    /// Get the process ID of the child process.
    pub fn id(&self) -> Option<u32> {
        self.child.inner.as_ref()?.id()
    }

    /// Gracefully shutdown the child process
    ///
    /// This follows the stdio shutdown sequence from the MCP specification:
    /// close the transport to the child process (the server) and wait for it to
    /// exit; if it doesn't exit within the timeout, send `SIGTERM` (Unix only) and
    /// wait again; if it still doesn't exit, kill it.
    pub async fn graceful_shutdown(&mut self) -> std::io::Result<()> {
        // The child stays in its cleanup guard until it has exited or been killed, so if this
        // future is cancelled partway through, dropping the transport still kills the child.
        let Some(child) = self.child.inner.as_mut() else {
            return Ok(());
        };
        self.transport.close_child_stdin().await;

        if while_draining_stdout(&mut self.transport, wait_for_exit(child))
            .await?
            .is_some()
        {
            self.child.inner = None;
            return Ok(());
        }

        #[cfg(unix)]
        match child.signal(libc::SIGTERM) {
            Ok(()) => {
                if while_draining_stdout(&mut self.transport, wait_for_exit(child))
                    .await?
                    .is_some()
                {
                    self.child.inner = None;
                    return Ok(());
                }
            }
            Err(e) => tracing::warn!("Error sending SIGTERM to child: {e}"),
        }

        if let Err(e) = child.kill().await {
            tracing::warn!("Error killing child: {e}");
            return Err(e);
        }
        self.child.inner = None;
        Ok(())
    }

    /// Take ownership of the inner child process
    pub fn into_inner(mut self) -> Option<Box<dyn ChildWrapper>> {
        self.child.inner.take()
    }
}

/// Builder for `TokioChildProcess` allowing custom `Stdio` configuration.
pub struct TokioChildProcessBuilder {
    cmd: CommandWrap,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
}

impl TokioChildProcessBuilder {
    fn new(cmd: impl Into<CommandWrap>) -> Self {
        Self {
            cmd: cmd.into(),
            stdin: Stdio::piped(),
            stdout: Stdio::piped(),
            stderr: Stdio::inherit(),
        }
    }

    /// Override the child stdin configuration (must yield a piped handle).
    pub fn stdin(mut self, io: impl Into<Stdio>) -> Self {
        self.stdin = io.into();
        self
    }
    /// Override the child stdout configuration (must yield a piped handle).
    pub fn stdout(mut self, io: impl Into<Stdio>) -> Self {
        self.stdout = io.into();
        self
    }
    /// Override the child stderr configuration.
    pub fn stderr(mut self, io: impl Into<Stdio>) -> Self {
        self.stderr = io.into();
        self
    }

    /// Spawn the child process. Returns the transport plus an optional captured stderr handle.
    pub fn spawn(mut self) -> std::io::Result<(TokioChildProcess, Option<ChildStderr>)> {
        self.cmd
            .command_mut()
            .stdin(self.stdin)
            .stdout(self.stdout)
            .stderr(self.stderr);

        let (child, stdout, stdin, stderr_opt) = child_process(self.cmd.spawn()?)?;

        let transport = AsyncRwTransport::new(stdout, stdin);
        let proc = TokioChildProcess { child, transport };
        Ok((proc, stderr_opt))
    }
}

impl Transport<RoleClient> for TokioChildProcess {
    type Error = std::io::Error;

    fn set_peer_protocol_version(&mut self, version: &crate::model::ProtocolVersion) {
        self.transport.set_peer_protocol_version(version);
    }

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.transport.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.transport.receive()
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.graceful_shutdown()
    }
}

pub trait ConfigureCommandExt {
    fn configure(self, f: impl FnOnce(&mut Self)) -> Self;
}

impl ConfigureCommandExt for tokio::process::Command {
    fn configure(mut self, f: impl FnOnce(&mut Self)) -> Self {
        f(&mut self);
        self
    }
}

/// Resolve the absolute path to an executable using the system `PATH`,
/// then return a [`tokio::process::Command`] pointing at it.
///
/// This is especially useful on Windows where `.cmd` / `.exe` shim scripts
/// (e.g. `npx.cmd`) are not reliably found by [`tokio::process::Command`]
/// without a fully-qualified path.
///
/// # Example
/// ```rust,no_run
/// use rmcp::transport::{which_command, ConfigureCommandExt};
///
/// # fn example() -> std::io::Result<()> {
/// let cmd = which_command("npx")?
///     .configure(|cmd| {
///         cmd.arg("-y").arg("@modelcontextprotocol/server-everything");
///     });
/// # Ok(())
/// # }
/// ```
#[cfg(feature = "which-command")]
pub fn which_command(
    name: impl AsRef<std::ffi::OsStr>,
) -> std::io::Result<tokio::process::Command> {
    let resolved = which::which(name.as_ref())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::NotFound, e))?;
    Ok(tokio::process::Command::new(resolved))
}

#[cfg(feature = "which-command")]
#[cfg(test)]
mod tests_which {
    #[test]
    fn which_command_resolves_known_binary() {
        // `ls` exists on every Unix system, `cmd` on Windows
        #[cfg(unix)]
        let result = super::which_command("ls");
        #[cfg(windows)]
        let result = super::which_command("cmd");

        assert!(result.is_ok());
    }

    #[test]
    fn which_command_fails_for_nonexistent() {
        let result = super::which_command("this_binary_definitely_does_not_exist_12345");
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }
}

#[cfg(all(windows, test))]
mod windows_tests {
    use std::io::{Read, Write};

    use process_wrap::tokio::CommandWrapper;
    use tokio::{io::AsyncReadExt, process::Command};

    use super::*;

    fn fixture(mode: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "transport::child_process::windows_tests::child_fixture",
            "--ignored",
            "--nocapture",
        ]);
        command.env("RMCP_CHILD_FIXTURE_MODE", mode);
        command
    }

    #[test]
    #[ignore = "invoked in its own child process by the Windows transport tests"]
    fn child_fixture() {
        let Ok(mode) = std::env::var("RMCP_CHILD_FIXTURE_MODE") else {
            return;
        };
        if mode == "drain" {
            std::io::stdin().read_to_end(&mut Vec::new()).unwrap();
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(&vec![b'x'; 1 << 20]).unwrap();
            stdout.flush().unwrap();
            eprint!("drained");
        } else {
            eprint!("ready");
            std::thread::sleep(std::time::Duration::from_secs(15));
        }
    }

    async fn expect_stderr_end(mut stderr: ChildStderr) -> Vec<u8> {
        let mut output = Vec::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stderr.read_to_end(&mut output),
        )
        .await
        .expect("child should have exited")
        .unwrap();
        output
    }

    #[tokio::test]
    async fn drops_child_outside_tokio_runtime() {
        let (process, stderr) = TokioChildProcess::builder(fixture("wait"))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = stderr.unwrap();
        let mut ready = [0u8; 5];
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            stderr.read_exact(&mut ready),
        )
        .await
        .expect("child fixture is running")
        .unwrap();
        assert_eq!(&ready, b"ready");
        std::thread::spawn(move || drop(process)).join().unwrap();
        expect_stderr_end(stderr).await;
    }

    #[derive(Debug)]
    struct CaptureStderr(std::sync::Arc<std::sync::Mutex<Option<ChildStderr>>>);

    impl CommandWrapper for CaptureStderr {
        fn post_spawn(
            &mut self,
            _command: &mut Command,
            child: &mut tokio::process::Child,
            _core: &CommandWrap,
        ) -> std::io::Result<()> {
            *self.0.lock().unwrap() = child.stderr.take();
            Ok(())
        }
    }

    #[tokio::test]
    async fn cleans_up_after_unsupported_pipes() {
        for stdin_missing in [true, false] {
            let captured = Default::default();
            let mut command: CommandWrap = fixture("wait").into();
            command.wrap(CaptureStderr(std::sync::Arc::clone(&captured)));
            let mut builder = TokioChildProcess::builder(command).stderr(Stdio::piped());
            builder = if stdin_missing {
                builder.stdin(Stdio::null())
            } else {
                builder.stdout(Stdio::null())
            };
            let result = builder.spawn();
            assert!(result.is_err());
            let stderr = captured
                .lock()
                .unwrap()
                .take()
                .expect("fixture was spawned");
            expect_stderr_end(stderr).await;
        }
    }

    #[tokio::test]
    async fn graceful_exit_drains_final_stdout() {
        let (mut process, stderr) = TokioChildProcess::builder(fixture("drain"))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        process.graceful_shutdown().await.unwrap();
        assert_eq!(expect_stderr_end(stderr.unwrap()).await, b"drained");
    }
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use tokio::process::Command;

    use super::*;

    #[tokio::test]
    async fn test_tokio_child_process_drop() {
        let r = TokioChildProcess::new(Command::new("sleep").configure(|cmd| {
            cmd.arg("30");
        }));
        assert!(r.is_ok());
        let child_process = r.unwrap();
        let id = child_process.id();
        assert!(id.is_some());
        let id = id.unwrap();
        // Drop the child process
        drop(child_process);
        // Wait a moment to allow the cleanup task to run
        tokio::time::sleep(std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS + 1)).await;
        // Check if the process is still running
        let status = Command::new("ps")
            .arg("-p")
            .arg(id.to_string())
            .status()
            .await;
        match status {
            Ok(status) => {
                assert!(
                    !status.success(),
                    "Process with PID {} is still running",
                    id
                );
            }
            Err(e) => {
                panic!("Failed to check process status: {}", e);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_tokio_child_process_graceful_shutdown_sends_sigterm_before_kill() {
        // A server that ignores stdin EOF but exits cleanly on SIGTERM, recording that it did.
        let marker = std::env::temp_dir().join(format!(
            "rmcp-sigterm-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!(
            "trap 'echo term > \"{}\"; exit 0' TERM; while :; do sleep 0.1; done",
            marker.display()
        );
        let mut child_process = TokioChildProcess::new(Command::new("sh").configure(|cmd| {
            cmd.arg("-c").arg(&script);
        }))
        .unwrap();

        let started = std::time::Instant::now();
        child_process.graceful_shutdown().await.unwrap();

        assert!(
            marker.exists(),
            "child was killed without receiving SIGTERM first"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2 * MAX_WAIT_ON_DROP_SECS),
            "child exited on SIGTERM, so the kill timeout should not be reached"
        );
        let _ = std::fs::remove_file(&marker);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_tokio_child_process_cancelled_graceful_shutdown_still_cleans_up() {
        // A server that ignores both stdin EOF and SIGTERM.
        let mut child_process = TokioChildProcess::new(Command::new("sh").configure(|cmd| {
            cmd.arg("-c")
                .arg("trap '' TERM; while :; do sleep 0.1; done");
        }))
        .unwrap();
        let id = child_process.id().unwrap();

        // Cancel the shutdown during the second wait, after SIGTERM and before the kill.
        let shutdown = tokio::time::timeout(
            std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS + 1),
            child_process.graceful_shutdown(),
        )
        .await;
        assert!(
            shutdown.is_err(),
            "shutdown should still be waiting when the timeout fires"
        );

        // Dropping the transport must still clean the child up.
        drop(child_process);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let status = Command::new("ps")
            .arg("-p")
            .arg(id.to_string())
            .status()
            .await
            .unwrap();
        assert!(
            !status.success(),
            "Process with PID {} survived a cancelled graceful_shutdown",
            id
        );
    }

    #[tokio::test]
    async fn test_tokio_child_process_graceful_shutdown() {
        let r = TokioChildProcess::new(Command::new("sleep").configure(|cmd| {
            cmd.arg("30");
        }));
        assert!(r.is_ok());
        let mut child_process = r.unwrap();
        let id = child_process.id();
        assert!(id.is_some());
        let id = id.unwrap();
        child_process.graceful_shutdown().await.unwrap();
        // Wait a moment to allow the cleanup task to run
        tokio::time::sleep(std::time::Duration::from_secs(MAX_WAIT_ON_DROP_SECS + 1)).await;
        // Check if the process is still running
        let status = Command::new("ps")
            .arg("-p")
            .arg(id.to_string())
            .status()
            .await;
        match status {
            Ok(status) => {
                assert!(
                    !status.success(),
                    "Process with PID {} is still running",
                    id
                );
            }
            Err(e) => {
                panic!("Failed to check process status: {}", e);
            }
        }
    }
}
