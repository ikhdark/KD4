mod environment;
mod runtime;

use std::future::Future;
use std::path::PathBuf;

pub use runtime::exit_on_runtime_retirement_failure;

/// Set to `off` to keep the scheduler's default CPU placement for this process.
const CPU_SET_PREFERENCE_ENV: &str = "CODEX_CPU_SET_PREFERENCE";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Arg0DispatchPaths {
    /// Stable path to the current Codex executable for child re-execs.
    ///
    /// Prefer this over [`std::env::current_exe()`] in code that may run under
    /// a test harness, where `current_exe()` can point at the harness binary
    /// instead of the real Codex CLI.
    pub codex_self_exe: Option<PathBuf>,
}

/// Prepares the package PATH and dispatches the async entry point.
///
/// 1.  Load `.env` values from `~/.codex/.env` before creating any threads.
/// 2.  Spawn a main runtime thread with a controlled stack size.
/// 3.  Construct a Tokio multi-thread runtime.
/// 4.  Execute the provided async `main_fn` inside that runtime, forwarding any
///     error. Note that `main_fn` receives [`Arg0DispatchPaths`], which
///     contains the current executable path needed to construct
///     [`codex_core::config::Config`].
///
/// # Safety
///
/// On Unix, call during single-threaded process startup. The caller must
/// exclude concurrent environment access, including native readers outside
/// Rust's environment lock, until dotenv and PATH setup have completed.
pub unsafe fn arg0_dispatch_or_else<F, Fut>(main_fn: F) -> anyhow::Result<()>
where
    F: FnOnce(Arg0DispatchPaths) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>>,
{
    // SAFETY: The caller guarantees exclusive environment access; this
    // preparation callback only moves the closure to the runtime.
    unsafe { arg0_dispatch_or_else_with_pre_runtime(|| main_fn) }
}

/// Like [`arg0_dispatch_or_else`], but prepares the async entry point after
/// dotenv loading, before creating any runtime threads.
///
/// # Safety
///
/// On Unix, call during single-threaded process startup. The caller must
/// exclude concurrent environment access, including native readers outside
/// Rust's environment lock, until dotenv and PATH setup have completed.
/// In particular, `prepare_main` must not start threads: it runs before
/// PATH setup so help/version can exit without modifying PATH.
pub unsafe fn arg0_dispatch_or_else_with_pre_runtime<P, F, Fut>(prepare_main: P) -> anyhow::Result<()>
where
    P: FnOnce() -> F,
    F: FnOnce(Arg0DispatchPaths) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>>,
{
    // SAFETY: The caller guarantees exclusive access during dotenv and PATH setup.
    unsafe { environment::load_dotenv() };
    let main_fn = prepare_main();
    // SAFETY: The preparation callback has not started any threads, and the
    // caller still excludes concurrent environment access.
    unsafe { environment::prepare_package_path() };
    let current_exe = std::env::current_exe().ok();

    if let Err(error) = codex_process_hardening::disable_execution_speed_throttling() {
        eprintln!("WARNING: could not disable automatic background CPU throttling: {error}");
    }
    // Before any runtime thread starts; child processes are not affected.
    if std::env::var_os(CPU_SET_PREFERENCE_ENV).is_none_or(|value| value != "off")
        && let Err(error) = codex_process_hardening::prefer_largest_last_level_cache()
    {
        eprintln!("WARNING: could not prefer the largest last-level cache: {error}");
    }

    runtime::run(main_fn, current_exe)
}
