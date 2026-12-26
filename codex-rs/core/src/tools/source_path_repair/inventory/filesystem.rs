use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use codex_file_system::PinnedDirectory;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use super::BYTE_LIMIT;
use super::CaseKeys;
use super::DEPTH_LIMIT;
use super::ENTRY_LIMIT;
use super::INVENTORY_LIMIT;
use super::Notes;
use super::SourceScope;
use super::key;
use super::valid_path;

const NON_PORTABLE_PATH: &str = "non-portable inventory path";
const BYTES_NOT_READ: &str = "eligible bytes not read:";
const INVENTORY_CUT_SHORT: &str = "reached; remaining inventory not enumerated";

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
    use std::os::windows::fs::MetadataExt;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(in crate::tools::source_path_repair) fn guarded_metadata(
    root: &Path,
    path: &str,
) -> io::Result<fs::Metadata> {
    if !valid_path(path) {
        return Err(io::Error::other(NON_PORTABLE_PATH));
    }
    // A missing checkout or a failed admission is not proof of absence.
    let checkout = PinnedDirectory::open(root).map_err(io::Error::other)?;
    checkout.metadata(Path::new(path))
}

#[derive(Default)]
pub(super) struct Inventory {
    // Enumeration lengths are read-ahead reservations, never evidence that
    // an opened body fits. Projected entries have no on-disk reservation.
    pub(super) files: BTreeMap<String, Option<u64>>,
    pub(super) all_entries: BTreeSet<String>,
    pub(super) directories: BTreeSet<String>,
    pub(super) ignored: BTreeSet<String>,
}

pub(super) fn inventory(
    root: &Path,
    prefix: &str,
    case: &CaseKeys<'_>,
    scope: &SourceScope,
    notes: &mut Notes,
) -> Inventory {
    let mut census = Inventory::default();
    let mut dirs = vec![prefix.to_owned()];
    let mut entries = 0;
    let mut keys = BTreeSet::new();
    while let Some(dir) = dirs.pop() {
        let mut names = BTreeMap::new();
        let mut exhausted = false;
        let listed = (|| -> io::Result<()> {
            let pinned = PinnedDirectory::open(&root.join(&dir))?;
            let listing = pinned.open_listing()?;
            codex_file_system::visit_directory_entries(
                &listing,
                || Ok(()),
                |name, info| {
                    if entries == ENTRY_LIMIT {
                        notes.gap(&dir, &format!("directory-entry limit {ENTRY_LIMIT} {INVENTORY_CUT_SHORT}"));
                        exhausted = true;
                        return Ok(false);
                    }
                    entries += 1;
                    match name.into_string() {
                        Ok(name) => {
                            names.insert(name, (info.FileAttributes, info.EndOfFile as u64));
                        }
                        Err(_) => notes.gap(&dir, "non-Unicode name not inspected"),
                    }
                    Ok(true)
                },
            )?;
            pinned.validate()?;
            case.observe_ordinary(&dir, &pinned);
            Ok(())
        })();
        if let Err(error) = listed {
            notes.gap(&dir, &format!("cannot enumerate directory: {error}"));
            if exhausted {
                break;
            }
            continue;
        }
        // Another checkout owns the files below its own marker, as it does for
        // patch endpoints. Neither its references nor its size belong here.
        if scope.checkout_census && dir != prefix && names.keys().any(|name| name.eq_ignore_ascii_case(".git")) {
            let normalized = case.path(&dir);
            census.directories.remove(&normalized);
            census.ignored.insert(normalized);
            if exhausted {
                break;
            }
            continue;
        }
        let mut nested = Vec::new();
        for (name, (attributes, length)) in names {
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            let normalized = case.path(&path);
            census.all_entries.insert(normalized.clone());
            if pruned(&key(&path))
                || (scope.prune_results && attributes & FILE_ATTRIBUTE_DIRECTORY != 0
                    && case.strip_prefix(&path, super::GENERATED_RESULTS) == Some(path.len()))
            {
                census.ignored.insert(normalized);
                continue;
            }
            if !valid_path(&path) {
                notes.gap(&path, NON_PORTABLE_PATH);
                continue;
            }
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                notes.gap(
                    &path,
                    "reparse point not followed; reference coverage unknown",
                );
            } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                if scope.ignored_trees.contains(&path) {
                    census.ignored.insert(normalized);
                    continue;
                }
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
                if census.files.len() == INVENTORY_LIMIT {
                    notes.gap(&path, &format!("eligible-file limit {INVENTORY_LIMIT} {INVENTORY_CUT_SHORT}"));
                    return census;
                } else if !keys.insert(normalized) {
                    notes.gap(&path, "ambiguous case-equivalent inventory name");
                } else {
                    census.files.insert(path, Some(length));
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

fn split_path(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn open_ordinary_file(
    directory: &PinnedDirectory,
    name: &str,
    limit: usize,
) -> io::Result<(fs::File, fs::Metadata)> {
    let (file, opened) = directory.open_file(name.as_ref())?;
    if opened.len() > limit as u64 {
        return Err(io::Error::other(format!(
            "file exceeds per-file, remaining or reserved byte budget ({limit} bytes)"
        )));
    }
    Ok((file, opened))
}

/// Failed or unstable reads still count their transferred bytes. No retry
/// may spend those bytes again or bypass an earlier allocation in the window.
struct Body {
    charged: usize,
    result: io::Result<Vec<u8>>,
}

impl Body {
    fn read(directory: &PinnedDirectory, name: &str, limit: usize) -> Self {
        let mut charged = 0;
        let result = (|| {
            let (file, opened) = open_ordinary_file(directory, name, limit)?;
            let mut bytes = vec![0; opened.len() as usize];
            let mut source = (&file).take(opened.len());
            let read = source.read_exact(&mut bytes);
            charged = bytes.len() - source.limit() as usize;
            read?;
            let after = file.metadata()?;
            if charged as u64 != opened.len()
                || after.len() != opened.len()
                || reparse(&after)
                || !after.is_file()
                || after.modified()? != opened.modified()?
            {
                return Err(io::Error::other("file changed while reading"));
            }
            Ok(bytes)
        })();
        Self { charged, result }
    }

    fn finish(self, path: &str, remaining: &mut usize, notes: &mut Notes) -> Option<Vec<u8>> {
        *remaining -= self.charged;
        match self.result {
            Ok(bytes) => Some(bytes),
            Err(error) => {
                notes.gap(path, &format!("{BYTES_NOT_READ} {error}"));
                None
            }
        }
    }
}

const READERS: usize = 8;
const WINDOW_FILES: usize = 512;
const WINDOW_BYTES: usize = 16 * 1024 * 1024;
const DIRECTORY_BATCH: usize = 32;

/// Reserve a contiguous prefix in path order *before* parallel acquisition.
/// A projected or unenumerated endpoint is a barrier: handle it in order
/// before admitting more bytes against the shared scan budget.
pub(super) struct Reader<'a> {
    root: &'a Path,
    scope: &'a SourceScope,
    pending: &'a [(&'a str, Option<u64>)],
    ahead: BTreeMap<&'a str, Body>,
    pub(super) remaining: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(
        root: &'a Path, paths: &'a [(&'a str, Option<u64>)], scope: &'a SourceScope,
    ) -> Self {
        Self {
            root,
            scope,
            pending: paths,
            ahead: BTreeMap::new(),
            remaining: BYTE_LIMIT,
        }
    }

    pub(super) fn read(&mut self, path: &str, notes: &mut Notes) -> Option<Vec<u8>> {
        if self.ahead.is_empty() {
            // The caller handles projections and known-missing files directly.
            while self.pending.first().is_some_and(|(next, _)| *next < path) {
                self.pending = &self.pending[1..];
            }
            let mut available = self.remaining.min(WINDOW_BYTES);
            let mut window = Vec::new();
            while let Some((&(next, Some(length)), rest)) = self.pending.split_first() {
                if window.len() == WINDOW_FILES || length > available.min(self.scope.image_limit(next)) as u64 {
                    break;
                }
                window.push((next, length as usize));
                available -= length as usize;
                self.pending = rest;
            }
            if window.is_empty() {
                return read(self.root, path, &mut self.remaining, self.scope.image_limit(path), notes);
            }
            self.ahead = read_ahead(self.root, &window);
        }
        let Some(body) = self.ahead.remove(path) else {
            notes.gap(path, "reserved file missing from read-ahead window");
            return None;
        };
        body.finish(path, &mut self.remaining, notes)
    }
}

/// Keep each directory pinned across its batch. All child opens are
/// handle-relative, even if an ancestor changes in place between checks.
fn read_ahead<'a>(root: &Path, paths: &[(&'a str, usize)]) -> BTreeMap<&'a str, Body> {
    let mut directories = BTreeMap::<&str, Vec<(&str, usize)>>::new();
    for &(path, length) in paths {
        directories.entry(split_path(path).0).or_default().push((path, length));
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
    let read_batches = || {
        let mut bodies = Vec::new();
        while let Some((directory, files)) = batches.get(next.fetch_add(1, Ordering::Relaxed)) {
            let pinned = PinnedDirectory::open(&root.join(directory));
            let start = bodies.len();
            for &(path, length) in *files {
                let body = match &pinned {
                    Ok(pinned) => Body::read(pinned, split_path(path).1, length),
                    Err(error) => Body { charged: 0, result: Err(io::Error::other(error.to_string())) },
                };
                bodies.push((path, body));
            }
            if let Ok(pinned) = pinned
                && let Err(error) = pinned.validate()
            {
                for (_, body) in &mut bodies[start..] {
                    body.result = Err(io::Error::other(error.to_string()));
                }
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
        // A panicked helper may already have read some of its files. Charge
        // their full reservations rather than retrying or losing the pass.
        if bodies.len() != paths.len() {
            for &(path, length) in paths {
                bodies.entry(path).or_insert_with(|| Body {
                    charged: length,
                    result: Err(io::Error::other("read-ahead worker failed")),
                });
            }
        }
        bodies
    })
}

pub(super) fn read(
    root: &Path, path: &str, remaining: &mut usize, file_limit: usize, notes: &mut Notes,
) -> Option<Vec<u8>> {
    let (directory, name) = split_path(path);
    let pinned = match PinnedDirectory::open(&root.join(directory)) {
        Ok(pinned) => pinned,
        Err(error) => {
            notes.gap(path, &format!("{BYTES_NOT_READ} {error}"));
            return None;
        }
    };
    let mut body = Body::read(&pinned, name, file_limit.min(*remaining));
    if let Err(error) = pinned.validate() {
        body.result = Err(error);
    }
    body.finish(path, remaining, notes)
}
