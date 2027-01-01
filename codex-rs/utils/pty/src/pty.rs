use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::process::ChildTerminator;
use crate::process::ProcessHandle;
use crate::process::SharedPtyHandles;
use crate::process::SpawnedProcess;
use crate::process::TerminalSize;
use crate::process::publish_exit_status;
use crate::win::conpty::ConPtyCapture;
use crate::win::conpty::ConPtyTerminal;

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

struct PtyChildTerminator(crate::win::WinChildKiller);

impl ChildTerminator for PtyChildTerminator {
    fn replay_control(&self) -> Option<Box<dyn ChildTerminator>> {
        Some(Box::new(Arc::clone(self.0.job())))
    }

    fn tree_is_empty(&self) -> std::io::Result<bool> {
        self.0.job().active_process_count().map(|count| count == 0)
    }

    fn kill(&mut self) -> std::io::Result<()> {
        self.0.kill()
    }

    fn try_kill(&mut self) -> Option<std::io::Result<()>> {
        Some(crate::process::require_tree_empty(self.0.job().try_terminate()))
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
    terminal: ConPtyTerminal,
    job: Arc<crate::win::JobObject>,
    capture: tokio::task::AbortHandle,
) {
    let runtime = tokio::runtime::Handle::current();
    let cutoff = Instant::now() + crate::process::RELEASED_OUTPUT_DRAIN_TIMEOUT;
    let mut terminal = Some(terminal);
    let mut capture_cut = false;

    // Each step is finite, including when the dedicated drain thread cannot
    // start and the shared late-cleanup owner must keep the console alive.
    let mut next_job_check = Instant::now();
    let step = move || {
        let now = Instant::now();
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
            return None;
        }
        if !capture_cut && now >= cutoff {
            capture.abort();
            capture_cut = true;
        }
        Some(if capture_cut { next_job_check } else { next_job_check.min(cutoff) })
    };

    // The continuation must outlive both ProcessHandle drop and its runtime.
    let step_owner = Arc::new(StdMutex::new(Some(step)));
    let thread_owner = Arc::clone(&step_owner);
    if let Err(error) = std::thread::Builder::new()
        .name("codex-conpty-descendants".into())
        .spawn(move || {
            let mut step = thread_owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
            if let Some(step) = step.as_mut() {
                while let Some(next) = step() {
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
            }
        })
    {
        log::warn!("could not start ConPTY descendant drain; retaining its console: {error}");
        crate::process::retain_process_reconciliation(
            move || {
                let mut owner = step_owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(step) = owner.as_mut() {
                    if step().is_some() {
                        return Err(std::io::ErrorKind::WouldBlock.into());
                    }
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
        let command = crate::win::PreparedConPtyCommand::new(&program, &args, &cwd, &env)?;
        launch.check()?;
        let (terminal, capture, writer) = ConPtyTerminal::open(size)?;
        let programs = admission.watch_programs();
        let child = terminal.spawn_prepared(command, &admission, launch)?;
        let _runtime = runtime.enter();
        Ok(finish_pty_setup(admission, terminal, capture, writer, child, programs))
    })
    .await
}

fn finish_pty_setup(
    admission: Arc<crate::ManagedRootProcess>,
    terminal: ConPtyTerminal,
    native_capture: ConPtyCapture,
    writer: std::io::PipeWriter,
    mut child: crate::win::WinChild,
    programs: Option<Arc<crate::JobPrograms>>,
) -> SpawnedProcess {
    let killer = child.killer();

    let (writer_tx, writer_rx) = crate::stdin_channel(128);
    let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>(128);
    let (_stderr_tx, stderr_rx) = mpsc::channel::<Vec<u8>>(1);
    let capture = crate::process::OutputCapture::default();
    capture
        .stderr
        .store(true, std::sync::atomic::Ordering::Release);
    let reader_handle = native_capture.forward(stdout_tx, Arc::clone(&capture.stdout));
    let capture_task = reader_handle.abort_handle();
    let wait_job = Arc::clone(killer.job());

    let writer_handle = spawn_pty_writer(writer, writer_rx);

    let console = terminal.clone();
    let pty_handles: SharedPtyHandles = Arc::new(StdMutex::new(Some(terminal)));
    let wait_pty_handles = Arc::clone(&pty_handles);
    let (exit_tx, exit_rx) = oneshot::channel::<i32>();
    let exit_status = Arc::new(AtomicBool::new(false));
    let wait_exit_status = Arc::clone(&exit_status);
    let exit_code = Arc::new(StdMutex::new(None));
    let wait_exit_code = Arc::clone(&exit_code);
    let wait_handle = tokio::spawn(async move {
        let _admission = admission;
        let code = 'wait: {
            match (&mut child).await {
                Ok(status) => break 'wait status as i32,
                // Keep ownership and the conservative retry path if native
                // waiter setup fails; never report a live child as exited.
                Err(error) => log::warn!("native PTY exit waiter failed: {error}"),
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
                    Ok(Some(status)) => break status as i32,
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
        if !matches!(wait_job.active_process_count(), Ok(0)) {
            retain_console_for_descendants(console, wait_job, capture_task);
        } else {
            // A known-empty console can close normally; keep the primary
            // output reader alive to observe final native EOF.
            tokio::task::spawn_blocking(move || drop(console));
        }
        crate::process::release_pty_handles(&wait_pty_handles);
    });

    let activity_job = Arc::clone(killer.job());
    let handle = ProcessHandle::new(
        writer_tx,
        Box::new(PtyChildTerminator(killer)),
        reader_handle,
        Vec::new(),
        writer_handle,
        wait_handle,
        exit_status,
        exit_code,
        Some(pty_handles),
    )
    .with_output_capture(capture)
    .with_programs(programs)
    .with_job(&activity_job);

    SpawnedProcess {
        session: handle,
        stdout_rx,
        stderr_rx,
        exit_rx,
    }
}

