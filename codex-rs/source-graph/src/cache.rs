//! Owns the facts of sources that were read before, which stay valid while the file does not change.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Instant;
use std::time::SystemTime;

use crate::facts::Facts;

pub(crate) const MAX_SOURCE_BYTES: u64 = 4 * 1024 * 1024;
/// More than the sources of the largest checkout in use. Beyond it, the facts are read again.
const MAX_ENTRIES: usize = 20_000;
/// Leaves most of the machine to the builds that run beside it.
const MAX_READERS: usize = 8;
/// The reader follows the syntax tree on its stack, down to its depth limit.
pub(crate) const READER_STACK: usize = 16 * 1024 * 1024;

/// The place of a path in the question, and what was found there.
type Read = (usize, Option<Arc<Facts>>);

struct Entry {
    length: u64,
    modified: SystemTime,
    facts: Arc<Facts>,
}

static KNOWN: LazyLock<Mutex<HashMap<PathBuf, Entry>>> = LazyLock::new(Mutex::default);

/// The facts of each file, in the same order. None for a path that is not a file, and for all that is left
/// when the deadline passes, which the second value reports.
pub(crate) fn facts(paths: &[PathBuf], deadline: Instant) -> (Vec<Option<Arc<Facts>>>, bool) {
    let readers = std::thread::available_parallelism().map_or(1, |count| count.get() / 2).clamp(1, MAX_READERS);
    let next = AtomicUsize::new(0);
    let work = || {
        let mut read = Vec::new();
        while Instant::now() < deadline {
            let at = next.fetch_add(1, Ordering::Relaxed);
            let Some(path) = paths.get(at) else {
                return (read, true);
            };
            read.push((at, one(path)));
        }
        (read, false)
    };
    if paths.is_empty() {
        return (Vec::new(), true);
    }
    let mut found = vec![None; paths.len()];
    let mut is_complete = true;
    let mut collect = |(read, is_done): (Vec<Read>, bool)| {
        is_complete &= is_done;
        for (at, facts) in read {
            found[at] = facts;
        }
    };
    std::thread::scope(|scope| {
        let threads = (0..readers.min(paths.len())).map(|_| {
            std::thread::Builder::new().name("source-graph".into()).stack_size(READER_STACK).spawn_scoped(scope, work)
        }).collect::<Vec<_>>();
        for thread in threads {
            // Without the thread, or without its answer, files are left out.
            collect(thread.ok().and_then(|thread| thread.join().ok()).unwrap_or_default());
        }
    });
    (found, is_complete)
}

/// Whether sources below a folder were read before, which makes reading their workspace again short.
pub fn has_read(folder: &Path) -> bool {
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner).keys().any(|path| path.starts_with(folder))
}

fn one(path: &Path) -> Option<Arc<Facts>> {
    let metadata = path.metadata().ok().filter(std::fs::Metadata::is_file)?;
    let (length, modified) = (metadata.len(), metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH));
    let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(entry) = known().get(path).filter(|entry| entry.length == length && entry.modified == modified) {
        return Some(Arc::clone(&entry.facts));
    }
    let source = (length <= MAX_SOURCE_BYTES).then(|| std::fs::read(path).ok()).flatten();
    let facts = Arc::new(match source {
        Some(bytes) => crate::syntax::read(String::from_utf8_lossy(&bytes).trim_start_matches('\u{feff}')),
        None => Facts::unreadable(),
    });
    let mut known = known();
    if known.len() >= MAX_ENTRIES {
        known.clear();
    }
    known.insert(path.to_path_buf(), Entry { length, modified, facts: Arc::clone(&facts) });
    Some(facts)
}
