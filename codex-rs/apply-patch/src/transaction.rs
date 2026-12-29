//! Advisory endpoint ownership for cooperating local patch processes. This does
//! not exclude editors/commands that do not participate.
use std::collections::BTreeMap;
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
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;
use tokio::task::JoinHandle;

use crate::preflight::endpoints::MutationEndpoints;

const CANCELLATION_POLL_INTERVAL: Duration = Duration::from_millis(10);
const CONTENTION_RETRY_BUDGET: Duration = Duration::from_millis(200);
const CONTENTION_MAX_BACKOFF: Duration = Duration::from_millis(40);

pub(crate) struct PatchTransaction {
    // Never unlink lock files: a waiter must not lock a different inode from an
    // existing owner. Closing handles releases ownership, including on crash.
    _locks: Vec<File>,
}

fn lease_key(identity: &PathUri) -> io::Result<String> {
    // Fold native names before URI encoding, as for prospective segments.
    // Folding "%C3%89" cannot map É to é. Keep the existing ASCII URI
    // namespace and conservatively serialize case-sensitive siblings too.
    let native = identity.to_abs_path()?;
    if let Some(path) = native.as_path().to_str() {
        let folded = PathUri::from_host_native_path(crate::preflight::endpoints::windows_name_key(path))?;
        return Ok(folded.as_str().to_ascii_lowercase());
    }
    Ok(identity.as_str().to_ascii_lowercase())
}

pub(crate) async fn acquire(
    approved: &MutationEndpoints,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<PatchTransaction> {
    check_cancelled(is_cancelled())?;

    let mut keys = BTreeMap::new();
    for endpoint in approved.resolved.values() {
        check_cancelled(is_cancelled())?;
        *keys.entry(lease_key(&endpoint.lease)?).or_insert(false) |= endpoint.mutated;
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

    check_cancelled(is_cancelled())?;
    Ok(transaction)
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
    let directory = lease_directory()?;
    let mut locks = Vec::with_capacity(keys.len());
    for (key, mutated) in keys {
        check_cancelled(stopped.load(Ordering::Relaxed))?;
        let digest = hex::encode(Sha256::digest(key.as_bytes()));
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let file = options.open(directory.join(digest))?;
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

const ENDPOINT_BUSY: &str =
    "apply_patch: an endpoint is busy in another patch process. No files were changed by this attempt; retry after its owner finishes.";

fn endpoint_busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        ENDPOINT_BUSY,
    )
}

fn lease_directory() -> io::Result<std::path::PathBuf> {
    let directory = std::env::temp_dir().join("codex-patch-transactions-v1");
    std::fs::create_dir_all(&directory)?;
    Ok(directory)
}
