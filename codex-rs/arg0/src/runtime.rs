use std::future::Future;
use std::path::PathBuf;

use crate::Arg0DispatchPaths;

const TOKIO_WORKER_STACK_SIZE_BYTES: usize = 16 * 1024 * 1024;
// Tokio performs Windows child-pipe reads on this runtime's blocking pool, so
// each idle child pipe (stdio MCP servers, piped commands, hosts) holds one
// pool thread for as long as its child lives. At Tokio's default of 512, about
// 256 live children leave no thread for file or configuration work and every
// request waits until a child writes or exits. Idle threads cost address space
// (the stack is only reserved), not committed memory.
#[cfg(windows)]
const TOKIO_MAX_BLOCKING_THREADS: usize = 4096;

pub(super) fn run<F, Fut>(main_fn: F, current_exe: Option<PathBuf>) -> anyhow::Result<()>
where
    F: FnOnce(Arg0DispatchPaths) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>>,
{
    // Regular invocation. Run the async entry point on a thread with the same
    // stack budget as Tokio workers; `Runtime::block_on` otherwise runs the
    // top-level future on the caller's OS stack.
    let (main_result_tx, main_result_rx) = std::sync::mpsc::sync_channel(1);
    let handle = std::thread::Builder::new()
        .name("codex-main".to_string())
        .stack_size(TOKIO_WORKER_STACK_SIZE_BYTES)
        .spawn(move || {
            match std::panic::catch_unwind(build_runtime) {
                Ok(Ok(runtime)) => {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        runtime.block_on(async move {
                            main_fn(Arg0DispatchPaths {
                                codex_self_exe: current_exe,
                            })
                            .await
                        })
                    }));
                    let _ = main_result_tx.send(result);
                    // Keep custody on this thread; a bounded wait on the caller
                    // does not stop blocking I/O already admitted by the runtime.
                    drop(runtime);
                }
                Ok(Err(error)) => {
                    let _ = main_result_tx.send(Ok(Err(error)));
                    drop(main_fn);
                }
                Err(payload) => {
                    let _ = main_result_tx.send(Err(payload));
                    drop(main_fn);
                }
            }
        })?;
    let result = main_result_rx.recv().ok();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);

    // Join off the caller's thread: even thread-local destructors run after
    // the worker body returns, and a notification before that is not retirement.
    let (retired_tx, retired_rx) = std::sync::mpsc::sync_channel(1);
    if let Err(error) = std::thread::Builder::new()
        .name("codex-retire".to_owned())
        .spawn(move || {
            let _ = retired_tx.send(handle.join());
        })
    {
        return retirement_failure(result, RuntimeRetirementFailure::WaiterStart(error));
    }
    match retired_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
        Ok(Ok(())) => match result {
            Some(Ok(result)) => result,
            Some(Err(payload)) => std::panic::resume_unwind(payload),
            None => anyhow::bail!("native runtime exited without a main result"),
        },
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            retirement_failure(result, RuntimeRetirementFailure::Timeout)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            retirement_failure(result, RuntimeRetirementFailure::WaiterDisconnected)
        }
    }
}

#[derive(Debug)]
enum RuntimeRetirementFailure {
    Timeout,
    WaiterStart(std::io::Error),
    WaiterDisconnected,
}

impl std::fmt::Display for RuntimeRetirementFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout => write!(formatter, "native runtime retirement exceeded 5 seconds")?,
            Self::WaiterStart(error) => {
                write!(
                    formatter,
                    "could not start native runtime retirement waiter: {error}"
                )?;
            }
            Self::WaiterDisconnected => {
                write!(formatter, "native runtime retirement waiter disconnected")?;
            }
        }
        write!(
            formatter,
            "; blocking I/O or committed effects may remain pending; recover the session before replaying work"
        )
    }
}

impl std::error::Error for RuntimeRetirementFailure {}

fn retirement_failure(
    main_result: Option<std::thread::Result<anyhow::Result<()>>>,
    failure: RuntimeRetirementFailure,
) -> anyhow::Result<()> {
    match main_result {
        Some(Ok(Err(error))) => Err(error.context(failure)),
        // Arbitrary panic payloads can have blocking destructors. The runtime
        // did not confirm retirement, so do not drop one on the caller thread.
        Some(Err(payload)) => {
            std::mem::forget(payload);
            Err(failure.into())
        }
        _ => Err(failure.into()),
    }
}

/// Handles the binary's last-resort exit if dispatch could not confirm runtime
/// retirement. Normal results keep the caller's usual error reporting.
pub fn exit_on_runtime_retirement_failure(result: anyhow::Result<()>) -> anyhow::Result<()> {
    let error = match result {
        Err(error) if error.is::<RuntimeRetirementFailure>() => error,
        result => return result,
    };

    // Result-returning main would print synchronously, possibly waiting on a
    // stdio lock held by the very task that prevented retirement. Give an
    // independent reporter a brief opportunity, but never join it.
    let (diagnostic_tx, diagnostic_rx) = std::sync::mpsc::channel::<anyhow::Error>();
    let (reported_tx, reported_rx) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .name("codex-retirement-report".to_owned())
        .spawn(move || {
            use std::io::Write;
            if let Ok(error) = diagnostic_rx.recv() {
                let _ = writeln!(std::io::stderr(), "Error: {error:#}");
            }
            let _ = reported_tx.send(());
        })
        .is_ok()
    {
        if let Err(unsent) = diagnostic_tx.send(error) {
            // Even a custom error destructor must not run on the exit path.
            std::mem::forget(unsent);
        }
        let _ = reported_rx.recv_timeout(std::time::Duration::from_millis(50));
    } else {
        std::mem::forget(error);
    }
    std::process::exit(1);
}

fn build_runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    builder.thread_stack_size(TOKIO_WORKER_STACK_SIZE_BYTES);
    #[cfg(windows)]
    builder.max_blocking_threads(TOKIO_MAX_BLOCKING_THREADS);
    Ok(builder.build()?)
}
