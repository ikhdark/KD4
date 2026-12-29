use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::process::ChildTerminator;
use crate::process::ProcessHandle;
use crate::process::PtyHandles;
use crate::process::SharedPtyHandles;
use crate::process::SpawnedProcess;
use crate::process::TerminalSize;
use crate::process::publish_exit_status;

/// `CreateProcessW` refused to create the ConPTY child. Setup, deadline and
/// post-creation failures must not use this marker.
#[derive(Debug)]
pub struct ConPtySpawnError(pub std::io::Error);

impl std::fmt::Display for ConPtySpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for ConPtySpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

struct PtyChildTerminator {
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    job: Option<Arc<crate::win::JobObject>>,
}

impl ChildTerminator for PtyChildTerminator {
    fn replay_control(&self) -> Option<Box<dyn ChildTerminator>> {
        self.job.as_ref().map(|job| Box::new(Arc::clone(job)) as Box<dyn ChildTerminator>)
    }

    fn tree_is_empty(&self) -> std::io::Result<bool> {
        match &self.job {
            Some(job) => job.active_process_count().map(|count| count == 0),
            None => Err(std::io::Error::new(std::io::ErrorKind::Unsupported, crate::process::TREE_ACCOUNTING_UNAVAILABLE)),
        }
    }

    fn kill(&mut self) -> std::io::Result<()> {
        self.killer.kill()
    }

    fn try_kill(&mut self) -> Option<std::io::Result<()>> {
        self.job.as_ref().map(|job| crate::process::require_tree_empty(job.try_terminate()))
    }
}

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
                let mut windows_input = crate::WindowsTtyInputNormalizer::default();
                while let Ok((custody, receipt)) = native_rx.recv() {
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

/// Spawn a process attached to a Windows pseudoconsole.
pub async fn spawn_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    size: TerminalSize,
) -> Result<SpawnedProcess> {
    use portable_pty::MasterPty;

    if program.is_empty() {
        anyhow::bail!("missing program for PTY spawn");
    }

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
        let programs = admission.watch_programs();
        let child = slave.spawn_prepared(command, &admission, launch)?;
        let _runtime = runtime.enter();
        Ok(finish_portable_pty_setup(
            admission, Box::new(master), Box::new(slave), capture, writer, Box::new(child), console, programs,
        ))
    })
    .await
}

fn finish_portable_pty_setup(
    admission: Arc<crate::ManagedRootProcess>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    slave: Box<dyn portable_pty::SlavePty + Send>,
    native_capture: crate::win::conpty::ConPtyCapture,
    writer: Box<dyn std::io::Write + Send>,
    mut child: Box<dyn portable_pty::Child + Send + Sync>,
    console: crate::win::conpty::ConPtyMasterPty,
    programs: Option<Arc<crate::JobPrograms>>,
) -> SpawnedProcess {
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
    let reader_handle = native_capture.forward(stdout_tx, Arc::clone(&capture.stdout));
    let capture_task = reader_handle.abort_handle();
    let wait_job = job.clone();

    let writer_handle = spawn_pty_writer(writer, writer_rx);

    let pty_handles: SharedPtyHandles = Arc::new(StdMutex::new(Some(PtyHandles {
        _slave: slave,
        master: Arc::new(StdMutex::new(master)),
    })));
    let wait_pty_handles = Arc::clone(&pty_handles);
    let (exit_tx, exit_rx) = oneshot::channel::<i32>();
    let exit_status = Arc::new(AtomicBool::new(false));
    let wait_exit_status = Arc::clone(&exit_status);
    let exit_code = Arc::new(StdMutex::new(None));
    let wait_exit_code = Arc::clone(&exit_code);
    let wait_handle = tokio::spawn(async move {
        let _admission = admission;
        let code = 'wait: {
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
    });

    let handle = ProcessHandle::new(
        writer_tx,
        Box::new(PtyChildTerminator {
            killer,
            job,
        }),
        reader_handle,
        Vec::new(),
        writer_handle,
        wait_handle,
        exit_status,
        exit_code,
        Some(pty_handles),
    )
    .with_output_capture(capture)
    .with_programs(programs);

    SpawnedProcess {
        session: handle,
        stdout_rx,
        stderr_rx,
        exit_rx,
    }
}

