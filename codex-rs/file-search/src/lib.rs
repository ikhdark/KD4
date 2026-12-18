use crossbeam_channel::Sender;
use crossbeam_channel::unbounded;
use nucleo::Config;
use nucleo::Nucleo;
use serde::Serialize;
use std::collections::HashSet;
use std::fmt;
use std::num::NonZero;
use std::path::Path;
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
mod walker;

use matcher::matcher_worker;
use walker::build_override_matcher;
use walker::walker_worker;

const FILE_SEARCH_MAX_WALK_DEPTH: usize = 64;
const FILE_SEARCH_MAX_WALK_DIRECTORIES: usize = 10_000;
const FILE_SEARCH_MAX_WALK_ENTRIES: usize = 50_000;
// Leave room for filtered entries without reducing the existing admission limit.
const FILE_SEARCH_MAX_RAW_WALK_ENTRIES: usize = 2 * FILE_SEARCH_MAX_WALK_ENTRIES;
const DIAGNOSTIC_TEXT_LIMIT: usize = 512;

#[derive(Clone, Copy)]
struct FileSearchWalkLimits {
    max_depth: usize,
    max_directories: usize,
    max_entries: usize,
    max_raw_entries: usize,
}

const FILE_SEARCH_WALK_LIMITS: FileSearchWalkLimits = FileSearchWalkLimits {
    max_depth: FILE_SEARCH_MAX_WALK_DEPTH,
    max_directories: FILE_SEARCH_MAX_WALK_DIRECTORIES,
    max_entries: FILE_SEARCH_MAX_WALK_ENTRIES,
    max_raw_entries: FILE_SEARCH_MAX_RAW_WALK_ENTRIES,
};

/// A single match result returned from the search.
///
/// * `score` – Relevance score returned by `nucleo`.
/// * `path`  – Path to the matched entry (file or directory), relative to the
///   search directory, or to the parent of an explicit file root.
/// * `match_type` – Whether this match is a file or directory.
/// * `indices` – Optional list of character indices into `path` that matched
///   the query. These are only filled when the caller of [`run`] sets
///   `options.compute_indices` to `true`. They are unique and sorted in
///   ascending order so that callers can use them directly for highlighting.
///   A matched multi-character grapheme contributes all of its characters.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileMatch {
    pub score: u32,
    pub path: PathBuf,
    pub match_type: MatchType,
    pub root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub indices: Option<Vec<u32>>, // Sorted & deduplicated when present
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MatchType {
    File,
    Directory,
}

impl FileMatch {
    pub fn full_path(&self) -> PathBuf {
        self.root.join(&self.path)
    }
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

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileSearchIncompletenessReason {
    WalkLimit,
    TraversalError,
    IgnoreFileError,
    UnsupportedPath,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileSearchWalkLimit {
    Depth,
    Directories,
    Entries,
    RawEntries,
}

/// A count and one bounded representative diagnostic per reason or specific walk limit.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileSearchIncompletenessDetail {
    pub reason: FileSearchIncompletenessReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walk_limit: Option<FileSearchWalkLimit>,
    pub occurrences: usize,
    /// A display path, which may be lossy or truncated and is not intended for reopening.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub message: String,
}

#[derive(Clone, Default)]
struct WalkDiagnostics {
    reasons: Vec<FileSearchIncompletenessReason>,
    details: Vec<FileSearchIncompletenessDetail>,
}

impl WalkDiagnostics {
    fn record(
        &mut self,
        reason: FileSearchIncompletenessReason,
        walk_limit: Option<FileSearchWalkLimit>,
        path: Option<&Path>,
        message: impl fmt::Display,
    ) {
        if let Some(detail) = self
            .details
            .iter_mut()
            .find(|detail| detail.reason == reason && detail.walk_limit == walk_limit)
        {
            detail.occurrences = detail.occurrences.saturating_add(1);
            return;
        }
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
        self.details.push(FileSearchIncompletenessDetail {
            reason,
            walk_limit,
            occurrences: 1,
            path: path.map(|path| bounded_diagnostic_text(path.display())),
            message: bounded_diagnostic_text(message),
        });
    }

    fn record_limit(&mut self, kind: FileSearchWalkLimit, limit: usize, path: &Path) {
        let resource = match kind {
            FileSearchWalkLimit::Depth => "walk depth",
            FileSearchWalkLimit::Directories => "traversed directories",
            FileSearchWalkLimit::Entries => "admission-budget entries (including traversal errors)",
            FileSearchWalkLimit::RawEntries => "raw walk entries (including skipped entries)",
        };
        self.record(
            FileSearchIncompletenessReason::WalkLimit,
            Some(kind),
            Some(path),
            format_args!("{resource} exceeded the configured limit of {limit}"),
        );
    }

    fn record_cancelled(&mut self) {
        if self.reasons.contains(&FileSearchIncompletenessReason::Cancelled) {
            return;
        }
        self.record(
            FileSearchIncompletenessReason::Cancelled,
            None,
            None,
            "search cancelled before completion",
        );
    }
}

fn bounded_diagnostic_text(value: impl fmt::Display) -> String {
    struct BoundedText(String);
    impl fmt::Write for BoundedText {
        fn write_str(&mut self, chunk: &str) -> fmt::Result {
            let remaining = DIAGNOSTIC_TEXT_LIMIT.saturating_sub(self.0.len());
            if chunk.len() <= remaining {
                self.0.push_str(chunk);
                return Ok(());
            }
            let mut boundary = remaining;
            while !chunk.is_char_boundary(boundary) {
                boundary -= 1;
            }
            self.0.push_str(&chunk[..boundary]);
            Err(fmt::Error)
        }
    }

    let mut output = BoundedText(String::new());
    let _ = fmt::write(&mut output, format_args!("{value}"));
    output.0
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
pub struct FileSearchSnapshot {
    pub query: String,
    #[serde(skip)]
    pub generation: usize,
    pub matches: Vec<FileMatch>,
    pub total_match_count: usize,
    pub scanned_file_count: usize,
    /// True only after the walker finishes without omitting paths from the walk.
    pub walk_complete: bool,
    /// Known reasons for omissions once the walk finishes, or for interrupted matching.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incompleteness_reasons: Vec<FileSearchIncompletenessReason>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub incompleteness_details: Vec<FileSearchIncompletenessDetail>,
    /// The current query has evaluated the entire admitted walk snapshot.
    pub match_complete: bool,
    /// Cancellation interrupted this query, rather than stopping an already idle query.
    pub cancelled: bool,
}

#[derive(Debug, Clone)]
pub struct FileSearchOptions {
    pub limit: NonZero<usize>,
    pub exclude: Vec<String>,
    pub threads: NonZero<usize>,
    pub compute_indices: bool,
    /// Toggle git ignore-file processing in the walker.
    ///
    /// When enabled, `.gitignore` files are scoped by
    /// `WalkBuilder::require_git(true)`, so they are honored only when the
    /// traversed path is inside a git repository. When disabled, the walker
    /// turns off `.gitignore` and git-global/exclude rules. Local and ancestor
    /// `.ignore` and `.rgignore` rules remain active in either mode.
    pub respect_gitignore: bool,
}

impl Default for FileSearchOptions {
    fn default() -> Self {
        Self {
            #[expect(clippy::unwrap_used)]
            limit: NonZero::new(20).unwrap(),
            exclude: Vec::new(),
            #[expect(clippy::unwrap_used)]
            threads: NonZero::new(2).unwrap(),
            compute_indices: false,
            respect_gitignore: true,
        }
    }
}

pub trait SessionReporter: Send + Sync + 'static {
    /// Called when the debounced top-N changes.
    fn on_update(&self, snapshot: &FileSearchSnapshot);

    /// Called with the latest query when the session becomes idle or is cancelled.
    ///
    /// Rapid query updates may be coalesced, so completion is not reported once
    /// per call to [`FileSearchSession::update_query`].
    fn on_complete(&self, query: &str);

    /// Terminal data is published before completion, including interrupted searches.
    fn on_complete_snapshot(&self, snapshot: &FileSearchSnapshot) {
        self.on_complete(&snapshot.query);
    }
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
        self.inner.shutdown.store(true, Ordering::Relaxed);
        let _ = self.inner.work_tx.send(WorkSignal::Shutdown);
    }
}

pub fn create_session(
    search_directories: Vec<PathBuf>,
    options: FileSearchOptions,
    reporter: Arc<dyn SessionReporter>,
    cancel_flag: Option<Arc<AtomicBool>>,
) -> anyhow::Result<FileSearchSession> {
    create_session_with_walk_limits(
        search_directories,
        options,
        reporter,
        cancel_flag,
        FILE_SEARCH_WALK_LIMITS,
    )
}

fn create_session_with_walk_limits(
    search_directories: Vec<PathBuf>,
    options: FileSearchOptions,
    reporter: Arc<dyn SessionReporter>,
    cancel_flag: Option<Arc<AtomicBool>>,
    walk_limits: FileSearchWalkLimits,
) -> anyhow::Result<FileSearchSession> {
    let FileSearchOptions {
        limit,
        exclude,
        threads,
        compute_indices,
        respect_gitignore,
    } = options;

    if search_directories.is_empty() {
        anyhow::bail!("at least one search directory is required");
    }
    // Keep the first spelling of each lexical root. Nested and symlink roots
    // can have distinct relative paths and ignore contexts.
    let mut seen_roots = HashSet::new();
    let mut walk_roots = Vec::new();
    for root in &search_directories {
        if seen_roots.insert(root) {
            walk_roots.push((root.clone(), build_override_matcher(root, &exclude)?));
        }
    }
    let search_directories = walk_roots.iter().map(|(root, _)| root.clone()).collect();
    let (work_tx, work_rx) = unbounded();
    let nucleo_notify_queued = Arc::new(AtomicBool::new(false));
    let notify = coalescing_nucleo_notify(work_tx.clone(), Arc::clone(&nucleo_notify_queued));
    let nucleo = Nucleo::new(
        Config::DEFAULT.match_paths(),
        notify,
        Some(threads.get()),
        1,
    );
    let injector = nucleo.injector();

    let cancelled = cancel_flag.unwrap_or_else(|| Arc::new(AtomicBool::new(false)));

    let inner = Arc::new(SessionInner {
        search_directories,
        limit: limit.get(),
        compute_indices,
        respect_gitignore,
        walk_limits,
        walk_diagnostics: Mutex::default(),
        cancelled,
        shutdown: Arc::new(AtomicBool::new(false)),
        reporter,
        work_tx,
        latest_query: LatestQuery::default(),
    });

    let matcher_inner = inner.clone();
    thread::spawn(move || matcher_worker(matcher_inner, work_rx, nucleo_notify_queued, nucleo));

    let walker_inner = inner.clone();
    thread::spawn(move || walker_worker(walker_inner, walk_roots, injector));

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


/// Returns a comparator closure suitable for `slice.sort_by(...)` that orders
/// items by descending score and then ascending path using the provided accessors.
pub fn cmp_by_score_desc_then_path_asc<T, FScore, FPath>(
    score_of: FScore,
    path_of: FPath,
) -> impl FnMut(&T, &T) -> std::cmp::Ordering
where
    FScore: Fn(&T) -> u32,
    FPath: Fn(&T) -> &str,
{
    use std::cmp::Ordering;
    move |a, b| match score_of(b).cmp(&score_of(a)) {
        Ordering::Equal => path_of(a).cmp(path_of(b)),
        other => other,
    }
}

struct SessionInner {
    search_directories: Vec<PathBuf>,
    limit: usize,
    compute_indices: bool,
    respect_gitignore: bool,
    walk_limits: FileSearchWalkLimits,
    walk_diagnostics: Mutex<WalkDiagnostics>,
    cancelled: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    reporter: Arc<dyn SessionReporter>,
    work_tx: Sender<WorkSignal>,
    latest_query: LatestQuery,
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

    fn on_complete(&self, _query: &str) {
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
