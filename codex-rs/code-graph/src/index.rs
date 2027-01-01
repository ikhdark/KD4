//! Keeps one graph per source tree in step with the files on disk.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

use codex_tool_artifacts::source::code_sections::source_kind;

use crate::extract::extract;
use crate::facts::FileFacts;
use crate::graph::Family;
use crate::graph::File;
use crate::graph::Graph;
use crate::link::WORKER_STACK_BYTES;
use crate::link::link;
use crate::packages::MANIFESTS;
use crate::packages::owner_of;
use crate::search::SearchIndex;

/// Larger sources are bundles or generated tables.
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_FILES: usize = 60_000;
const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
const PARSE_LIMIT: Duration = Duration::from_secs(5);

/// Copies of other projects. Their names would drown the tree's own; index one by naming it as the root.
const VENDORED: [&str; 6] = ["third_party", "third-party", "vendor", "vendored", "node_modules", "site-packages"];

/// Trees kept in memory at once.
const KEPT_TREES: usize = 3;

pub struct Index {
    root: PathBuf,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    files: HashMap<String, Cached>,
    manifests: BTreeMap<String, Stamp>,
    current: Option<Arc<Snapshot>>,
}

#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    length: u64,
    modified: Option<SystemTime>,
}

struct Cached {
    stamp: Stamp,
    facts: Result<Arc<FileFacts>, Skipped>,
}

impl Cached {
    /// A file that was locked or parsed too slowly once is worth another try.
    fn holds(&self, stamp: &Stamp) -> bool {
        self.stamp == *stamp && !matches!(self.facts, Err(Skipped::Unreadable | Skipped::ParseTimeout))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skipped {
    TooLarge,
    Unreadable,
    NotUtf8,
    ParseTimeout,
}

impl Skipped {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::TooLarge => "larger than 2 MiB",
            Self::Unreadable => "unreadable",
            Self::NotUtf8 => "not UTF-8",
            Self::ParseTimeout => "parsing took too long",
        }
    }
}

/// A graph and what it does not cover.
pub struct Snapshot {
    pub graph: Graph,
    pub coverage: Coverage,
    search: OnceLock<SearchIndex>,
}

impl Snapshot {
    /// Built by the first search after a change.
    pub(crate) fn search(&self) -> &SearchIndex {
        self.search.get_or_init(|| SearchIndex::build(&self.graph))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Coverage {
    /// Files whose syntax the parser only partly understood.
    pub partly_parsed: Vec<String>,
    pub skipped: Vec<(String, Skipped)>,
    /// Folders of vendored code that were left out.
    pub vendored: Vec<String>,
    /// Entries the walk could not read.
    pub walk_errors: usize,
    /// The tree is larger than the index holds.
    pub truncated: bool,
}

#[derive(Debug)]
pub enum IndexError {
    Cancelled,
    NoSources,
}

impl std::fmt::Display for IndexError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Cancelled => "code index refresh was cancelled; nothing was changed",
            Self::NoSources => {
                "no Rust, TypeScript, JavaScript, Python or PowerShell source under this root; use search_files for other languages"
            }
        })
    }
}

type Trees = Mutex<Vec<(Instant, Arc<Index>)>>;

static TREES: Trees = Mutex::new(Vec::new());

/// The shared index of a tree. Every caller of one root sees the same graph.
pub fn index_for(root: &Path) -> Arc<Index> {
    let root = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut trees = TREES.lock().unwrap_or_else(PoisonError::into_inner);
    let index = match trees.iter().position(|(_, index)| index.root == root) {
        Some(position) => trees.remove(position).1,
        None => Arc::new(Index { root, state: Mutex::default() }),
    };
    trees.insert(0, (Instant::now(), Arc::clone(&index)));
    trees.truncate(KEPT_TREES);
    index
}

/// Forget trees that nothing asked about for a while. Returns how many are left.
pub fn release_idle(idle: Duration) -> usize {
    let mut trees = TREES.lock().unwrap_or_else(PoisonError::into_inner);
    trees.retain(|(used, _)| used.elapsed() < idle);
    trees.len()
}

/// Whether a file of this name is indexed.
pub fn is_source(path: &str) -> bool {
    source_kind(path).is_some()
}

struct Walked {
    sources: BTreeMap<String, Stamp>,
    manifests: BTreeMap<String, Stamp>,
    coverage: Coverage,
}

impl Index {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The graph of the tree as it is on disk now. Only changed files are parsed again.
    pub fn refresh(&self, cancelled: &AtomicBool) -> Result<Arc<Snapshot>, IndexError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Walked { sources, manifests, mut coverage } = self.walk(cancelled);
        if cancelled.load(Ordering::Relaxed) {
            return Err(IndexError::Cancelled);
        }
        if sources.is_empty() {
            return Err(IndexError::NoSources);
        }
        let removed = state.files.keys().any(|path| !sources.contains_key(path));
        let stale: Vec<(&String, &Stamp)> = sources
            .iter()
            .filter(|(path, stamp)| state.files.get(*path).is_none_or(|cached| !cached.holds(stamp)))
            .collect();
        if let Some(current) = &state.current
            && !removed
            && stale.is_empty()
            && state.manifests == manifests
        {
            return Ok(Arc::clone(current));
        }
        let parsed = self.parse(&stale, cancelled);
        // From here on the cache is ahead of the last graph, even if this call stops early.
        state.current = None;
        // Keep what finished: a cancelled first index would otherwise start over.
        state.files.retain(|path, _| sources.contains_key(path));
        state.files.extend(parsed);
        if cancelled.load(Ordering::Relaxed) {
            return Err(IndexError::Cancelled);
        }
        let cached = &state.files;
        let facts = sources.keys().filter_map(|path| Some((path.as_str(), cached.get(path)?.facts.clone())));
        let graph = self.assemble(facts, &manifests, &mut coverage, cancelled)?;
        let snapshot = Arc::new(Snapshot { graph, coverage, search: OnceLock::new() });
        state.manifests = manifests;
        state.current = Some(Arc::clone(&snapshot));
        Ok(snapshot)
    }

    /// The graph of the last refresh with other versions of some files: `None` leaves a file out.
    pub fn with_versions<'v>(
        &self,
        versions: impl Iterator<Item = (&'v str, Option<&'v str>)>,
        cancelled: &AtomicBool,
    ) -> Result<Graph, IndexError> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut facts: BTreeMap<&str, Result<Arc<FileFacts>, Skipped>> =
            state.files.iter().map(|(path, cached)| (path.as_str(), cached.facts.clone())).collect();
        for (path, text) in versions {
            let version = text.and_then(|text| extract(path, text, Instant::now() + PARSE_LIMIT));
            match version {
                Some(version) => facts.insert(path, Ok(Arc::new(version))),
                None => facts.remove(path),
            };
            if cancelled.load(Ordering::Relaxed) {
                return Err(IndexError::Cancelled);
            }
        }
        self.assemble(facts.into_iter(), &state.manifests, &mut Coverage::default(), cancelled)
    }

    /// Link files, given in path order, into one graph.
    fn assemble<'p>(
        &self,
        sources: impl Iterator<Item = (&'p str, Result<Arc<FileFacts>, Skipped>)>,
        manifests: &BTreeMap<String, Stamp>,
        coverage: &mut Coverage,
        cancelled: &AtomicBool,
    ) -> Result<Graph, IndexError> {
        let texts: Vec<(String, String)> = manifests
            .keys()
            .filter_map(|path| Some((path.clone(), std::fs::read_to_string(self.root.join(path)).ok()?)))
            .collect();
        let packages = crate::packages::read(&texts);
        let by_directory: HashMap<&str, u32> =
            packages.iter().enumerate().map(|(index, package)| (package.directory.as_str(), index as u32)).collect();
        let mut files = Vec::new();
        for (path, facts) in sources {
            let facts = match facts {
                Ok(facts) => facts,
                Err(reason) => {
                    coverage.skipped.push((path.to_owned(), reason));
                    continue;
                }
            };
            let Some(language) = source_kind(path) else { continue };
            if !facts.parse_complete {
                coverage.partly_parsed.push(path.to_owned());
            }
            files.push(File {
                path: path.into(),
                facts,
                family: Family::of(language),
                package: owner_of(&packages, &by_directory, path),
                test: is_test_path(path),
                module: "".into(),
                first_symbol: 0,
            });
        }
        drop(by_directory);
        link(files, packages, cancelled).ok_or(IndexError::Cancelled)
    }
    fn walk(&self, cancelled: &AtomicBool) -> Walked {
        let found = Mutex::new((Vec::new(), BTreeSet::new(), 0_usize));
        let vendored = Arc::new(Mutex::new(BTreeSet::new()));
        let mut builder = ignore::WalkBuilder::new(&self.root);
        let skipped = Arc::clone(&vendored);
        let root = self.root.clone();
        builder
            .add_custom_ignore_filename(".rgignore")
            .threads(crate::workers())
            .filter_entry(move |entry| {
                let vendored = entry.depth() > 0
                    && entry.file_type().is_some_and(|kind| kind.is_dir())
                    && entry.file_name().to_str().is_some_and(|name| VENDORED.contains(&name));
                if vendored && let Some(path) = relative(&root, entry.path()) {
                    skipped.lock().unwrap_or_else(PoisonError::into_inner).insert(path);
                }
                !vendored
            });
        builder.build_parallel().run(|| {
            Box::new(|entry| {
                if cancelled.load(Ordering::Relaxed) {
                    return ignore::WalkState::Quit;
                }
                let Ok(entry) = entry else {
                    found.lock().unwrap_or_else(PoisonError::into_inner).2 += 1;
                    return ignore::WalkState::Continue;
                };
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    return ignore::WalkState::Continue;
                }
                let Some(name) = entry.file_name().to_str() else { return ignore::WalkState::Continue };
                let manifest = MANIFESTS.contains(&name);
                if !manifest && source_kind(name).is_none() {
                    return ignore::WalkState::Continue;
                }
                if let (Some(path), Ok(metadata)) = (relative(&self.root, entry.path()), entry.metadata()) {
                    let stamp = Stamp { length: metadata.len(), modified: metadata.modified().ok() };
                    let mut found = found.lock().unwrap_or_else(PoisonError::into_inner);
                    if manifest {
                        found.1.insert((path, stamp.length, stamp.modified));
                    } else {
                        found.0.push((path, stamp));
                    }
                }
                ignore::WalkState::Continue
            })
        });
        let (mut sources, manifests, walk_errors) = found.into_inner().unwrap_or_else(PoisonError::into_inner);
        sources.sort_by(|a, b| a.0.cmp(&b.0));
        let mut total = 0;
        let count = sources.len();
        let sources: BTreeMap<String, Stamp> = sources
            .into_iter()
            .take(MAX_FILES)
            .take_while(|(_, stamp)| {
                total += stamp.length.min(MAX_FILE_BYTES);
                total <= MAX_TOTAL_BYTES
            })
            .collect();
        let vendored = vendored.lock().unwrap_or_else(PoisonError::into_inner).iter().cloned().collect();
        let coverage =
            Coverage { vendored, walk_errors, truncated: sources.len() < count, ..Coverage::default() };
        let manifests = manifests
            .into_iter()
            .map(|(path, length, modified)| (path, Stamp { length, modified }))
            .collect();
        Walked { sources, manifests, coverage }
    }

    fn parse(&self, stale: &[(&String, &Stamp)], cancelled: &AtomicBool) -> Vec<(String, Cached)> {
        let next = AtomicUsize::new(0);
        let workers = crate::workers().min(stale.len().max(1));
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .filter_map(|_| {
                    std::thread::Builder::new()
                        .stack_size(WORKER_STACK_BYTES)
                        .spawn_scoped(scope, || {
                            let mut parsed = Vec::new();
                            while !cancelled.load(Ordering::Relaxed) {
                                let Some((path, stamp)) = stale.get(next.fetch_add(1, Ordering::Relaxed)) else {
                                    break;
                                };
                                let facts = self.read(path, stamp).map(Arc::new);
                                parsed.push(((*path).clone(), Cached { stamp: (*stamp).clone(), facts }));
                            }
                            parsed
                        })
                        .ok()
                })
                .collect();
            handles.into_iter().filter_map(|handle| handle.join().ok()).flatten().collect()
        })
    }

    fn read(&self, path: &str, stamp: &Stamp) -> Result<FileFacts, Skipped> {
        if stamp.length > MAX_FILE_BYTES {
            return Err(Skipped::TooLarge);
        }
        let bytes = std::fs::read(self.root.join(path)).map_err(|_| Skipped::Unreadable)?;
        let source = String::from_utf8(bytes).map_err(|_| Skipped::NotUtf8)?;
        extract(path, &source, Instant::now() + PARSE_LIMIT).ok_or(Skipped::ParseTimeout)
    }
}

/// The path below the root, with `/`.
pub fn relative(root: &Path, path: &Path) -> Option<String> {
    let path = path.strip_prefix(root).ok()?.to_str()?;
    Some(path.replace('\\', "/"))
}

fn is_test_path(path: &str) -> bool {
    let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = name.split('.').next().unwrap_or(name);
    folder.split('/').any(|part| matches!(part, "tests" | "test" | "__tests__" | "testing" | "e2e"))
        || stem == "tests"
        || stem.starts_with("test_")
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
        || name.contains(".test.")
        || name.contains(".spec.")
        || name.ends_with(".Tests.ps1")
}
