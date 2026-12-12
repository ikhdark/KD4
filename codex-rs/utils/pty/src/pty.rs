use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;
#[cfg(not(any(unix, windows)))]
use portable_pty::CommandBuilder;
#[cfg(not(any(unix, windows)))]
use portable_pty::native_pty_system;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
#[cfg(not(unix))]
use tokio::task::JoinHandle;

use crate::process::ChildTerminator;
use crate::process::ProcessHandle;
use crate::process::ProcessSignal;
use crate::process::PtyHandles;
use crate::process::PtyMasterHandle;
use crate::process::SharedPtyHandles;
use crate::process::SpawnedProcess;
use crate::process::TerminalSize;
use crate::process::publish_exit_status;

/// `CreateProcessW` refused to create the ConPTY child. Setup, deadline and
/// post-creation failures must not use this marker.
#[cfg(windows)]
#[derive(Debug)]
pub struct ConPtySpawnError(pub std::io::Error);

#[cfg(windows)]
impl std::fmt::Display for ConPtySpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(windows)]
impl std::error::Error for ConPtySpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

#[cfg(not(unix))]
struct PtyChildTerminator {
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    #[cfg(windows)]
    job: Option<Arc<crate::win::JobObject>>,
}

#[cfg(not(unix))]
impl ChildTerminator for PtyChildTerminator {
    #[cfg(windows)]
    fn replay_control(&self) -> Option<Box<dyn ChildTerminator>> {
        self.job.as_ref().map(|job| Box::new(Arc::clone(job)) as Box<dyn ChildTerminator>)
    }

    #[cfg(windows)]
    fn tree_is_empty(&self) -> std::io::Result<bool> {
        match &self.job {
            Some(job) => job.active_process_count().map(|count| count == 0),
            None => Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "tree accounting unavailable")),
        }
    }

    fn signal(&mut self, signal: ProcessSignal) -> std::io::Result<()> {
        Err(crate::process::unsupported_signal(signal))
    }

    fn kill(&mut self) -> std::io::Result<()> {
        self.killer.kill()
    }

    #[cfg(windows)]
    fn try_kill(&mut self) -> Option<std::io::Result<()>> {
        self.job.as_ref().map(|job| crate::process::require_tree_empty(job.try_terminate()))
    }
}

#[cfg(not(unix))]
fn spawn_pty_writer<W>(mut writer: W, mut receiver: mpsc::Receiver<crate::StdinPayload>) -> JoinHandle<()>
where
    W: std::io::Write + Send + 'static,
{
    tokio::spawn(async move {
        let Some(first) = receiver.recv().await else {
            return;
        };
        type WriteRequest = (crate::StdinPayload, oneshot::Sender<std::io::Result<()>>);
        let (send, native_rx) = std::sync::mpsc::channel::<WriteRequest>();
        if let Err(error) = std::thread::Builder::new()
            .name("codex-pty-writer".into())
            .spawn(move || {
                #[cfg(windows)]
                let mut windows_input = crate::WindowsTtyInputNormalizer::default();
                while let Ok((custody, receipt)) = native_rx.recv() {
                    #[cfg(windows)]
                    let custody = {
                        let mut custody = custody;
                        windows_input.normalize_payload(&mut custody);
                        custody
                    };
                    let result = writer.write_all(&custody).and_then(|()| writer.flush());
                    let wrote = result.is_ok();
                    // Native WriteFile can no longer retain the charged payload.
                    drop(custody);
                    if receipt.send(result).is_err() || !wrote {
                        break;
                    }
                }
            })
        {
            log::warn!("could not start native PTY writer: {error}");
            return;
        }
        let mut next = Some(first);
        while let Some(payload) = next {
            let (receipt, complete) = oneshot::channel();
            if send.send((payload, receipt)).is_err() || !matches!(complete.await, Ok(Ok(()))) {
                break;
            }
            next = receiver.recv().await;
        }
    })
}

/// Preserve attached descendants independently of the root and replay handles.
/// The tool output channel has its own bounded cutoff; after that, discard
/// descendant output so the native console's bounded pipe cannot stall them.
#[cfg(windows)]
fn retain_console_for_descendants(
    terminal: crate::win::conpty::ConPtyMasterPty,
    job: Arc<crate::win::JobObject>,
    capture: tokio::task::AbortHandle,
) {
    let runtime = tokio::runtime::Handle::current();
    let cutoff = std::time::Instant::now() + crate::process::RELEASED_OUTPUT_DRAIN_TIMEOUT;
    let mut terminal = Some(terminal);
    let mut capture_cut = false;

    // Each step is finite, including when the dedicated drain thread cannot
    // start and the shared late-cleanup owner must keep the console alive.
    let mut next_job_check = std::time::Instant::now();
    let step = move || -> std::io::Result<()> {
        let now = std::time::Instant::now();
        let mut job_empty = false;
        if now >= next_job_check {
            // Keep draining and honor the capture cutoff when Job accounting
            // itself is uncertain; only a positive empty observation releases it.
            job_empty = matches!(job.active_process_count(), Ok(0));
            next_job_check = now + Duration::from_millis(100);
        }
        if job_empty {
            if let Some(terminal) = terminal.take() {
                // ClosePseudoConsole can block; do not put it in the shared
                // reconciliation queue or under an output task's lock.
                runtime.spawn_blocking(move || drop(terminal));
            }
            return Ok(());
        }
        if !capture_cut && now >= cutoff {
            capture.abort();
            capture_cut = true;
        }
        Err(std::io::ErrorKind::WouldBlock.into())
    };

    // The continuation must outlive both ProcessHandle drop and its runtime.
    let step_owner = Arc::new(StdMutex::new(Some(Box::new(step) as Box<dyn FnMut() -> std::io::Result<()> + Send>)));
    let thread_owner = Arc::clone(&step_owner);
    if let Err(error) = std::thread::Builder::new()
        .name("codex-conpty-descendants".into())
        .spawn(move || {
            let mut step = thread_owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
            if let Some(step) = step.as_mut() {
                while step().is_err() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        })
    {
        log::warn!("could not start ConPTY descendant drain; retaining its console: {error}");
        crate::process::retain_process_reconciliation(
            "codex-conpty-descendants",
            move || {
                let mut owner = step_owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(step) = owner.as_mut() {
                    step()?;
                    owner.take();
                }
                Ok(())
            },
            |error| log::error!("could not start ConPTY descendant reconciliation; console retained: {error}"),
        );
    }
}

// Native readers return WouldBlock when no bytes are available. Queue backpressure and
// retry delays belong to this abortable async owner, never to a lifetime-long worker.
#[cfg(not(any(unix, windows)))]
fn spawn_pty_reader<R>(
    mut reader: R,
    output: mpsc::Sender<Vec<u8>>,
    complete: Arc<AtomicBool>,
) -> JoinHandle<()>
where
    R: std::io::Read + Send + 'static,
{
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8_192];
        loop {
            let result = tokio::task::spawn_blocking(move || {
                let result = reader.read(&mut buf);
                (reader, buf, result)
            })
            .await;
            let Ok((returned_reader, returned_buf, result)) = result else {
                break;
            };
            reader = returned_reader;
            buf = returned_buf;
            match result {
                Ok(0) => {
                    complete.store(true, std::sync::atomic::Ordering::Release);
                    break;
                }
                Ok(n) => {
                    buf.truncate(n);
                    if output.send(buf).await.is_err() {
                        break;
                    }
                    buf = vec![0u8; 8_192];
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(_) => break,
            }
        }
    })
}

/// Spawn a process attached to a PTY, returning handles for stdin, split output, and exit.
pub async fn spawn_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    arg0: &Option<String>,
    size: TerminalSize,
) -> Result<SpawnedProcess> {
    spawn_process_with_inherited_fds(program, args, cwd, env, arg0, size, &[]).await
}

/// Spawn a process attached to a Windows pseudoconsole.
pub async fn spawn_process_with_inherited_fds(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    arg0: &Option<String>,
    size: TerminalSize,
    inherited_fds: &[i32],
) -> Result<SpawnedProcess> {
    if program.is_empty() {
        anyhow::bail!("missing program for PTY spawn");
    }

    // ConPTY does not support argv[0] overrides or inherited Unix descriptors.
    let _ = (arg0, inherited_fds);

    #[cfg(windows)]
    {
        spawn_process_portable(program, args, cwd, env, size).await
    }
    #[cfg(not(windows))]
    anyhow::bail!("KD4 PTY execution requires Windows");
}

#[cfg(not(unix))]
async fn spawn_process_portable(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    size: TerminalSize,
) -> Result<SpawnedProcess> {
    #[cfg(windows)]
    {
        use portable_pty::MasterPty;

        let deadline = tokio::time::Instant::now() + crate::WINDOWS_PROCESS_OPERATION_TIMEOUT;
        let admission = Arc::new(crate::ManagedRootProcess::reserve_with_reclaim_before(deadline).await?);
        let (program, args, cwd, env) = (program.to_owned(), args.to_vec(), cwd.to_owned(), env.clone());
        let runtime = tokio::runtime::Handle::current();
        // Own native setup and waiter installation together. An unclaimed result
        // drops its fully-owned session and the detached waiter retains admission.
        crate::managed_process::run_windows_process_operation_before(deadline, move |launch| {
            let command = crate::win::PsuedoCon::prepare_managed_command(&program, &args, &cwd, &env)?;
            launch.check()?;
            let (master, slave, capture) =
                crate::win::ConPtySystem::default().open_managed_owned(size.into())?;
            let console = master.clone();
            let writer = master.take_writer()?;
            let child = slave.spawn_prepared(command, &admission, launch)?;
            let _runtime = runtime.enter();
            Ok(finish_portable_pty_setup(
                admission, Box::new(master), Box::new(slave), capture, writer, Box::new(child), console,
            ))
        })
        .await
    }
    #[cfg(not(any(unix, windows)))]
    {
        let admission = Arc::new(crate::ManagedRootProcess::reserve_with_reclaim().await?);
        let (program, args, cwd, env) = (program.to_owned(), args.to_vec(), cwd.to_owned(), env.clone());
        let runtime = tokio::runtime::Handle::current();
        let observation = crate::process_observation::ProcessObservationContext::current();
        tokio::task::spawn_blocking(move || {
            crate::process_observation::ProcessObservationContext::scope_sync(observation, || {
                let system = native_pty_system();
                let portable_pty::PtyPair { master, slave } = system.openpty(size.into())?;
                let reader = master.try_clone_reader()?;
                let writer = master.take_writer()?;
                let mut command = CommandBuilder::new(program);
                command.cwd(cwd);
                command.env_clear();
                command.args(args);
                for (key, value) in env {
                    command.env(key, value);
                }
                let child = slave.spawn_command(command)?;
                let _runtime = runtime.enter();
                Ok(finish_portable_pty_setup(admission, master, slave, reader, writer, child))
            })
        })
        .await?
    }
}

#[cfg(not(unix))]
fn finish_portable_pty_setup(
    admission: Arc<crate::ManagedRootProcess>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    slave: Box<dyn portable_pty::SlavePty + Send>,
    #[cfg(not(windows))] reader: Box<dyn std::io::Read + Send>,
    #[cfg(windows)] native_capture: crate::win::conpty::ConPtyCapture,
    writer: Box<dyn std::io::Write + Send>,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    #[cfg(windows)] console: crate::win::conpty::ConPtyMasterPty,
) -> SpawnedProcess {
    #[cfg(windows)]
    let job = (child.as_mut() as &mut dyn portable_pty::Child)
        .downcast_mut::<crate::win::WinChild>()
        .map(|child| child.job());
    let killer = child.clone_killer();

    let (writer_tx, writer_rx) = crate::stdin_channel(128);
    let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>(128);
    let (_stderr_tx, stderr_rx) = mpsc::channel::<Vec<u8>>(1);
    let capture = crate::process::OutputCapture::default();
    capture
        .stderr
        .store(true, std::sync::atomic::Ordering::Release);
    #[cfg(windows)]
    let reader_handle = native_capture.forward(stdout_tx, Arc::clone(&capture.stdout));
    #[cfg(not(windows))]
    let reader_handle = spawn_pty_reader(reader, stdout_tx, Arc::clone(&capture.stdout));
    #[cfg(windows)]
    let capture_task = reader_handle.abort_handle();
    #[cfg(windows)]
    let wait_job = job.clone();

    let writer_handle = spawn_pty_writer(writer, writer_rx);

    let pty_handles: SharedPtyHandles = Arc::new(StdMutex::new(Some(PtyHandles {
        _slave: if cfg!(windows) { Some(slave) } else { None },
        _master: PtyMasterHandle::Resizable(Arc::new(StdMutex::new(master))),
    })));
    #[cfg(windows)]
    let wait_pty_handles = Arc::clone(&pty_handles);
    let (exit_tx, exit_rx) = oneshot::channel::<i32>();
    let exit_status = Arc::new(AtomicBool::new(false));
    let wait_exit_status = Arc::clone(&exit_status);
    let exit_code = Arc::new(StdMutex::new(None));
    let wait_exit_code = Arc::clone(&exit_code);
    let wait_handle = tokio::spawn(async move {
        let _admission = admission;
        let code = 'wait: {
            #[cfg(windows)]
            if let Some(native_child) = (child.as_mut() as &mut dyn portable_pty::Child)
                .downcast_mut::<crate::win::WinChild>()
            {
                match native_child.await {
                    Ok(status) => break 'wait status.exit_code() as i32,
                    // Keep ownership and the conservative retry path if native
                    // waiter setup fails; never report a live child as exited.
                    Err(error) => log::warn!("native PTY exit waiter failed: {error}"),
                }
            }
            let mut warned = false;
            loop {
                // Native status checks are short; an idle child never occupies a blocking
                // worker needed to deliver the input that will let it exit.
                let result = match tokio::task::spawn_blocking(move || {
                    let result = child.try_wait();
                    (child, result)
                })
                .await
                {
                    Ok(result) => result,
                    Err(error) => {
                        log::error!("PTY status worker failed: {error}");
                        return;
                    }
                };
                child = result.0;
                match result.1 {
                    Ok(Some(status)) => break status.exit_code() as i32,
                    Ok(None) => {}
                    Err(error) => {
                        if !warned {
                            log::warn!("failed to observe PTY exit; retaining child: {error}");
                            warned = true;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        publish_exit_status(&wait_exit_status, &wait_exit_code, code);
        let _ = exit_tx.send(code);
        #[cfg(windows)]
        {
            if let Some(job) = wait_job
                && !matches!(job.active_process_count(), Ok(0))
            {
                retain_console_for_descendants(console, job, capture_task);
            } else {
                // A known-empty console can close normally; keep the primary
                // output reader alive to observe final native EOF.
                tokio::task::spawn_blocking(move || drop(console));
            }
            crate::process::release_pty_handles(&wait_pty_handles);
        }
    });

    let handle = ProcessHandle::new(
        writer_tx,
        Box::new(PtyChildTerminator {
            killer,
            #[cfg(windows)]
            job,
        }),
        reader_handle,
        Vec::new(),
        writer_handle,
        wait_handle,
        exit_status,
        exit_code,
        Some(pty_handles),
        /*resizer*/ None,
    )
    .with_output_capture(capture);

    SpawnedProcess {
        session: handle,
        stdout_rx,
        stderr_rx,
        exit_rx,
    }
}

