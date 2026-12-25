//! Input selection, fingerprints and bounded module-link cache for compilation reuse.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use codex_tool_artifacts::source::code_sections::CompilationModulePaths;
use sha2::{Digest, Sha256};

use crate::file_dependency::DependencyState;
use crate::file_dependency::file_dependency_state;

/// Reobserve only named compilation inputs; never enumerate the repository.
/// Unavailable/oversized/concurrently changed files provide no change proof.
pub(crate) fn compilation_input_fingerprints(paths: Vec<PathBuf>) -> BTreeMap<PathBuf, String> {
    let mut result = BTreeMap::new();
    let mut remaining = 16 * 1024 * 1024u64;
    for path in paths.into_iter().take(256) {
        let limit = remaining.min(8 * 1024 * 1024);
        let state = match File::open(&path) {
            Ok(file) => file_dependency_state(file, Some(limit), Some(&mut remaining)),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(DependencyState::Missing),
            Err(_) => None,
        };
        let fingerprint = match state {
            Some(DependencyState::Missing) => "missing".to_owned(),
            Some(DependencyState::File { digest, .. }) => hex::encode(digest),
            _ => continue,
        };
        result.insert(path, fingerprint);
    }
    result
}

// Hash exactly the bytes used to discover module edges. A missing input is
// evidence; an unavailable or unstable read is not.
fn read_module(
    path: &Path, remaining: &mut u64, fingerprints: &mut BTreeMap<PathBuf, String>,
) -> Option<(Vec<u8>, [u8; 32])> {
    const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            fingerprints.insert(path.to_path_buf(), "missing".into());
            return None;
        }
        Err(_) => return None,
    };
    let before = file.metadata().ok()?;
    let allowance = (MAX_FILE_BYTES + 1).min(*remaining);
    let mut limited = (&mut file).take(allowance);
    let mut bytes = Vec::new();
    let read = limited.read_to_end(&mut bytes);
    *remaining -= allowance - limited.limit();
    if *remaining == 0 || read.is_err() || bytes.len() as u64 > MAX_FILE_BYTES { return None; }
    let after = file.metadata().ok()?;
    if before.len() != after.len() || before.len() != bytes.len() as u64
        || before.modified().ok() != after.modified().ok() { return None; }
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    fingerprints.insert(path.to_path_buf(), hex::encode(digest));
    Some((bytes, digest))
}

pub(super) fn compilation_typescript_inputs(
    options: codex_command_analysis::validation::TypeScriptOptions, cwd: &Path, roots: Vec<PathBuf>,
) -> (Option<Vec<PathBuf>>, BTreeMap<PathBuf, String>) {
    let mut remaining = 128 * 1024 * 1024u64;
    let mut fingerprints = BTreeMap::new();
    let paths = options.discover(cwd, roots.clone(), |path| {
        let (bytes, _) = read_module(path, &mut remaining, &mut fingerprints)?;
        String::from_utf8(bytes).ok()
    }).filter(|_| remaining > 0);
    if paths.is_none() {
        // Keep all explicit inputs already observed by the graph reader,
        // even beyond the smaller fallback budget. No speculative edges.
        let named = roots.iter().collect::<BTreeSet<_>>();
        fingerprints.retain(|path, _| named.contains(path));
        let missing = roots.into_iter().filter(|path| !fingerprints.contains_key(path)).collect();
        fingerprints.extend(compilation_input_fingerprints(missing));
    }
    (paths, fingerprints)
}

/// Follow only selected Cargo manifests and declared Rust module links. This
/// names inputs before the first compilation, including missing generated
/// modules, so external repairs need neither an apply_patch receipt nor a
/// repository-wide traversal. The existing source parser owns module syntax.
pub(super) fn compilation_rust_inputs(
    manifests: Vec<PathBuf>, roots: Vec<PathBuf>,
) -> Option<(Vec<PathBuf>, BTreeMap<PathBuf, String>)> {
    const MAX_INPUTS: usize = 16_384;
    const MAX_PATH_BYTES: usize = 16 * 1024 * 1024;
    const MAX_DISCOVERY_TIME: Duration = Duration::from_secs(10);
    let deadline = Instant::now() + MAX_DISCOVERY_TIME;
    let mut paths_left = MAX_INPUTS;
    let mut path_bytes_left = MAX_PATH_BYTES;
    let mut read_bytes_left = 128 * 1024 * 1024u64;
    let mut charge = |path: &Path| {
        paths_left = paths_left.checked_sub(1)?;
        path_bytes_left = path_bytes_left.checked_sub(path.as_os_str().len())?;
        Some(())
    };
    let mut pending = std::collections::VecDeque::new();
    for path in roots {
        charge(&path)?;
        pending.push_back((path, true));
    }
    for path in manifests {
        charge(&path)?;
        pending.push_back((path, false));
    }
    let mut named = BTreeSet::new();
    let mut embedded = BTreeSet::new();
    let mut expanded = BTreeSet::new();
    let mut fingerprints = BTreeMap::new();
    while let Some((path, crate_root)) = pending.pop_front() {
        if Instant::now() >= deadline {
            return None;
        }
        let Ok(path) = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(path) else { continue; };
        let path = path.to_path_buf();
        if !named.insert(path.clone()) { continue; }
        let module = read_module(&path, &mut read_bytes_left, &mut fingerprints);
        if read_bytes_left == 0 { return None; }
        let Some((bytes, digest)) = module else { continue; };
        if path.extension().is_some_and(|extension| extension == "rs")
            && expanded.insert(dunce::canonicalize(&path).unwrap_or_else(|_| path.clone()))
            && let Ok(source) = std::str::from_utf8(&bytes) {
            let links = cached_compilation_module_paths(&path, source, digest, crate_root, deadline)?;
            for dependency in links.paths {
                charge(&dependency)?;
                pending.push_back((dependency, false));
            }
            // Match only exact patch receipts. Do not open paths supplied by
            // macro operands or let an embedded .rs suppress a real module.
            for asset in links.embedded {
                let Ok(asset) = codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path_checked(asset)
                    else { continue };
                if !embedded.contains(asset.as_path()) {
                    charge(asset.as_path())?;
                    embedded.insert(asset.to_path_buf());
                }
            }
        }
    }
    // An expired traversal cannot publish partial fingerprints as repair or
    // reuse proof; only a returned observation reaches the validation owner.
    named.extend(embedded);
    (Instant::now() < deadline).then(|| (named.into_iter().collect(), fingerprints))
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct CompilationModuleKey {
    path: PathBuf,
    digest: [u8; 32],
    crate_root: bool,
}

struct CompilationModuleEntry {
    paths: CompilationModulePaths,
    bytes: usize,
}

struct CompilationModuleCache {
    entries: lru::LruCache<CompilationModuleKey, CompilationModuleEntry>,
    bytes: usize,
}

// Only compact derived module links are retained, never source bytes, input
// fingerprints or compilation results. Binary-local lifetime versions the parser.
const COMPILATION_MODULE_CACHE_BYTES: usize = 8 * 1024 * 1024;
const COMPILATION_MODULE_CACHE_ENTRIES: usize = 4096;
static COMPILATION_MODULES: std::sync::LazyLock<StdMutex<CompilationModuleCache>> =
    std::sync::LazyLock::new(|| StdMutex::new(CompilationModuleCache {
        entries: lru::LruCache::unbounded(), bytes: 0,
    }));

fn cached_compilation_module_paths(
    path: &Path, source: &str, digest: [u8; 32], crate_root: bool, deadline: Instant,
) -> Option<CompilationModulePaths> {
    let key = CompilationModuleKey { path: path.to_owned(), digest, crate_root };
    if let Some(paths) = COMPILATION_MODULES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .entries.get(&key).map(|entry| entry.paths.clone())
    {
        return Some(paths);
    }
    // Fresh reads/hashes remain with the graph owner. Neither parsing nor graph
    // traversal holds the cache lock; concurrent cold misses may parse twice.
    let parsed = codex_tool_artifacts::source::code_sections::compilation_module_paths(
        path, source, crate_root, deadline.min(Instant::now() + Duration::from_secs(2)),
    )?;
    let complete = parsed.syntax_complete && parsed.discovery_complete;
    let paths = parsed;
    let bytes = std::mem::size_of::<CompilationModuleKey>()
        .saturating_add(std::mem::size_of::<CompilationModuleEntry>())
        .saturating_add(key.path.capacity().saturating_mul(2))
        .saturating_add((paths.paths.capacity() + paths.embedded.capacity()).saturating_mul(std::mem::size_of::<PathBuf>()))
        .saturating_add(paths.paths.iter().chain(&paths.embedded)
            .map(|path| path.capacity().saturating_mul(2)).sum::<usize>());
    // Failed, timed-out and recovered parses never become complete warm hits.
    if complete && bytes <= COMPILATION_MODULE_CACHE_BYTES {
        let mut cache = COMPILATION_MODULES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.entries.contains(&key) {
            while cache.entries.len() >= COMPILATION_MODULE_CACHE_ENTRIES
                || cache.bytes.saturating_add(bytes) > COMPILATION_MODULE_CACHE_BYTES
            {
                let Some((_, entry)) = cache.entries.pop_lru() else { break; };
                cache.bytes = cache.bytes.saturating_sub(entry.bytes);
            }
            cache.bytes += bytes;
            cache.entries.put(key, CompilationModuleEntry { paths: paths.clone(), bytes });
        }
    }
    Some(paths)
}

/// Identify the named source and executable for a freshly executed Node
/// syntax-check receipt. They do not prove that Node's startup inputs are closed.
pub(super) async fn node_syntax_receipt_inputs(
    command: &[String], cwd: &codex_utils_path_uri::PathUri,
    environment: &std::collections::HashMap<String, String>,
    fs: &dyn codex_exec_server::ExecutorFileSystem,
    sandbox: &codex_exec_server::FileSystemSandboxContext,
) -> Option<Vec<std::path::PathBuf>> {
    let (tool, source_path) = codex_agent_task_store::NativeCommandResult::closed_syntax_operands(command)?;
    if environment.iter().any(|(key, value)| !value.is_empty()
        // This is Codex's Node REPL browser trust metadata, not a Node.js
        // startup setting. It does not disqualify fresh receipt binding.
        && !key.eq_ignore_ascii_case("NODE_REPL_TRUSTED_BROWSER_CLIENT_SHA256S")
        && (key.to_ascii_uppercase().starts_with("NODE_")
            || key.eq_ignore_ascii_case("OPENSSL_CONF")))
    {
        return None;
    }
    let source = codex_utils_absolute_path::AbsolutePathBuf::resolve_literal_path_against_base(
        source_path, cwd.to_abs_path().ok()?,
    );
    let tool = codex_utils_absolute_path::AbsolutePathBuf::try_from(tool.to_path_buf()).ok()?;
    for path in [&source, &tool] {
        let canonical = fs.canonicalize(
            &codex_utils_path_uri::PathUri::from_abs_path(path), Some(sandbox),
        ).await.ok()?.to_abs_path().ok()?;
        // The command still opens the original paths. Never fingerprint a
        // different canonical target and assume the launch followed that alias.
        if &canonical != path { return None; }
    }
    Some(vec![source.to_path_buf(), tool.to_path_buf()])
}

type InputHashes = std::collections::BTreeMap<std::path::PathBuf, String>;

pub(super) async fn compilation_reuse_fingerprints(
    fs: &dyn codex_exec_server::ExecutorFileSystem,
    sandbox: &codex_exec_server::FileSystemSandboxContext,
    paths: &[std::path::PathBuf],
) -> (InputHashes, InputHashes) {
    let mut result = std::collections::BTreeMap::new();
    let mut bytes = std::collections::BTreeMap::new();
    let mut remaining = 256 * 1024 * 1024u64;
    for path in paths.iter().take(256) {
        let Ok(absolute) = codex_utils_absolute_path::AbsolutePathBuf::try_from(path.clone()) else { continue; };
        let uri = codex_utils_path_uri::PathUri::from_abs_path(&absolute);
        let Ok(metadata) = fs.get_metadata(&uri, Some(sandbox)).await else { continue; };
        let limit = remaining.min(128 * 1024 * 1024);
        if !metadata.is_file || metadata.size > limit { continue; }
        // The existing filesystem owner checks opened-object and path revision
        // stability while streaming; no raw input bytes or native bypass here.
        if let Ok(Some(digest)) = fs.checksum_file(&uri, false, Some(sandbox)).await
            && digest.file_bytes <= limit
        {
            remaining -= digest.file_bytes;
            result.insert(path.clone(), codex_agent_task_store::NativeCommandResult::input_fingerprint(&digest));
            bytes.insert(path.clone(), digest.sha256);
        }
    }
    (result, bytes)
}
