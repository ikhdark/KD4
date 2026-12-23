use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use super::BYTE_LIMIT;
use super::CaseKeys;
use super::DEPTH_LIMIT;
use super::ENTRY_LIMIT;
use super::INVENTORY_LIMIT;
use super::Notes;
use super::PER_FILE_LIMIT;
use super::key;
use super::valid_path;

fn historical(name: &str) -> bool {
    name.split(['-', '_', '.']).any(|part| {
        matches!(
            part,
            "archive"
                | "archives"
                | "rollout"
                | "rollouts"
                | "evidence"
                | "changelog"
                | "changelogs"
        )
    })
}

fn historical_dir(path: &str) -> bool {
    matches!(path,
        ".scratch" | ".codex/sessions" | ".codex/archived_sessions"
            | "docs/archive" | "docs/archives" | "docs/changelogs" | "docs/evidence"
    )
}

pub(in crate::tools::source_path_repair) fn is_historical(path: &str) -> bool {
    let path = key(path);
    for (end, _) in path.match_indices('/') {
        let dir = &path[..end];
        if historical_dir(dir)
            || dir.rsplit('/').next().is_some_and(|part| matches!(
                part, ".local" | "benchmark-results" | "archived_sessions"
            ))
        {
            return true;
        }
    }
    let name = path.rsplit('/').next().unwrap_or(&path);
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    // Naming conventions apply to prose and record formats, not executable
    // or configuration sources. A live module may implement archive handling.
    matches!(ext, "" | "md" | "mdx" | "markdown" | "rst" | "adoc" | "txt"
        | "log" | "jsonl" | "csv" | "tsv")
        && historical(name)
}

pub(super) fn pruned(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(
        name,
        ".git"
            | ".hg"
            | ".svn"
            | ".local"
            | ".venv"
            | "node_modules"
            | "third_party"
            | "vendor"
            | "target"
            | "dist"
            | "coverage"
            | "__pycache__"
            | ".ruff_cache"
            | ".pytest_cache"
            | "benchmark-results"
            | "archived_sessions"
    ) || historical_dir(path)
}

pub(super) fn eligible(path: &str) -> bool {
    let path = key(path);
    // Probe contracts identify the old spelling intentionally; they are not
    // live consumers of that path and are checked separately at completion.
    if path == super::super::completion::MANIFEST {
        return false;
    }
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path.as_str()));
    let mut dirs_end = 0;
    for dir in dirs.split('/').filter(|part| !part.is_empty()) {
        dirs_end += dir.len();
        if pruned(&dirs[..dirs_end]) {
            return false;
        }
        dirs_end += 1;
    }
    let ext = name.rsplit_once('.').map_or("", |(_, ext)| ext);
    if is_historical(&path) {
        return false;
    }
    !matches!(name, "package-lock.json" | "npm-shrinkwrap.json")
        && (matches!(
            name,
            "justfile"
                | "makefile"
                | "dockerfile"
                | "gemfile"
                | "procfile"
                | "readme"
                | "license"
                | "build"
                | "workspace"
                | "module"
                | ".gitignore"
                | ".gitattributes"
                | ".editorconfig"
                | ".npmrc"
                | ".prettierrc"
                | ".prettierignore"
        ) || matches!(
            ext,
            "md" | "mdx"
                | "markdown"
                | "rst"
                | "adoc"
                | "txt"
                | "html"
                | "htm"
                | "xml"
                | "rs"
                | "py"
                | "ps1"
                | "psm1"
                | "psd1"
                | "cmd"
                | "bat"
                | "sh"
                | "bash"
                | "zsh"
                | "fish"
                | "js"
                | "mjs"
                | "cjs"
                | "jsx"
                | "ts"
                | "tsx"
                | "mts"
                | "cts"
                | "json"
                | "jsonc"
                | "jsonl"
                | "toml"
                | "yaml"
                | "yml"
                | "ini"
                | "cfg"
                | "conf"
                | "props"
                | "targets"
                | "csproj"
                | "sln"
                | "cs"
                | "c"
                | "h"
                | "cpp"
                | "hpp"
                | "go"
                | "java"
                | "rb"
                | "php"
                | "swift"
                | "kt"
                | "gradle"
                | "bazel"
                | "bzl"
                | "cmake"
                | "proto"
                | "sql"
                | "lark"
                | "codexpolicy"
        ))
}

pub(in crate::tools::source_path_repair) fn reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 // FILE_ATTRIBUTE_REPARSE_POINT
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

pub(super) fn guarded_metadata(root: &Path, path: &str) -> std::io::Result<fs::Metadata> {
    let mut current = root.to_path_buf();
    let mut metadata = fs::symlink_metadata(&current)?;
    for part in path.split('/').filter(|part| !part.is_empty()) {
        if reparse(&metadata) || !metadata.is_dir() {
            return Err(std::io::Error::other(
                "non-ordinary directory in inventory path",
            ));
        }
        current.push(part);
        metadata = fs::symlink_metadata(&current)?;
    }
    Ok(metadata)
}

pub(super) fn ordinary_directory(root: &Path, path: &str) -> bool {
    guarded_metadata(root, path).is_ok_and(|meta| meta.is_dir() && !reparse(&meta))
}

#[derive(Default)]
pub(super) struct Inventory {
    pub(super) files: BTreeSet<String>,
    pub(super) all_entries: BTreeSet<String>,
    pub(super) directories: BTreeSet<String>,
    pub(super) ignored: BTreeSet<String>,
}

pub(super) fn inventory(
    root: &Path,
    prefix: &str,
    case: &CaseKeys<'_>,
    notes: &mut Notes,
) -> Inventory {
    let mut census = Inventory::default();
    // Only the start is unproven: a listing reports every nested directory as
    // ordinary, and each one is checked again after its own enumeration.
    match guarded_metadata(root, prefix) {
        Ok(metadata) if metadata.is_dir() && !reparse(&metadata) => {}
        Ok(_) => {
            notes.gap(prefix, "directory is not ordinary; not followed");
            return census;
        }
        Err(_) => {
            notes.gap(prefix, "cannot inspect directory");
            return census;
        }
    }
    let mut dirs = vec![prefix.to_owned()];
    let mut entries = 0;
    let mut keys = BTreeSet::new();
    while let Some(dir) = dirs.pop() {
        let children = match fs::read_dir(root.join(&dir)) {
            Ok(children) => children,
            Err(error) => {
                notes.gap(&dir, &format!("cannot enumerate directory: {error}"));
                continue;
            }
        };
        // Enumeration already returns each entry's own no-follow metadata.
        // Directories and files are checked again when they are opened.
        let mut names = BTreeMap::new();
        let mut exhausted = false;
        for child in children {
            entries += 1;
            if entries > ENTRY_LIMIT {
                notes.gap(&dir, &format!("directory-entry limit {ENTRY_LIMIT} reached; remaining inventory not enumerated"));
                exhausted = true;
                break;
            }
            match child {
                Ok(child) => match child.file_name().into_string() {
                    Ok(name) => {
                        names.insert(name, child.metadata());
                    }
                    Err(_) => notes.gap(&dir, "non-Unicode name not inspected"),
                },
                Err(error) => {
                    notes.gap(&dir, &format!("directory entry could not be read: {error}"))
                }
            }
        }
        // A directory replaced by a link during enumeration must not authorize
        // examining children from that enumeration.
        if !ordinary_directory(root, &dir) {
            notes.gap(&dir, "directory changed while enumerating");
            continue;
        }
        case.observe_ordinary(&dir);
        let mut nested = Vec::new();
        for (name, metadata) in names {
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            let normalized = case.path(&path);
            census.all_entries.insert(normalized.clone());
            if pruned(&key(&path)) {
                census.ignored.insert(normalized);
                continue;
            }
            if !valid_path(&path) {
                notes.gap(&path, "non-portable inventory path");
                continue;
            }
            let Ok(metadata) = metadata else {
                notes.gap(&path, "cannot inspect inventory entry");
                continue;
            };
            if reparse(&metadata) {
                notes.gap(
                    &path,
                    "reparse point not followed; reference coverage unknown",
                );
            } else if metadata.is_dir() {
                census.directories.insert(normalized.clone());
                if path.bytes().filter(|byte| *byte == b'/').count() >= DEPTH_LIMIT {
                    notes.gap(
                        &path,
                        &format!("directory depth limit {DEPTH_LIMIT} reached"),
                    );
                } else {
                    nested.push(path);
                }
            } else if eligible(&path) {
                if !metadata.is_file() {
                    notes.gap(&path, "eligible entry is not an ordinary file");
                } else if census.files.len() == INVENTORY_LIMIT {
                    notes.gap(&path, &format!("eligible-file limit {INVENTORY_LIMIT} reached; remaining inventory not enumerated"));
                    return census;
                } else if !keys.insert(normalized) {
                    notes.gap(&path, "ambiguous case-equivalent inventory name");
                } else {
                    census.files.insert(path);
                }
            }
        }
        if exhausted {
            break;
        }
        dirs.extend(nested.into_iter().rev());
    }
    census
}

pub(super) fn open_ordinary_file(
    root: &Path,
    path: &str,
    limit: usize,
) -> std::io::Result<(fs::File, fs::Metadata)> {
    let metadata = guarded_metadata(root, path)?;
    if !metadata.is_file() || reparse(&metadata) {
        return Err(std::io::Error::other("not an ordinary file"));
    }
    if metadata.len() > limit as u64 {
        return Err(std::io::Error::other(format!(
            "file exceeds per-file or remaining byte budget ({limit} bytes)"
        )));
    }
    let (file, _) = open_no_follow(root, path)?;
    if !guarded_metadata(root, path).is_ok_and(|meta| meta.is_file() && !reparse(&meta)) {
        return Err(not_followed());
    }
    Ok((file, metadata))
}

fn not_followed() -> std::io::Error {
    std::io::Error::other("file changed or became a reparse point")
}

/// Proves the opened object itself. The caller proves its directories.
fn open_no_follow(root: &Path, path: &str) -> std::io::Result<(fs::File, fs::Metadata)> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(root.join(path))?;
    let opened = file.metadata()?;
    if !opened.is_file() || reparse(&opened) {
        return Err(not_followed());
    }
    Ok((file, opened))
}

const READERS: usize = 8;
const WINDOW_FILES: usize = 512;
const WINDOW_BYTES: usize = 16 * 1024 * 1024;
const DIRECTORY_BATCH: usize = 32;

/// One pass over sorted `paths` that charges every body to a shared byte
/// budget in path order. Bodies are read ahead in bounded windows, but only
/// `read` reports or refuses a file, so results match a file-by-file pass.
pub(super) struct Reader<'a> {
    root: &'a Path,
    pending: &'a [&'a str],
    ahead: BTreeMap<&'a str, Vec<u8>>,
    pub(super) remaining: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(root: &'a Path, paths: &'a [&'a str]) -> Self {
        Self {
            root,
            pending: paths,
            ahead: BTreeMap::new(),
            remaining: BYTE_LIMIT,
        }
    }

    pub(super) fn read(&mut self, path: &str, notes: &mut Notes) -> Option<Vec<u8>> {
        while self.pending.first().is_some_and(|first| *first <= path) {
            let (window, rest) = self.pending.split_at(self.pending.len().min(WINDOW_FILES));
            self.pending = rest;
            self.ahead = read_ahead(self.root, window);
        }
        match self.ahead.remove(path) {
            Some(bytes) if bytes.len() <= PER_FILE_LIMIT.min(self.remaining) => {
                self.remaining -= bytes.len();
                Some(bytes)
            }
            _ => read(self.root, path, &mut self.remaining, notes),
        }
    }
}

/// Files of one directory share an ancestor check before the first open and
/// after the last read, instead of repeating both for every file. A failed
/// check or an unusual file yields no body and is left to the guarded `read`.
fn read_ahead<'a>(root: &Path, paths: &[&'a str]) -> BTreeMap<&'a str, Vec<u8>> {
    let mut directories = BTreeMap::<&str, Vec<&str>>::new();
    for path in paths {
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        directories.entry(directory).or_default().push(path);
    }
    let batches: Vec<_> = directories
        .iter()
        .flat_map(|(directory, files)| {
            files
                .chunks(DIRECTORY_BATCH)
                .map(move |files| (*directory, files))
        })
        .collect();
    let next = AtomicUsize::new(0);
    let held = AtomicUsize::new(0);
    let read_batches = || {
        let mut bodies = Vec::new();
        while let Some((directory, files)) = batches.get(next.fetch_add(1, Ordering::Relaxed)) {
            if !ordinary_directory(root, directory) {
                continue;
            }
            let start = bodies.len();
            for path in *files {
                let Ok((file, metadata)) = open_no_follow(root, path) else {
                    continue;
                };
                let length = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
                if length > PER_FILE_LIMIT
                    || held.fetch_add(length, Ordering::Relaxed) > WINDOW_BYTES - PER_FILE_LIMIT
                {
                    continue;
                }
                let mut bytes = Vec::with_capacity(length);
                if file
                    .take(PER_FILE_LIMIT as u64 + 1)
                    .read_to_end(&mut bytes)
                    .is_ok()
                {
                    bodies.push((*path, bytes));
                }
            }
            if !ordinary_directory(root, directory) {
                bodies.truncate(start);
            }
        }
        bodies
    };
    let readers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(READERS)
        .min(batches.len());
    std::thread::scope(|scope| {
        // This thread reads too, so a refused spawn costs time, not coverage.
        let helpers: Vec<_> = (1..readers)
            .filter_map(|_| {
                std::thread::Builder::new()
                    .spawn_scoped(scope, read_batches)
                    .ok()
            })
            .collect();
        let mut bodies: BTreeMap<_, _> = read_batches().into_iter().collect();
        for helper in helpers {
            bodies.extend(helper.join().unwrap_or_default());
        }
        bodies
    })
}

pub(super) fn read(root: &Path, path: &str, remaining: &mut usize, notes: &mut Notes) -> Option<Vec<u8>> {
    let result = (|| -> std::io::Result<_> {
        let limit = PER_FILE_LIMIT.min(*remaining);
        let (file, metadata) = open_ordinary_file(root, path, limit)?;
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
        *remaining = remaining.saturating_sub(bytes.len());
        if bytes.len() > limit {
            return Err(std::io::Error::other("file grew beyond the byte budget"));
        }
        Ok(bytes)
    })();
    match result {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            notes.gap(path, &format!("eligible bytes not read: {error}"));
            None
        }
    }
}
