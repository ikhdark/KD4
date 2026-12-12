use crossbeam_channel::Receiver;
use crossbeam_channel::Sender;
use crossbeam_channel::after;
use crossbeam_channel::never;
use crossbeam_channel::select;
use crossbeam_channel::unbounded;
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use nucleo::Config;
use nucleo::Injector;
use nucleo::Matcher;
use nucleo::Nucleo;
use nucleo::Utf32String;
use nucleo::pattern::Atom;
use nucleo::pattern::AtomKind;
use nucleo::pattern::CaseMatching;
use nucleo::pattern::Normalization;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::num::NonZero;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::RwLock;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use unicode_segmentation::UnicodeSegmentation;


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
///   search directory.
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

fn build_override_matcher(
    search_directory: &Path,
    exclude: &[String],
) -> anyhow::Result<Option<ignore::overrides::Override>> {
    if exclude.is_empty() {
        return Ok(None);
    }
    let mut override_builder = OverrideBuilder::new(search_directory);
    for exclude in exclude {
        let exclude_pattern = format!("!{exclude}");
        override_builder.add(&exclude_pattern)?;
    }
    let matcher = override_builder.build()?;
    Ok(Some(matcher))
}

const MAX_IGNORE_FILE_BYTES: usize = 512 * 1024;
const MAX_IGNORE_SESSION_BYTES: usize = 8 * 1024 * 1024;
const MAX_IGNORE_SESSION_LINES: usize = 100_000;

struct SearchIgnoreReader {
    inner: Arc<SessionInner>,
    usage: Mutex<(usize, usize)>,
}

impl fmt::Debug for SearchIgnoreReader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("SearchIgnoreReader").finish_non_exhaustive()
    }
}

impl SearchIgnoreReader {
    fn read_bounded(&self, path: &Path) -> io::Result<Vec<u8>> {
        ignore::gitignore::IgnoreFileReader::check(self)?;
        let (mut file, metadata) = codex_file_system::open_regular_file_for_read(path)?;
        let mut usage = self.usage.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let max_bytes = MAX_IGNORE_FILE_BYTES.min(MAX_IGNORE_SESSION_BYTES.saturating_sub(usage.0));
        let budget_error = || io::Error::other("ignore file byte or rule budget exceeded");
        if metadata.len() > max_bytes as u64 {
            return Err(budget_error());
        }
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 8 * 1024];
        loop {
            ignore::gitignore::IgnoreFileReader::check(self)?;
            let len = buffer.len().min(max_bytes - bytes.len() + 1);
            let read = file.read(&mut buffer[..len])?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            usage.0 += read;
            usage.1 += chunk.iter().filter(|byte| **byte == b'\n').count();
            if bytes.len() + read > max_bytes || usage.1 > MAX_IGNORE_SESSION_LINES {
                return Err(budget_error());
            }
            bytes.extend_from_slice(chunk);
        }
        if bytes.last().is_some_and(|byte| *byte != b'\n') {
            usage.1 += 1;
            if usage.1 > MAX_IGNORE_SESSION_LINES {
                return Err(budget_error());
            }
        }
        Ok(bytes)
    }
}

impl ignore::gitignore::IgnoreFileReader for SearchIgnoreReader {
    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        // The matcher returns reader failures to the walk owner with path
        // context. Record each failure there, never once here and once there.
        self.read_bounded(path)
    }

    fn check(&self) -> io::Result<()> {
        if self.inner.cancelled.load(Ordering::Relaxed) || self.inner.shutdown.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "ignore loading was cancelled"));
        }
        Ok(())
    }
}

fn walker_worker(
    inner: Arc<SessionInner>,
    walk_roots: Vec<(PathBuf, Option<ignore::overrides::Override>)>,
    injector: Injector<IndexedPath>,
) {
    let stopped =
        || inner.cancelled.load(Ordering::Relaxed) || inner.shutdown.load(Ordering::Relaxed);
    let explicit_roots = inner
        .search_directories
        .iter()
        .map(PathBuf::as_path)
        .collect::<HashSet<_>>();
    let canonical_roots = inner
        .search_directories
        .iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .collect::<HashSet<_>>();
    use FileSearchIncompletenessReason as Reason;
    use FileSearchWalkLimit as Limit;

    let entries_seen = AtomicUsize::new(0);
    let raw_entries_seen = AtomicUsize::new(0);
    let directories_seen = AtomicUsize::new(0);
    let limits = inner.walk_limits;
    let diagnostics = || {
        inner
            .walk_diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };

    let ignore_reader = Arc::new(SearchIgnoreReader {
        inner: Arc::clone(&inner),
        usage: Mutex::new((0, 0)),
    });

    'roots: for (root_idx, (root, overrides)) in walk_roots.into_iter().enumerate() {
        if stopped() {
            break;
        }
        let mut builder = WalkBuilder::new(&root);
        builder
            .hidden(false)
            .follow_links(true)
            .require_git(true)
            .ignore_file_reader(ignore_reader.clone())
            .add_custom_ignore_filename(".rgignore");
        if !inner.respect_gitignore {
            builder
                .git_ignore(false)
                .git_global(false)
                .git_exclude(false);
        }
        if let Some(overrides) = overrides {
            builder.overrides(overrides);
        }
        // Reuse ignore's hierarchy/override parser, but own the raw advance:
        // ignore::Walk::next may otherwise consume an entire ignored directory
        // without returning to our cancellation observation.
        let mut ignore = builder.build_matchers().remove(0);
        // The incremental matcher skips an empty relative path. Initialize
        // its root/ancestor ignore state even when the root has no children.
        // This synthetic name is matched only; no source path is opened.
        if let (_, Some(error)) = ignore.matched_with_errors(".codex-ignore-initialization", true) {
            if stopped() {
                break 'roots;
            }
            let fatal = error.is_ignore_reader_failure();
            diagnostics().record(Reason::IgnoreFileError, None, Some(&root), error);
            if fatal {
                continue 'roots;
            }
        }
        let depth_probe = limits.max_depth.saturating_add(1);
        let mut walk = walkdir::WalkDir::new(&root)
            .follow_links(true)
            .max_depth(depth_probe)
            // WalkDir may open the directory at the depth probe before yielding
            // it. Allow one handle per level, including the root and the probe,
            // so reaching the cap never drains unvisited siblings into memory.
            .max_open(depth_probe.saturating_add(1))
            .into_iter();
        loop {
            if stopped() {
                break 'roots;
            }
            let Some(entry) = walk.next() else {
                break;
            };
            if stopped() {
                break 'roots;
            }
            // Charge raw work before filters can discard an entry. Looking one
            // past the allowance distinguishes a cutoff from exact exhaustion.
            if !reserve_walk_slot(&raw_entries_seen, limits.max_raw_entries) {
                let path = match &entry {
                    Ok(entry) => entry.path(),
                    Err(error) => error.path().unwrap_or(&root),
                };
                diagnostics().record_limit(Limit::RawEntries, limits.max_raw_entries, path);
                break 'roots;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    let path = error.path().unwrap_or(&root);
                    let depth = error.depth();
                    match error.io_error() {
                        Some(source) => diagnostics().record(
                            Reason::TraversalError,
                            None,
                            Some(path),
                            format_args!("depth {depth}, {:?}: {source}", source.kind()),
                        ),
                        None => diagnostics().record(
                            Reason::TraversalError,
                            None,
                            Some(path),
                            format_args!("depth {depth}: {error}"),
                        ),
                    }
                    if !reserve_walk_slot(&entries_seen, limits.max_entries) {
                        diagnostics().record_limit(Limit::Entries, limits.max_entries, path);
                        break 'roots;
                    }
                    continue;
                }
            };
            let is_dir = entry.file_type().is_dir();
            let depth = entry.depth();
            if depth > 0
                && (is_vcs_metadata(entry.file_name()) || explicit_roots.contains(entry.path()))
            {
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            }
            if entry.path_is_symlink() {
                // Resolve containment only: in-root aliases remain distinct
                // lexical results and use their own path-based ignore rules.
                let target_within_roots = match fs::canonicalize(entry.path()) {
                    Ok(target) => target.ancestors().any(|ancestor| canonical_roots.contains(ancestor)),
                    Err(error) => {
                        diagnostics().record(
                            Reason::TraversalError,
                            None,
                            Some(entry.path()),
                            format_args!("could not resolve symlink: {error}"),
                        );
                        false
                    }
                };
                if !target_within_roots {
                    if is_dir {
                        walk.skip_current_dir();
                    }
                    continue;
                }
            }
            let Ok(relative) = entry.path().strip_prefix(&root) else {
                diagnostics().record(
                    Reason::TraversalError,
                    None,
                    Some(entry.path()),
                    "walk entry is outside its search root",
                );
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            };
            let (matched, error) = ignore.matched_with_errors(relative, is_dir);
            if let Some(error) = error {
                if stopped() {
                    break 'roots;
                }
                let fatal = error.is_ignore_reader_failure();
                diagnostics().record(Reason::IgnoreFileError, None, Some(entry.path()), error);
                if fatal {
                    continue 'roots;
                }
            }
            if matched.is_ignore() {
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            }
            if depth > limits.max_depth.saturating_add(usize::from(!is_dir)) {
                diagnostics().record_limit(Limit::Depth, limits.max_depth, entry.path());
                if is_dir {
                    walk.skip_current_dir();
                }
                continue;
            }
            if depth > 0 && !reserve_walk_slot(&entries_seen, limits.max_entries) {
                diagnostics().record_limit(Limit::Entries, limits.max_entries, entry.path());
                break 'roots;
            }
            if is_dir && !reserve_walk_slot(&directories_seen, limits.max_directories) {
                diagnostics().record_limit(Limit::Directories, limits.max_directories, entry.path());
                break 'roots;
            }
            let Some(full_path) = entry.path().to_str() else {
                diagnostics().record(
                    Reason::UnsupportedPath,
                    None,
                    Some(entry.path()),
                    "path cannot be represented as UTF-8",
                );
                continue;
            };
            // The relative slice and the ignore policy came from this walk's
            // root. Do not reassign the result to another explicit root.
            let Some(relative_path) = relative.to_str() else {
                diagnostics().record(
                    Reason::UnsupportedPath,
                    None,
                    Some(entry.path()),
                    "relative path cannot be represented as UTF-8",
                );
                continue;
            };
            injector.push(
                IndexedPath {
                    full_path: Arc::from(full_path),
                    root_idx,
                    relative_start: full_path.len() - relative_path.len(),
                    match_type: if is_dir {
                        MatchType::Directory
                    } else {
                        MatchType::File
                    },
                },
                |_, cols| cols[0] = Utf32String::from(&*match_text(relative_path)),
            );
        }
    }
    if stopped() {
        diagnostics().record_cancelled();
    }
    let _ = inner.work_tx.send(WorkSignal::WalkComplete);
}

/// Maps sorted nucleo match positions to the character positions documented
/// on [`FileMatch::indices`].
///
/// nucleo indexes non-ASCII haystacks by extended grapheme cluster, so each
/// matched cluster expands to every character it contains.
fn grapheme_indices_to_char_indices(haystack: &str, grapheme_indices: &[u32]) -> Vec<u32> {
    let mut char_indices = Vec::with_capacity(grapheme_indices.len());
    let mut remaining = grapheme_indices.iter().copied().peekable();
    let mut char_start = 0u32;
    for (grapheme_index, grapheme) in (0u32..).zip(haystack.graphemes(/*is_extended*/ true)) {
        let Some(&next) = remaining.peek() else {
            break;
        };
        let char_count = grapheme.chars().count() as u32;
        if next == grapheme_index {
            remaining.next();
            char_indices.extend(char_start..char_start + char_count);
        }
        char_start += char_count;
    }
    char_indices
}

/// Text the matcher indexes for a relative path. Windows paths are indexed
/// with `/` separators so that queries typed with either separator match; the
/// one-for-one replacement keeps match indices valid for the native path.
fn match_text(relative_path: &str) -> Cow<'_, str> {
    if cfg!(windows) && relative_path.contains('\\') {
        Cow::Owned(relative_path.replace('\\', "/"))
    } else {
        Cow::Borrowed(relative_path)
    }
}

/// Rewrites Windows path separators to the slash used by the index.
/// Keep backslashes only where the nucleo atom grammar treats them as escapes.
fn match_query(query: &str) -> Cow<'_, str> {
    if !cfg!(windows) || !query.contains('\\') {
        return Cow::Borrowed(query);
    }
    let mut normalized = String::with_capacity(query.len());
    let mut chars = query.chars().peekable();
    let mut at_start = true;
    let mut after_negation = false;
    while let Some(c) = chars.next() {
        if c == '\\' {
            if chars.peek() == Some(&' ') {
                normalized.push_str("\\ ");
                chars.next();
            } else {
                let is_escape = match chars.peek() {
                    Some('!') => at_start,
                    Some('^' | '\'') => at_start || after_negation,
                    Some('$') => chars.clone().nth(1).is_none_or(char::is_whitespace),
                    _ => false,
                };
                normalized.push(if is_escape { '\\' } else { '/' });
            }
            at_start = false;
            after_negation = false;
        } else {
            normalized.push(c);
            after_negation = at_start && c == '!';
            at_start = c.is_whitespace();
        }
    }
    Cow::Owned(normalized)
}

/// Version-control metadata is never a useful result, and a `.git` directory
/// alone can hold more entries than the walk budget, starving the worktree.
const VCS_METADATA_NAMES: [&str; 4] = [".git", ".hg", ".jj", ".svn"];

fn is_vcs_metadata(name: &OsStr) -> bool {
    VCS_METADATA_NAMES
        .iter()
        .any(|metadata_name| name.eq_ignore_ascii_case(metadata_name))
}

fn reserve_walk_slot(counter: &AtomicUsize, limit: usize) -> bool {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
            (count < limit).then(|| count.saturating_add(1))
        })
        .is_ok()
}

/// Plain ASCII path growth cannot reinterpret operators or change normalization.
/// Other edits rematch the retained index, never the filesystem.
fn can_filter_previous_candidates(previous: &str, next: &str) -> bool {
    !previous.is_empty()
        && next.starts_with(previous)
        && next
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_./-".contains(&byte))
}

fn literal_query(query: &str) -> Option<String> {
    let pattern =
        nucleo::pattern::Pattern::parse(query, CaseMatching::Respect, Normalization::Never);
    let [atom] = pattern.atoms.as_slice() else {
        return None;
    };
    if atom.negative || atom.kind != AtomKind::Fuzzy {
        return None;
    }
    // Nucleo's grapheme approximation is matching text, not native spelling.
    // Keep unescaped Unicode verbatim for the byte-exact relevance tiers.
    if !query.contains('\\') && !query.chars().any(char::is_whitespace) {
        Some(query.to_owned())
    } else if query.is_ascii() {
        Some(atom.needle_text().chars().collect())
    } else {
        None
    }
}

fn literal_rank(
    item: &nucleo::Item<'_, IndexedPath>,
    literal: Option<&str>,
    exact: Option<&Atom>,
    matcher: &mut Matcher,
) -> u8 {
    let Some(literal) = literal else {
        return 3;
    };
    let relative = &item.data.full_path[item.data.relative_start..];
    let same_path = relative
        .chars()
        .map(|c| if cfg!(windows) && c == '\\' { '/' } else { c })
        .eq(literal.chars());
    if same_path {
        return 0;
    }
    let basename = Path::new(relative)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or(relative);
    if basename == literal {
        return 1;
    }
    let column = item.matcher_columns[0].slice(..);
    let start = column
        .chars()
        .enumerate()
        .filter_map(|(index, c)| (c == '/').then_some(index + 1))
        .last()
        .unwrap_or(0);
    if exact.is_some_and(|atom| atom.score(column.slice(start..), matcher).is_some()) {
        2
    } else {
        3
    }
}

fn matcher_worker(
    inner: Arc<SessionInner>,
    work_rx: Receiver<WorkSignal>,
    nucleo_notify_queued: Arc<AtomicBool>,
    mut nucleo: Nucleo<IndexedPath>,
) -> anyhow::Result<()> {
    const TICK_TIMEOUT_MS: u64 = 10;
    // Every publication ranks the whole matched set. While the walk or the
    // matcher is still running, a repeat publication of the same query
    // generation waits for a multiple of what the previous one cost. The first
    // publication of a generation and the terminal one are never deferred.
    const RANK_COOLDOWN_FACTOR: u32 = 4;
    const MAX_RANK_COOLDOWN: Duration = Duration::from_millis(200);
    let mut last_rank: Option<(Instant, Duration)> = None;
    let config = Config::DEFAULT.match_paths();
    let mut indices_matcher = inner.compute_indices.then(|| Matcher::new(config.clone()));
    let mut rank_matcher = Matcher::new(config);
    let cancel_requested = || inner.cancelled.load(Ordering::Relaxed);
    let shutdown_requested = || inner.shutdown.load(Ordering::Relaxed);

    let mut last_query: Option<QuerySubmission> = None;
    let mut literal = None;
    let mut exact = None;
    // This session only appends immutable indexed paths. Scores change as
    // matching advances, but a path's relevance tier changes only with query.
    let mut literal_tiers = HashMap::new();
    let mut last_snapshot = FileSearchSnapshot::default();
    let mut completed_generation = None;
    let mut metadata_changed = false;
    let mut next_notify = never();
    let mut will_notify = false;
    let mut walk_finished = false;
    let mut walk_diagnostics = WalkDiagnostics::default();

    loop {
        if cancel_requested() || shutdown_requested() {
            break;
        }
        select! {
            recv(work_rx) -> signal => {
                let Ok(signal) = signal else {
                    break;
                };
                match signal {
                    WorkSignal::QueryUpdated => {
                        let query = inner.latest_query.read_for_worker();
                        if let Some(last) = &last_query
                            && last.generation == query.generation
                        {
                            continue;
                        }
                        if last_query.as_ref().is_none_or(|last| last.text != query.text) {
                            let pattern_text = match_query(&query.text);
                            let append = last_query
                                .as_ref()
                                .is_some_and(|last| can_filter_previous_candidates(&match_query(&last.text), &pattern_text));
                            nucleo.pattern.reparse(
                                0,
                                &pattern_text,
                                CaseMatching::Ignore,
                                Normalization::Smart,
                                append,
                            );
                            literal = literal_query(&pattern_text);
                            exact = literal.as_deref().map(|literal| Atom::new(literal, CaseMatching::Ignore, Normalization::Smart, AtomKind::Exact, false));
                            literal_tiers.clear();
                            last_snapshot = FileSearchSnapshot::default();
                            metadata_changed = true;
                        }
                        // Identical text can reuse match state, but a new
                        // generation still needs publication and completion.
                        last_query = Some(query);
                        will_notify = true;
                        next_notify = after(Duration::from_millis(0));
                    }
                    WorkSignal::NucleoNotify => {
                        nucleo_notify_queued.store(false, Ordering::Release);
                        // After the walk, a matcher notification may be the
                        // one that settles the search, so it replaces a
                        // deferred tick instead of waiting behind it.
                        if !will_notify || walk_finished {
                            will_notify = true;
                            next_notify = after(Duration::from_millis(TICK_TIMEOUT_MS));
                        }
                    }
                    WorkSignal::WalkComplete => {
                        walk_finished = true;
                        walk_diagnostics = inner.walk_diagnostics.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                        metadata_changed = true;
                        // Replace any pending tick: the terminal publication
                        // must not wait behind a deferred intermediate one.
                        will_notify = true;
                        next_notify = after(Duration::from_millis(0));
                    }
                    WorkSignal::Shutdown => {
                        break;
                    }
                }
            }
            recv(next_notify) -> _ => {
                will_notify = false;
                let status = nucleo.tick(TICK_TIMEOUT_MS);
                // A running match can still expose the previous query's snapshot.
                // Compare the parsed pattern while allowing updates during the walk.
                metadata_changed |= status.changed;
                let Some(query) = last_query.as_ref() else { continue; };
                if cancel_requested() || shutdown_requested() {
                    break;
                }
                // A newer query may win before its coalesced work signal is read.
                // Preserve the pending matcher change, but don't rank obsolete work.
                if !inner.latest_query.is_current(query.generation) {
                    continue;
                }
                let current_pattern = &nucleo.pattern.column_pattern(0).atoms;
                let snapshot_pattern = &nucleo.snapshot().pattern().column_pattern(0).atoms;
                let settled = walk_finished && !status.running;
                if metadata_changed
                    && current_pattern == snapshot_pattern
                    && !settled
                    && last_snapshot.generation == query.generation
                    && let Some((ranked_at, rank_cost)) = last_rank
                    && let Some(wait) = (rank_cost * RANK_COOLDOWN_FACTOR)
                        .min(MAX_RANK_COOLDOWN)
                        .checked_sub(ranked_at.elapsed())
                    && !wait.is_zero()
                {
                    // `metadata_changed` stays set for the rescheduled tick.
                    will_notify = true;
                    next_notify = after(wait);
                    continue;
                }
                if metadata_changed && current_pattern == snapshot_pattern {
                    let rank_started = Instant::now();
                    let snapshot = nucleo.snapshot();
                    let limit = inner.limit.min(snapshot.matched_item_count() as usize);
                    let pattern = snapshot.pattern().column_pattern(0);
                    // Select within the retained matcher snapshot, not the
                    // filesystem walk. Nucleo's insertion-index tie breaker
                    // must not determine membership at the cutoff.
                    let mut ranked = snapshot
                        .matches()
                        .iter()
                        .filter_map(|matched| {
                            let item = snapshot.get_item(matched.idx)?;
                            let tier = if literal.is_some() {
                                *literal_tiers.entry(matched.idx).or_insert_with(|| {
                                    literal_rank(&item, literal.as_deref(), exact.as_ref(), &mut rank_matcher)
                                })
                            } else {
                                3
                            };
                            Some((matched, item.matcher_columns[0].slice(..).len(), item.data.full_path.as_ref(), tier))
                        })
                        .collect::<Vec<_>>();
                    let rank = |a: &(&nucleo::Match, usize, &str, u8), b: &(&nucleo::Match, usize, &str, u8)| {
                        a.3.cmp(&b.3).then(b.0.score.cmp(&a.0.score)).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2))
                    };
                    if limit < ranked.len() {
                        ranked.select_nth_unstable_by(limit, rank);
                        ranked.truncate(limit);
                    }
                    ranked.sort_unstable_by(rank);
                    let matches: Vec<_> = ranked.into_iter().map(|(matched, _, _, _)| matched)
                        .filter_map(|match_| {
                            let item = snapshot.get_item(match_.idx)?;
                            let relative_path = &item.data.full_path[item.data.relative_start..];
                            let indices = if let Some(indices_matcher) = indices_matcher.as_mut() {
                                let mut idx_vec = Vec::<u32>::new();
                                let haystack = item.matcher_columns[0].slice(..);
                                let _ = pattern.indices(haystack, indices_matcher, &mut idx_vec);
                                idx_vec.sort_unstable();
                                idx_vec.dedup();
                                if !haystack.is_ascii() {
                                    idx_vec = grapheme_indices_to_char_indices(relative_path, &idx_vec);
                                }
                                Some(idx_vec)
                            } else {
                                None
                            };
                            Some(FileMatch {
                                score: match_.score,
                                path: PathBuf::from(relative_path),
                                match_type: item.data.match_type,
                                root: inner.search_directories[item.data.root_idx].clone(),
                                indices,
                            })
                        })
                        .collect();

                    let result = FileSearchSnapshot {
                        query: query.text.clone(),
                        generation: query.generation,
                        matches,
                        total_match_count: snapshot.matched_item_count() as usize,
                        scanned_file_count: snapshot.item_count() as usize,
                        walk_complete: walk_finished && walk_diagnostics.reasons.is_empty(),
                        incompleteness_reasons: walk_diagnostics.reasons.clone(),
                        incompleteness_details: walk_diagnostics.details.clone(),
                        match_complete: walk_finished && !status.running,
                        cancelled: false,
                    };
                    last_snapshot = result;
                    inner.reporter.on_update(&last_snapshot);
                    metadata_changed = false;
                    last_rank = Some((Instant::now(), rank_started.elapsed()));
                } else if current_pattern == snapshot_pattern
                    && last_snapshot.generation != query.generation
                {
                    // No matcher or walk metadata changed; acknowledge the
                    // new generation without rebuilding the ranked top-N.
                    last_snapshot.generation = query.generation;
                    last_snapshot.match_complete = walk_finished && !status.running;
                    inner.reporter.on_update(&last_snapshot);
                }
                if !status.running && walk_finished
                    && current_pattern == snapshot_pattern
                    && inner.latest_query.is_current(query.generation)
                    && completed_generation != Some(query.generation)
                    && !cancel_requested()
                    && !shutdown_requested()
                {
                    if !last_snapshot.match_complete {
                        last_snapshot.query = query.text.clone();
                        last_snapshot.generation = query.generation;
                        last_snapshot.match_complete = true;
                        inner.reporter.on_update(&last_snapshot);
                    }
                    completed_generation = Some(query.generation);
                    inner.reporter.on_complete_snapshot(&last_snapshot);
                }
            }
            default(Duration::from_millis(100)) => {
                // Occasionally check the cancel flag.
            }
        }

        if cancel_requested() || shutdown_requested() {
            break;
        }
    }

    let latest = inner.latest_query.current();
    if completed_generation != Some(latest.generation) {
        if last_query
            .as_ref()
            .is_none_or(|query| query.text != latest.text)
        {
            last_snapshot = FileSearchSnapshot::default();
        }
        last_snapshot.query = latest.text;
        last_snapshot.generation = latest.generation;
        last_snapshot.match_complete = false;
        last_snapshot.cancelled = true;
        // The matcher can see cancellation before WalkComplete is delivered.
        // Preserve errors the walker had already observed at that point.
        let mut diagnostics = inner
            .walk_diagnostics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        diagnostics.record_cancelled();
        last_snapshot.incompleteness_reasons = diagnostics.reasons;
        last_snapshot.incompleteness_details = diagnostics.details;
        inner.reporter.on_update(&last_snapshot);
        inner.reporter.on_complete_snapshot(&last_snapshot);
    }

    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_ignore_is_reported_once_and_other_roots_continue() -> anyhow::Result<()> {
        let bad = tempfile::tempdir()?;
        let good = tempfile::tempdir()?;
        fs::write(bad.path().join(".ignore"), vec![b'a'; MAX_IGNORE_FILE_BYTES + 1])?;
        fs::write(bad.path().join("needle-bad.txt"), [])?;
        fs::write(good.path().join("needle-good.txt"), [])?;

        let result = run(
            "needle",
            vec![bad.path().to_owned(), good.path().to_owned()],
            FileSearchOptions::default(),
            None,
        )?;
        assert!(!result.walk_complete);
        let details: Vec<_> = result
            .incompleteness_details
            .iter()
            .filter(|detail| detail.reason == FileSearchIncompletenessReason::IgnoreFileError)
            .collect();
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].occurrences, 1);
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].full_path(), good.path().join("needle-good.txt"));
        Ok(())
    }
}
