//! Schedules the compression pass: walk, window, job limit, totals.

mod compress_file;
mod run_marker;
mod stale_temporaries;

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use tracing::debug;
use tracing::info;
use tracing::warn;

use tokio::task::JoinSet;

use crate::ARCHIVED_SESSIONS_SUBDIR;
use crate::SESSIONS_SUBDIR;

use super::metrics;
use super::metrics::FileEvent;
use super::metrics::RunStatus;
use super::path;
use super::worker;
pub(super) use compress_file::CompressionOutcome;
pub(super) use run_marker::CompressionRunMarker;
use compress_file::CompressionMeasurement;
use compress_file::compress_rollout_if_cold_blocking;
use run_marker::RUN_MARKER_STALE_AFTER;
use stale_temporaries::cleanup_stale_temp;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

// Stop scheduling at this deadline, then drain in-flight compression jobs.
const WORKER_MAX_RUNTIME: Duration = Duration::from_secs(5 * 60 * 60);
const MAX_CONCURRENT_COMPRESSION_JOBS: usize = 2;

#[derive(Default)]
struct CompressionStats {
    scanned: usize,
    compressed: usize,
    skipped: usize,
    failed: usize,
}

pub(super) fn spawn(
    handle: &tokio::runtime::Handle,
    codex_home: PathBuf,
    stopped: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    handle.spawn(run_periodically_until(
        codex_home,
        RUN_MARKER_STALE_AFTER,
        stopped,
    ))
}

async fn run_periodically_until(
    codex_home: PathBuf,
    interval: Duration,
    mut stopped: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        if *stopped.borrow() {
            break;
        }
        if let Err(err) = run(codex_home.clone(), &stopped).await {
            warn!(
                "rollout compression worker failed for {}: {err}",
                codex_home.display()
            );
        }
        if *stopped.borrow() {
            break;
        }
        tokio::select! {
            _ = stopped.changed() => break,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

async fn run(
    codex_home: PathBuf,
    stopped: &tokio::sync::watch::Receiver<bool>,
) -> io::Result<()> {
    let marker_home = codex_home.clone();
    let marker = match tokio::task::spawn_blocking(move || {
        CompressionRunMarker::try_claim(marker_home.as_path())
    })
    .await
    .map_err(io::Error::other)?
    {
        Ok(Some(marker)) => marker,
        Ok(None) => {
            metrics::run(RunStatus::SkippedAlreadyRunning);
            debug!(
                "rollout compression worker recently ran or is already running for {}",
                codex_home.display()
            );
            return Ok(());
        }
        Err(err) => {
            metrics::run(RunStatus::Failed(None));
            return Err(err);
        }
    };

    metrics::run(RunStatus::Started);
    let window = SchedulingWindow {
        started_at: Instant::now(),
        stopped,
    };
    let result = async {
        let mut stats = CompressionStats::default();
        for root in [
            codex_home.join(ARCHIVED_SESSIONS_SUBDIR),
            codex_home.join(SESSIONS_SUBDIR),
        ] {
            if !window.is_open() {
                break;
            }
            compress_rollouts_in_root(root.as_path(), &window, &mut stats).await?;
        }
        Ok::<_, io::Error>(stats)
    }
    .await;
    // Keep the marker through reclamation. A skipped compression pass
    // must not start a second process-wide inventory of payload objects.
    let should_reclaim = !*stopped.borrow();
    if should_reclaim
        && let Err(error) = crate::payload_artifact::reclaim_payload_artifacts(&codex_home).await
    {
        warn!(%error, "rollout payload stage reclamation failed");
    }
    let stats = match result {
        Ok(stats) => stats,
        Err(err) => {
            metrics::run(RunStatus::Failed(Some(window.started_at)));
            tokio::task::spawn_blocking(move || drop(marker))
                .await
                .map_err(io::Error::other)?;
            return Err(err);
        }
    };
    info!(
        "rollout compression worker finished: scanned={}, compressed={}, skipped={}, failed={}",
        stats.scanned, stats.compressed, stats.skipped, stats.failed
    );
    if *stopped.borrow() {
        metrics::run(RunStatus::Stopped(window.started_at));
        // An interrupted pass must not impose the completed-pass cooldown.
        tokio::task::spawn_blocking(move || drop(marker))
            .await
            .map_err(io::Error::other)?;
    } else {
        metrics::run(RunStatus::Completed(window.started_at));
        marker.persist();
    }
    Ok(())
}

struct SchedulingWindow<'a> {
    started_at: Instant,
    stopped: &'a tokio::sync::watch::Receiver<bool>,
}

impl SchedulingWindow<'_> {
    fn is_open(&self) -> bool {
        !*self.stopped.borrow() && self.started_at.elapsed() < WORKER_MAX_RUNTIME
    }

    fn admit<T>(&self, schedule: impl FnOnce() -> T) -> Option<T> {
        // Keep the read guard through the synchronous submission: it
        // cannot pass a stop publication by the last owner.
        let stopped = self.stopped.borrow();
        if *stopped || self.started_at.elapsed() >= WORKER_MAX_RUNTIME {
            return None;
        }
        Some(schedule())
    }
}

async fn compress_rollouts_in_root(
    root: &Path,
    window: &SchedulingWindow<'_>,
    stats: &mut CompressionStats,
) -> io::Result<()> {
    if !window.is_open() || !tokio::fs::try_exists(root).await? {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    let mut jobs = JoinSet::new();
    'walk: while let Some(dir) = stack.pop() {
        if !window.is_open() {
            break;
        }
        let mut read_dir = match tokio::fs::read_dir(dir.as_path()).await {
            Ok(read_dir) => read_dir,
            Err(err) => {
                warn!(
                    "failed to read rollout compression directory {}: {err}",
                    dir.display()
                );
                continue;
            }
        };
        loop {
            if !window.is_open() {
                break 'walk;
            }
            let entry = match read_dir.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    drain_compression_jobs(&mut jobs, stats).await;
                    return Err(err);
                }
            };
            if !window.is_open() {
                break 'walk;
            }
            let path = entry.path();
            let file_type = match entry.file_type().await {
                Ok(file_type) => file_type,
                Err(err) => {
                    warn!(
                        "failed to read rollout compression file type {}: {err}",
                        path.display()
                    );
                    continue;
                }
            };
            if file_type.is_dir() {
                // A nested history is owned by a different pool. Do not
                // rename its files while only one home's GC is fenced.
                let name = entry.file_name();
                if !name.eq_ignore_ascii_case(SESSIONS_SUBDIR)
                    && !name.eq_ignore_ascii_case(ARCHIVED_SESSIONS_SUBDIR)
                {
                    stack.push(path);
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            // Metadata may have completed after the scheduling cutoff.
            // Do not start housekeeping then; already owned jobs still drain.
            if !window.is_open() {
                break 'walk;
            }
            cleanup_stale_temp(&entry, window).await;
            if !window.is_open() {
                break 'walk;
            }
            #[cfg(windows)]
            if path
                .extension()
                .is_some_and(|extension| extension == "lock")
            {
                let lock_path = path.clone();
                let Some(task) = window.admit(|| {
                    tokio::task::spawn_blocking(move || {
                        super::cleanup_orphan_rollout_lock(&lock_path)
                    })
                }) else {
                    break 'walk;
                };
                match task.await {
                    Ok(Ok(_)) => {}
                    result => debug!(?result, "orphan rollout lock cleanup skipped"),
                }
            }
            // Only plain rollout files are eligible. Do not probe the
            // plain sibling of a compressed entry we would discard anyway.
            if path::is_compressed_rollout_path(&path)
                || path
                    .file_name()
                    .and_then(OsStr::to_str)
                    .and_then(super::parse_rollout_file_name)
                    .is_none()
            {
                continue;
            }
            stats.scanned = stats.scanned.saturating_add(1);
            metrics::file(FileEvent::Scanned);
            while jobs.len() >= MAX_CONCURRENT_COMPRESSION_JOBS {
                collect_next_compression_job(&mut jobs, stats).await;
            }
            let scheduled = window.admit(|| {
                jobs.spawn_blocking(move || {
                    let started_at = Instant::now();
                    let result = compress_rollout_if_cold_blocking(path.as_path());
                    let duration = started_at.elapsed();
                    (path, duration, result)
                })
            });
            if scheduled.is_none() {
                break 'walk;
            }
        }
    }
    drain_compression_jobs(&mut jobs, stats).await;
    Ok(())
}

type CompressionJobResult = (PathBuf, Duration, io::Result<CompressionMeasurement>);

async fn drain_compression_jobs(
    jobs: &mut JoinSet<CompressionJobResult>,
    stats: &mut CompressionStats,
) {
    while !jobs.is_empty() {
        collect_next_compression_job(jobs, stats).await;
    }
}

async fn collect_next_compression_job(
    jobs: &mut JoinSet<CompressionJobResult>,
    stats: &mut CompressionStats,
) {
    let Some(result) = jobs.join_next().await else {
        return;
    };
    match result {
        Ok((_, duration, Ok(measurement))) => {
            let outcome = measurement.outcome;
            match outcome {
                CompressionOutcome::Compressed => {
                    stats.compressed = stats.compressed.saturating_add(1);
                }
                CompressionOutcome::SkippedNotCold
                | CompressionOutcome::SkippedChanged
                | CompressionOutcome::SkippedAlreadyCompressed
                | CompressionOutcome::SkippedLocked => {
                    stats.skipped = stats.skipped.saturating_add(1);
                }
            }
            metrics::file(FileEvent::Measured(
                outcome,
                duration,
                measurement.source_bytes,
                measurement.compressed_bytes,
            ));
        }
        Ok((path, duration, Err(err))) => {
            stats.failed = stats.failed.saturating_add(1);
            metrics::file(FileEvent::Failed(Some(duration)));
            warn!("failed to compress rollout {}: {err}", path.display());
        }
        Err(err) => {
            stats.failed = stats.failed.saturating_add(1);
            metrics::file(FileEvent::Failed(None));
            warn!("rollout compression task failed: {err}");
        }
    }
}

/// A shared maintenance lifetime. Last-owner release stops new work in any pass;
/// an already accepted file transaction is joined, never aborted.
pub struct RolloutCompressionWorker {
    stop: tokio::sync::watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
    runtime: tokio::runtime::Handle,
}

impl Drop for RolloutCompressionWorker {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            self.runtime.spawn(async move {
                if let Err(error) = task.await {
                    tracing::warn!(target: super::LOG_TARGET, %error, "rollout compression owner failed");
                }
            });
        }
    }
}

/// Register one maintenance worker per live normalized home, without retaining
/// abandoned homes in a strong process-global registry.
pub fn spawn_rollout_compression_worker(
    codex_home: PathBuf,
) -> Option<std::sync::Arc<RolloutCompressionWorker>> {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::OnceLock;
    use std::sync::Weak;
    static WORKERS: OnceLock<
        Mutex<std::collections::HashMap<PathBuf, Weak<RolloutCompressionWorker>>>,
    > = OnceLock::new();
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let home = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&codex_home)
        .map(|path| path.to_path_buf())
        .unwrap_or(codex_home);
    let mut workers = WORKERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    workers.retain(|_, worker| worker.strong_count() > 0);
    if let Some(worker) = workers.get(&home).and_then(Weak::upgrade) {
        return Some(worker);
    }
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = worker::spawn(&runtime, home.clone(), stopped);
    let worker = Arc::new(RolloutCompressionWorker {
        stop,
        task: Some(task),
        runtime,
    });
    workers.insert(home, Arc::downgrade(&worker));
    Some(worker)
}
