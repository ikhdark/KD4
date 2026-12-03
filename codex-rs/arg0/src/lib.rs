use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;

use codex_apply_patch::CODEX_CORE_APPLY_PATCH_ARG1;
use codex_install_context::InstallContext;
use codex_utils_home_dir::find_codex_home;
use tempfile::TempDir;

const APPLY_PATCH_ARG0: &str = "apply_patch";
const MISSPELLED_APPLY_PATCH_ARG0: &str = "applypatch";
const LOCK_FILENAME: &str = ".lock";
const JANITOR_LOCK_FILENAME: &str = ".janitor.lock";
const JANITOR_SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const CLAIMABLE_SESSION_DIR_PREFIX: &str = "codex-arg0-claimable-";
const UNPUBLISHED_DIR_GRACE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
const TOKIO_WORKER_STACK_SIZE_BYTES: usize = 16 * 1024 * 1024;
// Tokio performs Windows child-pipe reads on this runtime's blocking pool, so
// each idle child pipe (stdio MCP servers, piped commands, hosts) holds one
// pool thread for as long as its child lives. At Tokio's default of 512, about
// 256 live children leave no thread for file or configuration work and every
// request waits until a child writes or exits. Idle threads cost address space
// (the stack is only reserved), not committed memory.
#[cfg(windows)]
const TOKIO_MAX_BLOCKING_THREADS: usize = 4096;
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

/// Keeps the per-session PATH entry alive and locked for the process lifetime.
pub struct Arg0PathEntryGuard {
    temp_dir: TempDir,
    _lock_file: File,
}

/// Runs the helper selected by this executable's name or its hidden argv[1]
/// flag; a helper never returns. Returns only when this process is not a
/// helper invocation.
///
/// Helpers run with the environment they inherit, before `.env` values or
/// PATH aliases are applied.
pub fn arg0_dispatch_helper() {
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let exe_name = Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");

    if is_apply_patch_executable(exe_name) {
        codex_apply_patch::main();
    }

    let argv1 = args.next().unwrap_or_default();
    if argv1 == CODEX_CORE_APPLY_PATCH_ARG1 {
        std::process::exit(codex_apply_patch::run_main_with_args(args));
    }
}

fn is_apply_patch_executable(name: &str) -> bool {
    if cfg!(windows) {
        let name = name.to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        name == APPLY_PATCH_ARG0 || name == MISSPELLED_APPLY_PATCH_ARG0
    } else {
        name == APPLY_PATCH_ARG0 || name == MISSPELLED_APPLY_PATCH_ARG0
    }
}


/// The caller must exclude concurrent environment access on Unix.
unsafe fn prepare_path_aliases() -> Option<Arg0PathEntryGuard> {
    let (path_entry_guard, updated_path_env_var) = prepare_path_env_var_with_aliases(
        InstallContext::current(),
        std::env::var_os("PATH"),
        prepare_path_entry_for_codex_aliases,
    );
    if let Some(updated_path_env_var) = updated_path_env_var {
        // SAFETY: The caller guarantees exclusive access during PATH setup.
        unsafe {
            std::env::set_var("PATH", updated_path_env_var);
        }
    }
    path_entry_guard
}

fn prepare_path_env_var_with_aliases(
    install_context: &InstallContext,
    existing_path: Option<OsString>,
    prepare_aliases: impl FnOnce(Option<&OsStr>) -> std::io::Result<(Arg0PathEntryGuard, OsString)>,
) -> (Option<Arg0PathEntryGuard>, Option<OsString>) {
    let package_path = path_env_with_package_path_dir(install_context, existing_path.as_deref());
    let path_for_aliases = package_path.as_deref().or(existing_path.as_deref());

    match prepare_aliases(path_for_aliases) {
        Ok((path_entry, updated_path_env_var)) => (Some(path_entry), Some(updated_path_env_var)),
        Err(err) => {
            // It is possible that Codex will proceed successfully even if
            // creating helper aliases fails, so warn the user and move on.
            eprintln!("WARNING: proceeding, even though we could not create PATH aliases: {err}");
            (None, package_path)
        }
    }
}

/// Prepares the helper aliases and dispatches the async entry point.
///
/// 1.  Load `.env` values from `~/.codex/.env` before creating any threads.
/// 2.  Spawn a main runtime thread with a controlled stack size.
/// 3.  Construct a Tokio multi-thread runtime.
/// 4.  Execute the provided async `main_fn` inside that runtime, forwarding any
///     error. Note that `main_fn` receives [`Arg0DispatchPaths`], which
///     contains the current executable path needed to construct
///     [`codex_core::config::Config`].
///
/// This function should be used to wrap any `main()` function in binary crates
/// in this workspace that depends on these helper CLIs.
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
/// helper dispatch and dotenv loading, before creating any runtime threads.
///
/// # Safety
///
/// On Unix, call during single-threaded process startup. The caller must
/// exclude concurrent environment access, including native readers outside
/// Rust's environment lock, until dotenv and PATH setup have completed.
/// In particular, `prepare_main` must not start threads: it runs before
/// PATH setup so help/version can exit without creating alias files.
pub unsafe fn arg0_dispatch_or_else_with_pre_runtime<P, F, Fut>(prepare_main: P) -> anyhow::Result<()>
where
    P: FnOnce() -> F,
    F: FnOnce(Arg0DispatchPaths) -> Fut + Send + 'static,
    Fut: Future<Output = anyhow::Result<()>>,
{
    // Retain the TempDir so it exists for the lifetime of the invocation of
    // this executable. Admittedly, we could invoke `keep()` on it, but it
    // would be nice to avoid leaving temporary directories behind, if possible.
    arg0_dispatch_helper();
    // SAFETY: The caller guarantees exclusive access during dotenv and PATH setup.
    unsafe { load_dotenv() };
    let main_fn = prepare_main();
    // SAFETY: The preparation callback has not started any threads, and the
    // caller still excludes concurrent environment access.
    let path_entry_guard = unsafe { prepare_path_aliases() };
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
                    if let Some(guard) = &path_entry_guard {
                        // Alias setup and environment mutation are complete. Cleanup
                        // must not delay main or enter Tokio's blocking-work retirement.
                        start_arg0_janitor(guard);
                    }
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
            // Runtime-owned cleanup may still execute PATH aliases.
            drop(path_entry_guard);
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

const ILLEGAL_ENV_VAR_PREFIX: &str = "CODEX_";

/// Load env vars from ~/.codex/.env.
///
/// Security: Do not allow `.env` files to create or modify any variables
/// with names starting with `CODEX_`.
///
/// On Unix, the caller must exclude concurrent environment access.
unsafe fn load_dotenv() {
    if let Ok(codex_home) = find_codex_home()
        && let dotenv_path = codex_home.join(".env")
        && dotenv_path.is_file()
        && let Ok(iter) = dotenvy::from_path_iter(dotenv_path)
    {
        // SAFETY: The caller guarantees exclusive access during dotenv loading.
        unsafe { set_filtered(iter) };
    }
}

/// Applies valid non-`CODEX_` entries, skipping malformed assignments.
/// The caller must exclude concurrent environment access on Unix.
unsafe fn set_filtered<I>(iter: I)
where
    I: IntoIterator<Item = Result<(String, String), dotenvy::Error>>,
{
    for result in iter {
        let (key, value) = match result {
            Ok(entry) => entry,
            // read_line consumes invalid UTF-8 lines. Other read errors may repeat
            // without advancing the reader, so stop instead of spinning.
            Err(dotenvy::Error::Io(err)) if err.kind() != std::io::ErrorKind::InvalidData => break,
            Err(_) => continue,
        };
        if key.to_ascii_uppercase().starts_with(ILLEGAL_ENV_VAR_PREFIX) {
            continue;
        }
        if key.is_empty() || key.contains(['=', '\0']) {
            eprintln!("WARNING: ignoring dotenv assignment with an invalid environment name");
            continue;
        }
        if value.contains('\0') {
            eprintln!("WARNING: ignoring dotenv assignment for {key:?}: value contains NUL");
            continue;
        }
        // SAFETY: The caller guarantees exclusive access during dotenv loading.
        unsafe { std::env::set_var(&key, &value) };
    }
}

/// Creates per-session aliases for this executable: symlinks on Unix and
/// native executable aliases on Windows.
///
/// Returns the temporary directory guard and the PATH value that prepends the
/// temporary directory so `apply_patch` can be on the PATH without requiring the
/// user to install a separate executable, simplifying the deployment of Codex
/// CLI.
/// Debug builds permit CODEX_HOME under the system temporary directory.
///
/// IMPORTANT: Callers must update the environment before multiple threads are spawned.
fn prepare_path_entry_for_codex_aliases(
    existing_path: Option<&OsStr>,
) -> std::io::Result<(Arg0PathEntryGuard, OsString)> {
    let codex_home = find_codex_home()?;
    #[cfg(not(debug_assertions))]
    {
        // Guard against placing helpers in system temp directories outside debug builds.
        let temp_root = std::env::temp_dir();
        if codex_home.starts_with(&temp_root) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Refusing to create helper binaries under temporary dir {temp_root:?} (codex_home: {codex_home:?})"
                ),
            ));
        }
    }

    std::fs::create_dir_all(&codex_home)?;
    // Use a CODEX_HOME-scoped temp root to avoid cluttering the top-level directory.
    // Windows and WSL can share CODEX_HOME without sharing a lock namespace.
    // Keep each OS outside the legacy `tmp/arg0` root so the janitor never
    // retires another platform's live helpers, and older clients cannot
    // delete these helpers while their owning process is still running.
    let temp_root = codex_home
        .join("tmp")
        .join(format!("arg0-{}", std::env::consts::OS));
    std::fs::create_dir_all(&temp_root)?;
    let guard = create_session_dir(&temp_root)?;
    let path = guard.temp_dir.path();
    let exe = std::env::current_exe()?;
    let updated_path_env_var = path_env_with_entry(path, existing_path)?;

    #[cfg(unix)]
    for filename in [APPLY_PATCH_ARG0, MISSPELLED_APPLY_PATCH_ARG0] {
        // Let the kernel preserve argv[0], arguments and stdin; no shell quoting.
        std::os::unix::fs::symlink(&exe, path.join(filename))?;
    }

    #[cfg(windows)]
    write_windows_patch_aliases(path, &exe)?;

    Ok((guard, updated_path_env_var))
}

#[cfg(windows)]
fn write_windows_patch_aliases(path: &Path, exe: &Path) -> std::io::Result<()> {
    // Native aliases dispatch by executable name. No CMD hop is needed, so
    // native callers keep their argument budget, Unicode paths, inherited cwd,
    // and standard handles. Prefer links so launching Codex need not copy the
    // executable. CODEX_HOME and the installation may be on different volumes
    // or on filesystems where neither kind of link is available.
    let mut source = exe.to_path_buf();
    for filename in [APPLY_PATCH_ARG0, MISSPELLED_APPLY_PATCH_ARG0] {
        let alias = path.join(format!("{filename}.exe"));
        if std::fs::hard_link(&source, &alias).is_err()
            && std::os::windows::fs::symlink_file(&source, &alias).is_err()
        {
            std::fs::copy(&source, &alias)?;
            // If the original is on a different volume, the sibling alias can
            // still hard-link to the copy on this volume.
            source = alias;
        }
    }
    Ok(())
}

fn create_session_dir(temp_root: &Path) -> std::io::Result<Arg0PathEntryGuard> {
    let create = || {
        let temp_dir = tempfile::Builder::new()
            .prefix(CLAIMABLE_SESSION_DIR_PREFIX)
            .tempdir_in(temp_root)?;
        let lock_file = lock_session_dir(temp_dir.path())?;
        Ok(Arg0PathEntryGuard {
            temp_dir,
            _lock_file: lock_file,
        })
    };
    match create() {
        // If setup was suspended through the grace period, the janitor can win
        // publication and retire that directory. Retry before exposing any PATH entry.
        Err(err) if lock_publication_raced(&err) => create(),
        result => result,
    }
}

fn lock_publication_raced(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
    )
}

fn lock_session_dir(path: &Path) -> std::io::Result<File> {
    // Publish only an already locked handle so concurrent janitors cannot
    // acquire a newly created session's lock before its owner does. Do not
    // replace a janitor's claim if it won publication.
    let pending_lock = tempfile::NamedTempFile::new_in(path)?;
    pending_lock.as_file().try_lock()?;
    pending_lock
        .persist_noclobber(path.join(LOCK_FILENAME))
        .map_err(|err| err.error)
}

fn path_env_with_package_path_dir(
    install_context: &InstallContext,
    existing_path: Option<&OsStr>,
) -> Option<OsString> {
    let path_dir = install_context
        .package_layout
        .as_ref()
        .and_then(|package_layout| package_layout.path_dir.as_ref())?;
    // Keep package precedence while stripping exact inherited duplicates.
    // Do not normalize or probe paths: spelling can matter on some filesystems.
    let entries = existing_path
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|entry| entry.as_os_str() != path_dir.as_os_str());
    match join_path_with_entry(path_dir, entries) {
        Ok(path) => Some(path),
        Err(err) => {
            eprintln!("WARNING: could not prepend package PATH directory: {err}");
            None
        }
    }
}

fn path_env_with_entry(path_entry: &Path, existing_path: Option<&OsStr>) -> std::io::Result<OsString> {
    // Preserve other PATH entries, in particular aliases owned by live parents.
    join_path_with_entry(
        path_entry,
        existing_path.into_iter().flat_map(std::env::split_paths),
    )
}

fn join_path_with_entry(
    path_entry: &Path,
    entries: impl Iterator<Item = PathBuf>,
) -> std::io::Result<OsString> {
    std::env::join_paths(std::iter::once(path_entry.to_path_buf()).chain(entries))
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))
}

fn start_arg0_janitor(guard: &Arg0PathEntryGuard) {
    let Some(temp_root) = guard.temp_dir.path().parent().map(Path::to_path_buf) else {
        return;
    };
    if let Err(err) = std::thread::Builder::new()
        .name("codex-arg0-janitor".to_owned())
        .spawn(move || {
            if let Err(err) = janitor_cleanup(&temp_root) {
                eprintln!("WARNING: failed to clean up stale arg0 temp dirs: {err}");
            }
        })
    {
        eprintln!("WARNING: could not start arg0 temp dir cleanup: {err}");
    }
}

fn janitor_cleanup(temp_root: &Path) -> std::io::Result<()> {
    // Coordinate only janitors; no launcher waits or needs this lock to set up aliases.
    // Leave the lock file in place so all sweeps keep using the same lock identity.
    let scan_lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(temp_root.join(JANITOR_LOCK_FILENAME))?;
    let Some(mut scan_lock) = try_lock_file(scan_lock)? else {
        return Ok(());
    };
    // A nonempty lock file means a full sweep completed; its modification time
    // marks completion. New or interrupted scans never set the marker.
    let last_sweep = scan_lock
        .metadata()
        .ok()
        .filter(|metadata| metadata.len() > 0);
    if last_sweep
        .as_ref()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < JANITOR_SWEEP_INTERVAL)
    {
        return Ok(());
    }
    let entries = match std::fs::read_dir(temp_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };

    let mut sweep_completed = true;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                sweep_completed = false;
                eprintln!("WARNING: could not enumerate stale arg0 directory in {temp_root:?}: {err}");
                continue;
            }
        };
        let path = entry.path();
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => {}
            Ok(_) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                sweep_completed = false;
                eprintln!("WARNING: could not inspect stale arg0 directory {path:?}: {err}");
                continue;
            }
        }

        // Skip the directory if locking fails or the lock is currently held.
        let _lock_file = match try_lock_dir(&entry) {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(err) => {
                sweep_completed = false;
                eprintln!("WARNING: could not lock stale arg0 directory {path:?}: {err}");
                continue;
            }
        };

        match std::fs::remove_dir_all(&path) {
            Ok(()) => {}
            // Expected TOCTOU race: directory can disappear after read_dir/lock checks.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                sweep_completed = false;
                eprintln!("WARNING: could not remove stale arg0 directory {path:?}: {err}");
            }
        }
    }

    if sweep_completed {
        // Only update the marker under the existing janitor lock and after
        // ownership-checked removals finish. Do not delay retry after errors.
        if last_sweep.is_none() {
            use std::io::Write;
            scan_lock.write_all(b"1")?;
        }
        scan_lock.set_modified(std::time::SystemTime::now())?;
    }
    Ok(())
}

fn try_lock_dir(entry: &std::fs::DirEntry) -> std::io::Result<Option<File>> {
    let dir = entry.path();
    match File::options()
        .read(true)
        .write(true)
        .open(dir.join(LOCK_FILENAME))
    {
        Ok(file) => return try_lock_file(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }

    // A legacy lockless directory has no ownership proof: older writers can
    // overwrite a lock and have no retry protocol. Preserve it regardless of age.
    if !entry
        .file_name()
        .as_encoded_bytes()
        .starts_with(CLAIMABLE_SESSION_DIR_PREFIX.as_bytes())
    {
        return Ok(None);
    }
    let modified = match entry.metadata().and_then(|metadata| metadata.modified()) {
        Ok(modified) => modified,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !modified
        .elapsed()
        .is_ok_and(|age| age >= UNPUBLISHED_DIR_GRACE)
    {
        return Ok(None);
    }

    // Atomically claim the same lock name a writer must publish before it can
    // expose any aliases. A concurrent winner owns the directory instead.
    match lock_session_dir(&dir) {
        Ok(file) => Ok(Some(file)),
        Err(err) if lock_publication_raced(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

fn try_lock_file(lock_file: File) -> std::io::Result<Option<File>> {
    match lock_file.try_lock() {
        Ok(()) => Ok(Some(lock_file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

