use std::collections::HashMap;
use std::io;
use std::io::ErrorKind;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;

use anyhow::Result;
use sha2::Digest;
use sha2::Sha256;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::windows::named_pipe::NamedPipeServer;
use tokio::net::windows::named_pipe::PipeEnd;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::ManagedRootProcess;
use crate::WINDOWS_CREATE_SUSPENDED;
use crate::WINDOWS_PROCESS_OPERATION_TIMEOUT;
use crate::configure_windows_command_args;
use crate::process::ChildTerminator;
use crate::process::ProcessHandle;
use crate::process::SpawnedProcess;
use crate::process::exit_code_from_status;
use crate::process::publish_exit_status;
use crate::managed_process::WindowsOperation;
use crate::managed_process::run_windows_process_operation_before;

use std::os::windows::io::BorrowedHandle;
use std::os::windows::io::IntoRawHandle;
use std::os::windows::io::OwnedHandle;
use std::os::windows::io::RawHandle;

struct PipeChildTerminator {
    // Retains the Windows Job with cancellation control until replay release.
    managed: Arc<ManagedRootProcess>,
    process: Arc<OwnedHandle>,
}

impl ChildTerminator for PipeChildTerminator {
    fn tree_is_empty(&self) -> io::Result<bool> {
        self.managed.tree_is_empty()
    }

    fn replay_control(&self) -> Option<Box<dyn ChildTerminator>> {
        Some(Box::new(self.managed.replay_job()))
    }

    fn kill(&mut self) -> io::Result<()> {
        self.managed.terminate().map_err(|error| self.root_fallback(error))
    }

    fn try_kill(&mut self) -> Option<io::Result<()>> {
        let status = self.managed.try_terminate().map_err(|error| self.root_fallback(error));
        Some(crate::process::require_tree_empty(status))
    }
}

impl PipeChildTerminator {
    fn root_fallback(&self, job_error: io::Error) -> io::Error {
        crate::win::root_fallback_error(
            "pipe",
            job_error,
            crate::win::terminate_process(self.process.as_ref()),
        )
    }
}

fn duplicate_process_handle(process: RawHandle) -> io::Result<OwnedHandle> {
    // SAFETY: The sole caller keeps its Child alive through duplication, so this borrowed
    // process handle remains valid until try_clone_to_owned returns.
    unsafe { BorrowedHandle::borrow_raw(process) }.try_clone_to_owned()
}

/// Reads a child's output through the runtime's completion port. Tokio's own
/// `ChildStdout` and `ChildStderr` block one pool thread per pending read, which
/// aborting the reader cannot interrupt: a descendant that outlives the root and
/// keeps the write end open would then hold up the shutdown of the runtime.
fn overlapped_output(pipe: io::Result<OwnedHandle>) -> io::Result<NamedPipeServer> {
    // SAFETY: into_raw_handle passes on the only ownership. `Stdio::piped` has std
    // create a named pipe and keep its server end, opened for overlapped I/O and
    // already connected to the end that the child gets. std does not document
    // this, so both parts are checked: a handle opened for synchronous I/O cannot
    // be registered with the completion port, and the end is queried below.
    let pipe = unsafe { NamedPipeServer::from_raw_handle(pipe?.into_raw_handle()) }?;
    match pipe.info()?.end {
        PipeEnd::Server => Ok(pipe),
        _ => Err(io::Error::other("child output is not the server end of a pipe")),
    }
}

/// Raw bytes accepted by the output channel through native pipe EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamDigest {
    pub sha256: [u8; 32],
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub(crate) struct PipeDigests {
    pub(crate) stdout: std::sync::OnceLock<StreamDigest>,
    pub(crate) stderr: std::sync::OnceLock<StreamDigest>,
}

async fn read_output_stream<R>(
    mut reader: R,
    output_tx: mpsc::Sender<Vec<u8>>,
    complete: Arc<AtomicBool>,
    digest: &std::sync::OnceLock<StreamDigest>,
) where
    R: AsyncRead + Unpin,
{
    let mut buf = vec![0u8; 8_192];
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => {
                // Publish before the EOF receipt and sender drop. An aborted
                // reader, send failure or read error never certifies a prefix.
                if bytes <= u64::MAX / 8 {
                    let _ = digest.set(StreamDigest {
                        sha256: hash.finalize().into(),
                        bytes,
                    });
                }
                complete.store(true, std::sync::atomic::Ordering::Release);
                break;
            }
            Ok(n) => {
                if output_tx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
                // SHA-256 encodes its input bit length in a u64.
                bytes = bytes.saturating_add(n as u64);
                hash.update(&buf[..n]);
            }
            Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[derive(Clone, Copy)]
enum PipeStdinMode {
    Piped,
    Null,
}

pub use crate::windows_environment::normalized_windows_environment;
pub use crate::windows_environment::windows_environment_value;
/// The Windows pipe owner's actual OS process-creation call failed.
#[derive(Debug)]
pub struct PipeSpawnError(pub io::Error);

impl std::fmt::Display for PipeSpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for PipeSpawnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Windows roots are created suspended and attached to their kill-on-close Job
/// before they are allowed to run.
async fn spawn_process_with_stdin_mode(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
    stdin_mode: PipeStdinMode,
) -> Result<SpawnedProcess> {
    if program.is_empty() {
        anyhow::bail!("missing program for pipe spawn");
    }
    // std::process::Command implicitly invokes CMD for batch files. Native argv
    // must not acquire shell semantics; match ConPTY's explicit-shell boundary.
    if Path::new(program).extension().is_some_and(crate::win::is_batch_extension) {
        anyhow::bail!(
            "Pipe spawn {}", crate::win::BATCH_ARGV_REFUSED
        );
    }

    // Windows resolves a qualified executable before applying current_dir.
    // Anchor relative paths to the requested cwd, but leave bare PATH lookups
    // and absolute paths unchanged, matching ConPTY's qualified-path boundary.
    let program_path = {
        let path = Path::new(program);
        if path.is_relative()
            && (path.components().count() != 1 || program.contains(['/', '\\']))
        {
            std::borrow::Cow::Owned(std::path::absolute(cwd.join(path))?)
        } else {
            std::borrow::Cow::Borrowed(path)
        }
    };
    let mut command = Command::new(program_path.as_os_str());
    command.current_dir(cwd);
    command.env_clear();
    command.envs(normalized_windows_environment(env));
    configure_windows_command_args(command.as_std_mut(), std::ffi::OsStr::new(program), args);
    match stdin_mode {
        PipeStdinMode::Piped => {
            command.stdin(Stdio::piped());
        }
        PipeStdinMode::Null => {
            command.stdin(Stdio::null());
        }
    }
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.creation_flags(WINDOWS_CREATE_SUSPENDED | 0x0800_0000); // CREATE_NO_WINDOW

    let deadline = tokio::time::Instant::now() + WINDOWS_PROCESS_OPERATION_TIMEOUT;
    let managed = ManagedRootProcess::reserve_with_reclaim_before(deadline).await?;
    command.kill_on_drop(true);
    // The native owner retains admission through creation, containment,
    // handle setup, and waiter installation. An undeliverable session terminates on drop,
    // while its detached waiter retains admission until the child has been reaped.
    run_windows_process_operation_before(deadline, move |launch| {
        // Keep an OS spawn refusal separate from timeout and from failures
        // attaching or configuring a process that did spawn.
        launch.check()?;
        Ok::<_, io::Error>(command.spawn().map(|child| {
            finish_pipe_process_setup(child, managed, launch)
        }))
    })
    .await?
    .map_err(PipeSpawnError)?
}

fn finish_pipe_process_setup(
    mut child: tokio::process::Child,
    managed: ManagedRootProcess,
    launch: &WindowsOperation,
) -> Result<SpawnedProcess> {
    let observation = crate::process_observation::observe_process_start(
        crate::process_observation::UNIFIED_PIPE_PRODUCER,
        crate::process_observation::ProcessRole::RequestedRoot,
        child.id(),
    );
    let programs = managed.watch_programs();
    let (windows_terminator, stdout, stderr) = {
        // Complete fallible handle setup while the child is still suspended.
        // If cancellation won, transfer the suspended child before returning.
        let setup = launch
            .check()
            .and_then(|()| {
                child.raw_handle()
                    .ok_or_else(|| io::Error::other("missing child process handle"))
                    .and_then(duplicate_process_handle)
            })
            .and_then(|process| {
                let stdout = child.stdout.take().map(|pipe| overlapped_output(pipe.into_owned_handle())).transpose()?;
                let stderr = child.stderr.take().map(|pipe| overlapped_output(pipe.into_owned_handle())).transpose()?;
                let pid = child.id().ok_or_else(|| io::Error::other("missing child pid"))?;
                managed.attach_and_resume_checked(pid, || launch.check())?;
                Ok((process, stdout, stderr))
            });
        match setup {
            Ok((process, stdout, stderr)) => {
                managed.bind_contained_root(&observation);
                (Arc::new(process), stdout, stderr)
            }
            Err(error) => {
                // Registration transfers native custody immediately. Do not
                // keep this blocking worker while cleanup makes progress.
                drop(managed.cleanup_observed_child(child, observation, /*attached*/ false));
                return Err(error.into());
            }
        }
    };
    let managed = Arc::new(managed);
    let stdin = child.stdin.take();

    let (writer_tx, mut writer_rx) = crate::stdin_channel(128);
    let (stdin_close_tx, mut stdin_close_rx) = tokio::sync::watch::channel(false);
    let (stdin_receipt_tx, stdin_receipt_rx) = tokio::sync::watch::channel(None);
    let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>(128);
    let (stderr_tx, stderr_rx) = mpsc::channel::<Vec<u8>>(128);
    let writer_handle = if let Some(stdin) = stdin {
        tokio::spawn(async move {
            let mut writer = stdin;
            let result: io::Result<()> = async {
                loop {
                    let bytes = tokio::select! {
                        biased;
                        _ = stdin_close_rx.changed(), if !writer_rx.is_closed() => {
                            // Reject new reservations, but drain all accepted bytes.
                            // Sender clones cannot keep the pipe open after close.
                            writer_rx.close();
                            continue;
                        }
                        bytes = writer_rx.recv() => match bytes {
                            Some(bytes) => bytes,
                            None => break,
                        },
                    };
                    writer.write_all(&bytes).await?;
                    writer.flush().await?;
                }
                writer.shutdown().await
            }.await;
            // The OS write handle must be gone before EOF is acknowledged.
            drop(writer);
            stdin_receipt_tx.send_replace(Some(result.map_err(|error| (error.kind(), error.to_string()))));
        })
    } else {
        drop(writer_rx);
        stdin_receipt_tx.send_replace(Some(Ok(())));
        tokio::spawn(async {})
    };

    let digests = Arc::new(PipeDigests::default());
    let capture = crate::process::OutputCapture {
        pipe_digests: Some(Arc::clone(&digests)),
        ..Default::default()
    };
    if stdout.is_none() {
        capture
            .stdout
            .store(true, std::sync::atomic::Ordering::Release);
    }
    if stderr.is_none() {
        capture
            .stderr
            .store(true, std::sync::atomic::Ordering::Release);
    }
    let stdout_handle = stdout.map(|stdout| {
        let stdout_tx = stdout_tx.clone();
        let complete = Arc::clone(&capture.stdout);
        let digests = Arc::clone(&digests);
        tokio::spawn(async move {
            read_output_stream(stdout, stdout_tx, complete, &digests.stdout).await;
        })
    });
    let stderr_handle = stderr.map(|stderr| {
        let stderr_tx = stderr_tx.clone();
        let complete = Arc::clone(&capture.stderr);
        let digests = Arc::clone(&digests);
        tokio::spawn(async move {
            read_output_stream(stderr, stderr_tx, complete, &digests.stderr).await;
        })
    });
    let mut reader_abort_handles = Vec::new();
    if let Some(handle) = stdout_handle.as_ref() {
        reader_abort_handles.push(handle.abort_handle());
    }
    if let Some(handle) = stderr_handle.as_ref() {
        reader_abort_handles.push(handle.abort_handle());
    }
    let reader_handle = tokio::spawn(async move {
        if let Some(handle) = stdout_handle {
            let _ = handle.await;
        }
        if let Some(handle) = stderr_handle {
            let _ = handle.await;
        }
    });

    let (exit_tx, exit_rx) = oneshot::channel::<i32>();
    let exit_status = Arc::new(AtomicBool::new(false));
    let wait_exit_status = Arc::clone(&exit_status);
    let exit_code = Arc::new(StdMutex::new(None));
    let wait_exit_code = Arc::clone(&exit_code);
    let wait_managed = Arc::clone(&managed);
    let usage = (Arc::clone(&windows_terminator), Arc::clone(&capture.resources));
    let wait_handle: JoinHandle<()> = tokio::spawn(async move {
        let wait = child.wait();
        let status = match wait.await {
            Ok(status) => status,
            Err(error) => {
                log::warn!("failed to observe pipe exit; retaining child and admission: {error}");
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    if let Ok(Some(status)) = child.try_wait() {
                        break status;
                    }
                }
            }
        };
        {
            let (process, resources) = usage;
            let _ = resources.set(crate::ProcessResources::observe(&process, wait_managed.usage()));
        }
        let code = exit_code_from_status(status);
        publish_exit_status(&wait_exit_status, &wait_exit_code, code);
        let _ = exit_tx.send(code);

        let finish_exit = move || {
            // Admission and the original Job stay owned through preservation.
            let _managed = wait_managed;
            observation.root_reaped();
            if let Err(error) = _managed.preserve_descendants() {
                log::warn!("Windows pipe descendant preservation uncertain after root exit: {error}");
            }
        };
        let _ = tokio::task::spawn_blocking(finish_exit).await;
    });

    let job = managed.conpty_job();
    let handle = ProcessHandle::new(
        writer_tx,
        Box::new(PipeChildTerminator {
            managed,
            process: windows_terminator,
        }),
        reader_handle,
        reader_abort_handles,
        writer_handle,
        wait_handle,
        exit_status,
        exit_code,
        None,
    )
    .with_output_capture(capture)
    .with_programs(programs)
    .with_job(&job)
    .with_stdin_close_request(stdin_close_tx)
    .with_stdin_close_receipt(stdin_receipt_rx);

    Ok(SpawnedProcess {
        session: handle,
        stdout_rx,
        stderr_rx,
        exit_rx,
    })
}

/// Spawn with writable pipe input.
pub async fn spawn_process(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Result<SpawnedProcess> {
    spawn_process_with_stdin_mode(program, args, cwd, env, PipeStdinMode::Piped).await
}

/// Spawn a pipe process with closed stdin.
pub async fn spawn_process_no_stdin(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Result<SpawnedProcess> {
    spawn_process_with_stdin_mode(program, args, cwd, env, PipeStdinMode::Null).await
}

