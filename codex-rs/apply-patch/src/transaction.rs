//! Advisory endpoint ownership for cooperating local patch processes. This does
//! not exclude editors/commands that do not participate, or provide remote CAS.
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use async_io::Timer;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;
use tokio::task::JoinHandle;

use crate::FileRevisionGuard;
use crate::Hunk;
use crate::preflight::endpoints::mutation_endpoint_identity;

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(10);
const CONTENTION_RETRY_BUDGET: Duration = Duration::from_millis(200);
const CONTENTION_MAX_BACKOFF: Duration = Duration::from_millis(40);

pub(crate) struct PatchTransaction {
    // Never unlink lock files: a waiter must not lock a different inode from an
    // existing owner. Closing handles releases ownership, including on crash.
    _locks: Vec<File>,
}

struct LeaseEndpoint {
    path: PathUri,
    identity: String,
    mutated: bool,
}

async fn identities(
    hunks: &[Hunk],
    guards: &[FileRevisionGuard],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    validated: Option<&HashMap<PathUri, String>>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<Vec<LeaseEndpoint>> {
    let mut seen = HashSet::new();
    let mut endpoints = Vec::new();
    // Visit mutations first, so a matching guard never downgrades their lease.
    // Deduplicate only equal lexical URIs here; different aliases still resolve
    // independently, and the lock keys are coalesced separately.
    for hunk in hunks {
        check_cancelled(is_cancelled())?;
        let source = hunk.resolve_path(cwd)?;
        let destination = match hunk {
            Hunk::UpdateFile {
                move_path: Some(destination),
                ..
            } => Some(cwd.join(&destination.to_string_lossy())?),
            _ => None,
        };
        for path in std::iter::once(source).chain(destination) {
            check_cancelled(is_cancelled())?;
            if seen.insert(path.clone()) {
                let identity = match validated.and_then(|validated| validated.get(&path)) {
                    Some(identity) => identity.clone(),
                    None => mutation_endpoint_identity(fs, &path, sandbox).await?,
                };
                endpoints.push(LeaseEndpoint {
                    path,
                    identity,
                    mutated: true,
                });
            }
        }
    }

    for guard in guards {
        check_cancelled(is_cancelled())?;
        let path = cwd.join(&guard.path.to_string_lossy())?;
        if seen.insert(path.clone()) {
            let identity = mutation_endpoint_identity(fs, &path, sandbox).await?;
            endpoints.push(LeaseEndpoint {
                path,
                identity,
                mutated: false,
            });
        }
    }
    check_cancelled(is_cancelled())?;
    Ok(endpoints)
}

fn lease_key(identity: &str) -> String {
    // Keep prospective and existing Windows endpoints in the same namespace,
    // including after creation changes their canonical spelling. Conservatively
    // serialize case-distinct files even in case-sensitive Windows directories.
    if cfg!(windows) {
        identity.to_lowercase()
    } else {
        identity.to_owned()
    }
}

pub(crate) async fn acquire(
    hunks: &[Hunk],
    guards: &[FileRevisionGuard],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    validated: Option<&HashMap<PathUri, String>>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<Option<PatchTransaction>> {
    check_cancelled(is_cancelled())?;
    if !fs.uses_host_native_paths() {
        // Host paths cannot coordinate a remote backend. Its existing executor
        // ownership remains in force; no cross-process guarantee is inferred.
        return Ok(None);
    }

    let endpoints = identities(hunks, guards, cwd, fs, sandbox, validated, is_cancelled).await?;
    let mut keys = BTreeMap::new();
    for endpoint in &endpoints {
        check_cancelled(is_cancelled())?;
        *keys.entry(lease_key(&endpoint.identity)).or_insert(false) |= endpoint.mutated;
    }
    let keys = Arc::new(keys);
    let mut deadline = None;
    let mut backoff = CANCELLATION_POLL_INTERVAL;
    let transaction = loop {
        match lock_attempt(Arc::clone(&keys), is_cancelled, deadline).await? {
            LockAttempt::Acquired(transaction) => break transaction,
            LockAttempt::Contended => {
                let end = *deadline.get_or_insert_with(|| Instant::now() + CONTENTION_RETRY_BUDGET);
                let retry_at = (Instant::now() + backoff).min(end);
                // A failed attempt releases every acquired lock before this wait.
                wait_to_retry(is_cancelled, retry_at, end).await?;
                backoff = (backoff * 2).min(CONTENTION_MAX_BACKOFF);
            }
        }
    };

    // Never use pre-admission identities as proof that aliases are still valid.
    // Compare each exact path, not just the set of keys: two paths could swap
    // identities while leaving that set unchanged.
    for endpoint in endpoints {
        check_cancelled(is_cancelled())?;
        let identity = mutation_endpoint_identity(fs, &endpoint.path, sandbox).await?;
        anyhow::ensure!(
            identity == endpoint.identity,
            "patch endpoint aliases changed during admission; no files were changed"
        );
    }
    check_cancelled(is_cancelled())?;
    Ok(Some(transaction))
}

enum LockAttempt {
    Acquired(PatchTransaction),
    Contended,
}

struct AdmissionWorker {
    job: JoinHandle<anyhow::Result<LockAttempt>>,
    stopped: Arc<AtomicBool>,
}

impl Drop for AdmissionWorker {
    fn drop(&mut self) {
        // A queued job can be aborted. An already started blocking syscall
        // cannot, but the job checks this signal before taking any more leases.
        self.stopped.store(true, Ordering::Relaxed);
        self.job.abort();
    }
}

async fn lock_attempt(
    keys: Arc<BTreeMap<String, bool>>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    deadline: Option<Instant>,
) -> anyhow::Result<LockAttempt> {
    check_cancelled(is_cancelled())?;
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(endpoint_busy().into());
    }

    let stopped = Arc::new(AtomicBool::new(false));
    let job = tokio::task::spawn_blocking({
        let stopped = Arc::clone(&stopped);
        move || try_lock_endpoints(&keys, &stopped)
    });
    let mut worker = AdmissionWorker { job, stopped };
    tokio::select! {
        biased;
        // If the worker already finished, do not register a polling timer.
        result = &mut worker.job => {
            check_cancelled(is_cancelled())?;
            let attempt = result.context("patch endpoint admission worker failed")??;
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(endpoint_busy().into());
            }
            Ok(attempt)
        },
        error = wait_until_stopped(is_cancelled, deadline) => Err(error.into()),
    }
}

async fn wait_to_retry(
    is_cancelled: &(dyn Fn() -> bool + Sync),
    retry_at: Instant,
    deadline: Instant,
) -> io::Result<()> {
    loop {
        check_cancelled(is_cancelled())?;
        let now = Instant::now();
        if now >= deadline {
            return Err(endpoint_busy());
        }
        if now >= retry_at {
            return Ok(());
        }
        Timer::at((now + CANCELLATION_POLL_INTERVAL).min(retry_at)).await;
    }
}

async fn wait_until_stopped(
    is_cancelled: &(dyn Fn() -> bool + Sync),
    deadline: Option<Instant>,
) -> io::Error {
    loop {
        if let Err(error) = check_cancelled(is_cancelled()) {
            return error;
        }
        let now = Instant::now();
        let wake = match deadline {
            Some(deadline) if now >= deadline => return endpoint_busy(),
            Some(deadline) => (now + CANCELLATION_POLL_INTERVAL).min(deadline),
            None => now + CANCELLATION_POLL_INTERVAL,
        };
        // The standalone path and library embedders need no Tokio time driver.
        Timer::at(wake).await;
    }
}

fn try_lock_endpoints(
    keys: &BTreeMap<String, bool>,
    stopped: &AtomicBool,
) -> anyhow::Result<LockAttempt> {
    check_cancelled(stopped.load(Ordering::Relaxed))?;
    // Stable across CODEX_HOME/checkouts. The account-private directory is the
    // lease namespace; participants must share it. Do not silently fall back to
    // a second namespace, where two callers could lock different inodes.
    #[cfg(unix)]
    let directory = lease_directory().context(
        "patch admission requires a writable account-private HOME/.codex-patch-transactions-v2 directory; no target files were changed",
    )?;
    #[cfg(not(unix))]
    let directory = lease_directory()?;
    let mut locks = Vec::with_capacity(keys.len());
    for (key, mutated) in keys {
        check_cancelled(stopped.load(Ordering::Relaxed))?;
        let digest = hex::encode(Sha256::digest(key.as_bytes()));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        }
        let file = options.open(directory.join(digest))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let metadata = file.metadata()?;
            // SAFETY: geteuid takes no pointers and has no failure mode.
            let uid = unsafe { libc::geteuid() };
            if !metadata.is_file()
                || metadata.uid() != uid
                || metadata.permissions().mode() & 0o077 != 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe patch lease file",
                )
                .into());
            }
        }
        check_cancelled(stopped.load(Ordering::Relaxed))?;
        // Patches that only guard an endpoint share it; mutation excludes all.
        let locked = if *mutated {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match locked {
            Ok(()) => locks.push(file),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(LockAttempt::Contended),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    check_cancelled(stopped.load(Ordering::Relaxed))?;
    Ok(LockAttempt::Acquired(PatchTransaction { _locks: locks }))
}

fn check_cancelled(cancelled: bool) -> io::Result<()> {
    if cancelled {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Patch application cancelled during endpoint admission",
        ))
    } else {
        Ok(())
    }
}

fn endpoint_busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "apply_patch: an endpoint is busy in another patch process. No files were changed by this attempt; retry after its owner finishes.",
    )
}

fn lease_directory() -> io::Result<std::path::PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        // SAFETY: geteuid takes no pointers and has no failure mode.
        let uid = unsafe { libc::geteuid() };
        let home = std::env::var_os("HOME").ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "HOME is required for private patch leases",
            )
        })?;
        let home = std::fs::canonicalize(std::path::PathBuf::from(home))?;
        let home_metadata = std::fs::metadata(&home)?;
        if !home_metadata.is_dir()
            || home_metadata.uid() != uid
            || home_metadata.permissions().mode() & 0o022 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "patch lease home is not private to this account",
            ));
        }
        // Unlike a predictable name under shared /tmp, another account cannot
        // pre-create this directory and deny all future endpoint admissions.
        let directory = home.join(".codex-patch-transactions-v2");
        let metadata = match std::fs::symlink_metadata(&directory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // An already initialized lease directory can be writable even
                // when HOME itself does not permit creating new directories.
                match std::fs::DirBuilder::new().mode(0o700).create(&directory) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                std::fs::symlink_metadata(&directory)?
            }
            Err(error) => return Err(error),
        };
        if !metadata.is_dir()
            || metadata.file_type().is_symlink()
            || metadata.uid() != uid
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe patch lease directory",
            ));
        }
        return Ok(directory);
    }
    #[cfg(not(unix))]
    {
        let directory = std::env::temp_dir().join("codex-patch-transactions-v1");
        std::fs::create_dir_all(&directory)?;
        Ok(directory)
    }
}
