//! Coordinate indexed walking and query matching. Snapshots carry walk incompleteness
//! independently of whether the current query has any matches.

use crossbeam_channel::Sender;
use crossbeam_channel::unbounded;
use nucleo::Config;
use nucleo::Nucleo;
use std::collections::HashSet;
use std::num::NonZero;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::RwLock;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;

mod ignore_reader;
mod matcher;
mod ranking;
mod walk_limits;
mod walker;

use matcher::matcher_worker;
pub use walk_limits::FileSearchIncompletenessDetail;
pub use walk_limits::FileSearchIncompletenessReason;
pub use walk_limits::FileSearchWalkLimit;
use walk_limits::WalkDiagnostics;
use walker::walker_worker;

/// A single match result returned from the search.
///
/// * `score` – Relevance score returned by `nucleo`.
/// * `path`  – Path to the matched entry (file or directory), relative to the
///   search directory, or to the parent of an explicit file root.
/// * `match_type` – Whether this match is a file or directory.
/// * `indices` – Character indices into `path` that matched the query. They
///   are unique and sorted in ascending order so that callers can use them
///   directly for highlighting.
///   A matched multi-character grapheme contributes all of its characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatch {
    pub score: u32,
    pub path: PathBuf,
    pub match_type: MatchType,
    pub root: PathBuf,
    pub indices: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchType {
    File,
    Directory,
}

#[derive(Debug)]
pub struct FileSearchResults {
    pub matches: Vec<FileMatch>,
    pub total_match_count: usize,
    pub scanned_file_count: usize,
    /// False if walk limits, cancellation, or omitted paths prevented completion.
    pub walk_complete: bool,
    pub incompleteness_reasons: Vec<FileSearchIncompletenessReason>,
    pub incompleteness_details: Vec<FileSearchIncompletenessDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileSearchSnapshot {
    pub query: String,
    pub generation: usize,
    pub matches: Vec<FileMatch>,
    pub total_match_count: usize,
    pub scanned_file_count: usize,
    /// True only after the walker finishes without omitting paths from the walk.
    pub walk_complete: bool,
    /// Known reasons for omissions once the walk finishes, or for interrupted matching.
    pub incompleteness_reasons: Vec<FileSearchIncompletenessReason>,
    pub incompleteness_details: Vec<FileSearchIncompletenessDetail>,
    /// The current query has evaluated the entire admitted walk snapshot.
    pub match_complete: bool,
    /// Cancellation interrupted this query, rather than stopping an already idle query.
    pub cancelled: bool,
}

#[derive(Debug, Clone)]
pub struct FileSearchOptions {
    pub limit: NonZero<usize>,
    pub threads: NonZero<usize>,
}

pub trait SessionReporter: Send + Sync + 'static {
    /// Called when the debounced top-N changes.
    fn on_update(&self, snapshot: &FileSearchSnapshot);

    /// Called with the latest query when the session becomes idle or is cancelled.
    ///
    /// Rapid query updates may be coalesced, so completion is not reported once
    /// per call to [`FileSearchSession::update_query`].
    fn on_complete(&self, snapshot: &FileSearchSnapshot);
}

pub struct FileSearchSession {
    inner: Arc<SessionInner>,
}

impl FileSearchSession {
    /// Update the query. This should be cheap relative to re-walking.
    /// Queries reuse the session's walk snapshot; create a new session to discover
    /// subsequent filesystem changes.
    pub fn update_query(&self, pattern_text: &str) -> usize {
        self.inner
            .latest_query
            .update(pattern_text, &self.inner.work_tx)
    }
}

impl Drop for FileSearchSession {
    fn drop(&mut self) {
        self.inner.stop.shutdown.store(true, Ordering::Relaxed);
        let _ = self.inner.work_tx.send(WorkSignal::Shutdown);
    }
}

pub fn create_session(
    search_directories: Vec<PathBuf>,
    options: FileSearchOptions,
    reporter: Arc<dyn SessionReporter>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> anyhow::Result<FileSearchSession> {
    let FileSearchOptions { limit, threads } = options;

    if search_directories.is_empty() {
        anyhow::bail!("at least one search directory is required");
    }
    // Keep the first spelling of each lexical root. Nested and symlink roots
    // can have distinct relative paths and ignore contexts.
    let mut seen_roots = HashSet::new();
    let search_directories = search_directories
        .iter()
        .filter(|root| seen_roots.insert(*root))
        .cloned()
        .collect();
    let (work_tx, work_rx) = unbounded();
    let nucleo_notify_queued = Arc::new(AtomicBool::new(false));
    let notify = coalescing_nucleo_notify(work_tx.clone(), Arc::clone(&nucleo_notify_queued));
    let mut nucleo = Nucleo::new(
        Config::DEFAULT.match_paths(),
        notify,
        Some(threads.get()),
        1,
    );
    // Ranker selects the top N from all matches using its own relevance order.
    nucleo.sort_results(false);
    let injector = nucleo.injector();

    let cancelled = cancel_flag.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

    let inner = Arc::new(SessionInner {
        search_directories,
        limit: limit.get(),
        walk_diagnostics: Mutex::default(),
        stop: Arc::new(SearchStop {
            cancelled,
            shutdown: AtomicBool::new(false),
        }),
        reporter,
        work_tx,
        latest_query: LatestQuery::default(),
    });

    let matcher_inner = inner.clone();
    thread::spawn(move || matcher_worker(matcher_inner, work_rx, nucleo_notify_queued, nucleo));

    let walker_inner = inner.clone();
    thread::spawn(move || walker_worker(walker_inner, injector));

    Ok(FileSearchSession { inner })
}

/// The worker threads will periodically check `cancel_flag` to see if they
/// should stop processing files.
pub fn run(
    pattern_text: &str,
    roots: Vec<PathBuf>,
    options: FileSearchOptions,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> anyhow::Result<FileSearchResults> {
    let reporter = Arc::new(RunReporter::default());
    let session = create_session(roots, options, reporter.clone(), cancel_flag)?;

    session.update_query(pattern_text);

    let snapshot = reporter.wait_for_complete();
    Ok(FileSearchResults {
        matches: snapshot.matches,
        total_match_count: snapshot.total_match_count,
        scanned_file_count: snapshot.scanned_file_count,
        walk_complete: snapshot.walk_complete && snapshot.match_complete && !snapshot.cancelled,
        incompleteness_reasons: snapshot.incompleteness_reasons,
        incompleteness_details: snapshot.incompleteness_details,
    })
}

/// Dropping a session stops its workers without changing the caller's cancellation flag.
struct SearchStop {
    cancelled: Arc<AtomicBool>,
    shutdown: AtomicBool,
}

impl SearchStop {
    fn requested(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed) || self.shutdown.load(Ordering::Relaxed)
    }
}

struct SessionInner {
    search_directories: Vec<PathBuf>,
    limit: usize,
    walk_diagnostics: Mutex<WalkDiagnostics>,
    stop: Arc<SearchStop>,
    reporter: Arc<dyn SessionReporter>,
    work_tx: Sender<WorkSignal>,
    latest_query: LatestQuery,
}

impl SessionInner {
    fn diagnostics(&self) -> std::sync::MutexGuard<'_, WalkDiagnostics> {
        self.walk_diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct IndexedPath {
    full_path: Arc<str>,
    root_idx: usize,
    relative_start: usize,
    explicit_file: bool,
    match_type: MatchType,
}

enum WorkSignal {
    QueryUpdated,
    NucleoNotify,
    WalkComplete,
    Shutdown,
}

#[derive(Default)]
struct LatestQuery {
    value: Mutex<QuerySubmission>,
    notification_queued: AtomicBool,
}

#[derive(Clone, Default)]
struct QuerySubmission {
    text: String,
    generation: usize,
}

impl LatestQuery {
    fn update(&self, query: &str, work_tx: &Sender<WorkSignal>) -> usize {
        let generation = if let Ok(mut latest) = self.value.lock() {
            if latest.text != query {
                latest.text.clear();
                latest.text.push_str(query);
            }
            latest.generation = latest.generation.wrapping_add(1);
            latest.generation
        } else {
            return 0;
        };
        if self
            .notification_queued
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return generation;
        }
        if work_tx.send(WorkSignal::QueryUpdated).is_err() {
            self.notification_queued.store(false, Ordering::Release);
        }
        generation
    }

    fn read_for_worker(&self) -> QuerySubmission {
        self.notification_queued.store(false, Ordering::Release);
        self.current()
    }

    fn is_current(&self, generation: usize) -> bool {
        self.value
            .lock()
            .is_ok_and(|latest| latest.generation == generation)
    }

    fn current(&self) -> QuerySubmission {
        self.value
            .lock()
            .map(|latest| latest.clone())
            .unwrap_or_default()
    }
}

fn coalescing_nucleo_notify(
    work_tx: Sender<WorkSignal>,
    notify_queued: Arc<AtomicBool>,
) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        if notify_queued
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if work_tx.send(WorkSignal::NucleoNotify).is_err() {
            notify_queued.store(false, Ordering::Release);
        }
    })
}

#[derive(Default)]
struct RunReporter {
    snapshot: RwLock<FileSearchSnapshot>,
    completed: (Condvar, Mutex<bool>),
}

impl SessionReporter for RunReporter {
    fn on_update(&self, snapshot: &FileSearchSnapshot) {
        #[allow(clippy::unwrap_used)]
        let mut guard = self.snapshot.write().unwrap();
        *guard = snapshot.clone();
    }

    fn on_complete(&self, _snapshot: &FileSearchSnapshot) {
        let (cv, mutex) = &self.completed;
        #[allow(clippy::unwrap_used)]
        let mut completed = mutex.lock().unwrap();
        *completed = true;
        cv.notify_all();
    }
}

impl RunReporter {
    fn wait_for_complete(&self) -> FileSearchSnapshot {
        let (cv, mutex) = &self.completed;
        #[allow(clippy::unwrap_used)]
        let mut completed = mutex.lock().unwrap();
        while !*completed {
            #[allow(clippy::unwrap_used)]
            {
                completed = cv.wait(completed).unwrap();
            }
        }
        #[allow(clippy::unwrap_used)]
        self.snapshot.read().unwrap().clone()
    }
}
