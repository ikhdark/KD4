//! Owns the reuse of parsed items for unchanged source text.

use std::time::Instant;

use super::super::code_sections::CodeItem;
use super::super::code_sections;
use super::super::structural_metrics::CacheRejection;
use super::super::structural_metrics::Mode;
use super::super::structural_metrics::Observation;

// Derived syntax only: this cache never authenticates a filesystem read. The
// caller has already acquired and hashed its canonical bytes. Path remains in
// the key because linked module identities depend on source context. The
// parser/schema revision is binary-local, so a new build starts with no cache.
struct ParsedSource {
    path: String,
    sha256: String,
    items: std::sync::Arc<[CodeItem]>,
    bytes: usize,
}

static PARSED_SOURCES: std::sync::LazyLock<std::sync::Mutex<std::collections::VecDeque<ParsedSource>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::VecDeque::new()));

const PARSED_SOURCE_CACHE_BYTES: usize = 16 * 1024 * 1024;

// The newest error-free tree for a path, with the exact text it was parsed
// from, so a later version of that file reparses only what changed. Derived
// syntax like the items above: it authenticates nothing, and what can be
// reused is decided from the retained text, never from the path.
struct RetainedTree {
    path: String,
    source: std::sync::Arc<str>,
    tree: tree_sitter::Tree,
}

static RETAINED_TREES: std::sync::LazyLock<std::sync::Mutex<std::collections::VecDeque<RetainedTree>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::VecDeque::new()));

// Bounds the retained text, which bounds the trees. Counting the vendored
// parser's allocations over this repository's Rust, Python and JavaScript, a
// tree takes 23 to 27 bytes per byte of text (39 for the worst file), so
// this holds about 20 MiB, on the order of the item cache above.
const RETAINED_TREE_SOURCE_BYTES: usize = 768 * 1024;

const RETAINED_TREE_LIMIT: usize = 8;

fn retain_tree(path: &str, source: &str, tree: tree_sitter::Tree) {
    let entry = RetainedTree { path: path.into(), source: source.into(), tree };
    // Declared before the guard: displaced trees free their nodes unlocked.
    let mut displaced = Vec::new();
    let mut retained = RETAINED_TREES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(index) = retained.iter().position(|other| other.path == entry.path) {
        displaced.extend(retained.remove(index));
    }
    while retained.len() >= RETAINED_TREE_LIMIT || retained.iter().map(|other| other.source.len())
        .sum::<usize>().saturating_add(entry.source.len()) > RETAINED_TREE_SOURCE_BYTES
    {
        let Some(oldest) = retained.pop_front() else { break };
        displaced.push(oldest);
    }
    retained.push_back(entry);
}

pub(super) fn parsed_source(path: &str, source: &str, sha256: &str, deadline: Instant, metrics: &mut Observation) -> Option<(std::sync::Arc<[CodeItem]>, bool)> {
    if metrics.cache_eligible != Some(true) { return None; }
    metrics.cache_hit = Some(false);
    if let Some(items) = PARSED_SOURCES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().find(|entry| entry.path == path && entry.sha256 == sha256)
        .map(|entry| entry.items.clone())
    {
        metrics.mode = Some(Mode::Cache.label().into());
        metrics.cache_hit = Some(true);
        return Some((items, true));
    }
    // Parsing and allocation never hold the cache lock. Concurrent cold misses
    // may parse twice rather than serialize unrelated readers behind a parser.
    // An earlier version of this path seeds the parse. The copies taken under
    // the lock share the retained text and tree nodes.
    let basis = RETAINED_TREES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter().find(|entry| entry.path == path)
        .map(|entry| (entry.source.clone(), entry.tree.clone()));
    let (items, complete, tree) = code_sections::parse_with_basis(
        path, source, sha256, deadline,
        basis.as_ref().map(|(source, tree)| (&**source, tree)),
        metrics,
    )?;
    drop(basis);
    if Instant::now() >= deadline {
        return None;
    }
    let bytes = path.len().saturating_add(sha256.len()).saturating_add(
        items.iter().map(|item| {
            std::mem::size_of::<CodeItem>() + item.id.capacity() + item.name.capacity()
                + item.qualified_name.capacity() + item.signature.capacity()
                + item.linked_path.as_ref().map_or(0, String::capacity)
                + item.generic_alias.as_ref().map_or(0, String::capacity)
                + item.trait_method_alias.as_ref().map_or(0, String::capacity)
                + item.linked_path_candidates.capacity() * std::mem::size_of::<String>()
                + item.linked_path_candidates.iter().map(String::capacity).sum::<usize>()
        }).sum::<usize>(),
    );
    let items: std::sync::Arc<[CodeItem]> = items.into();
    // Timeout/failure and recovered syntax must never become a complete hit.
    if !complete {
        metrics.cache_rejection = Some(CacheRejection::Recovery.label().into());
    } else if bytes > PARSED_SOURCE_CACHE_BYTES {
        metrics.cache_rejection = Some(CacheRejection::IndexSize.label().into());
    } else {
        let mut displaced = Vec::new();
        let mut cache = PARSED_SOURCES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.iter().any(|entry| entry.path == path && entry.sha256 == sha256) {
            while cache.len() >= 32 || cache.iter().map(|entry| entry.bytes).sum::<usize>()
                .saturating_add(bytes) > PARSED_SOURCE_CACHE_BYTES
            { displaced.extend(cache.pop_front()); }
            metrics.cache_evictions = Some(displaced.len() as u64);
            cache.push_back(ParsedSource { path: path.into(), sha256: sha256.into(), items: items.clone(), bytes });
        }
    }
    // By the same rule a recovered tree never seeds a later parse. One file
    // takes at most half of the retained text.
    if complete && source.len() <= RETAINED_TREE_SOURCE_BYTES / 2 {
        retain_tree(path, source, tree);
    }
    Some((items, complete))
}
