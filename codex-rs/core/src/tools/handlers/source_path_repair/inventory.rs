//! Declared live-reference inventory for native source transitions.
//!
//! The scope is ordinary checkout text files with the extensions/names in
//! `eligible` below, including untracked files, minus the explicitly pruned
//! dependency/build/cache/history trees. Rust name-only diagnostics can be
//! scoped to the common Cargo owner. This is not a language resolver:
//! an unproven spelling is reported, not rewritten. Exact readback describes
//! the observed scope, not a filesystem snapshot or future concurrency guarantee.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use regex::RegexBuilder;
use sha2::Digest;
use sha2::Sha256;

use super::Edit;
use super::Replacement;

const ENTRY_LIMIT: usize = 24_000;
const DEPTH_LIMIT: usize = 48;
const INVENTORY_LIMIT: usize = 8_192;
pub(super) const PER_FILE_LIMIT: usize = 2 * 1024 * 1024;
const BYTE_LIMIT: usize = 128 * 1024 * 1024;
const TRANSITION_LIMIT: usize = 64;
const TOKEN_LIMIT: usize = 1_024;
const MATCH_LIMIT: usize = 8_192;
const DIAGNOSTIC_LIMIT: usize = 48;
const UNRELATED_PROBE_LIMIT: usize = 256;
const EDIT_BYTE_LIMIT: usize = 128 * 1024;

type Hash = [u8; 32];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Path,
    Symbol,
    Default,
}

#[derive(Clone)]
pub(super) struct Transition {
    pub old: String,
    pub new: Option<String>,
    pub kind: Kind,
    /// Identity of a default, never inferred solely from its old value.
    pub default_key: Option<String>,
}

pub(super) struct Scan {
    pub edits: Vec<Edit>,
    pub diagnostics: Vec<String>,
    pub unrelated: Vec<String>,
    pub proven_directories: Vec<Transition>,
    expected: BTreeMap<String, Hash>,
    original: BTreeMap<String, Hash>,
    deleted: BTreeSet<String>,
    complete: bool,
    // None: projected endpoints only. Empty prefix: checkout-wide census.
    inventory_prefix: Option<String>,
}

impl Scan {
    pub(super) fn diagnostic_fingerprint(&self) -> Hash {
        let mut digest = Sha256::new();
        for (path, hash) in &self.expected {
            digest.update((path.len() as u64).to_le_bytes());
            digest.update(path.as_bytes());
            digest.update(hash);
        }
        digest.finalize().into()
    }

    pub(super) fn discard_edits(&mut self) {
        if self.edits.is_empty() {
            return;
        }
        for (path, hash) in std::mem::take(&mut self.original) {
            self.expected.insert(path, hash);
        }
        self.diagnostics.push(format!(
            "automatic repair was not written: {} planned file(s) still need repair",
            self.edits.len()
        ));
        self.edits.clear();
    }

    pub(super) fn verify(&self, root: &Path) -> Vec<String> {
        let mut notes = Notes::default();
        if !self.complete {
            notes.add(
                "pre-patch reference scope was incomplete; readback cannot prove coverage".into(),
            );
        }
        let actual = if let Some(prefix) = &self.inventory_prefix {
            inventory(root, prefix, &mut notes).files
        } else {
            self.expected.keys().cloned().collect()
        };
        let mut remaining = BYTE_LIMIT;
        for path in self.expected.keys() {
            if !actual.contains(path) {
                notes.at(path, "expected eligible file missing after patch");
            }
        }
        for path in actual {
            let Some(expected) = self.expected.get(&path) else {
                notes.at(&path, "unexpected eligible file after patch");
                continue;
            };
            if let Some(bytes) = read(root, &path, &mut remaining, &mut notes)
                && hash(&bytes) != *expected
            {
                notes.at(
                    &path,
                    "post-patch bytes differ from scanned or guarded postimage",
                );
            }
        }
        for path in &self.deleted {
            // Check absence even if an endpoint has since become a directory
            // or reparse point and no longer belongs to the file census.
            match guarded_metadata(root, path) {
                Ok(_) => notes.at(path, "deleted endpoint still exists after patch"),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => notes.at(path, &format!("cannot verify endpoint absence: {error}")),
            }
        }
        notes.finish()
    }
}

#[derive(Default)]
struct Notes {
    entries: Vec<String>,
    overflow: usize,
    incomplete: bool,
}

impl Notes {
    fn add(&mut self, text: String) {
        if self.entries.len() < DIAGNOSTIC_LIMIT {
            self.entries.push(text);
        } else {
            self.overflow += 1;
        }
    }

    fn at(&mut self, path: &str, detail: &str) {
        fn bounded(value: &str) -> String {
            const WIDTH: usize = 300;
            if value.chars().nth(WIDTH).is_none() {
                value.to_owned()
            } else {
                let prefix: String = value.chars().take(WIDTH).collect();
                format!("{prefix}…")
            }
        }
        let path = bounded(path);
        let detail = bounded(detail);
        self.add(format!("{path:?}: {detail}"));
    }

    fn gap(&mut self, path: &str, detail: &str) {
        self.incomplete = true;
        self.at(path, detail);
    }

    fn finish(mut self) -> Vec<String> {
        if self.overflow != 0 {
            self.entries.push(format!(
                "{} additional reference diagnostics omitted (diagnostic limit {})",
                self.overflow, DIAGNOSTIC_LIMIT
            ));
        }
        self.entries
    }
}

fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

fn key(path: &str) -> String {
    path.to_lowercase()
}

/// Case folding is allowed only in an ordinary directory whose child-name
/// policy is known to be case-insensitive. Unknown policy never merges proof.
pub(super) struct CaseKeys<'a> {
    root: &'a Path,
    cache: std::cell::RefCell<BTreeMap<String, bool>>,
}

impl<'a> CaseKeys<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self { root, cache: std::cell::RefCell::new(BTreeMap::new()) }
    }

    fn insensitive(&self, parent: &str) -> bool {
        if let Some(cached) = self.cache.borrow().get(parent).copied() {
            return cached;
        }
        #[cfg(windows)]
        let insensitive = guarded_metadata(self.root, parent).is_ok_and(|meta| {
            meta.is_dir() && !reparse(&meta)
                && codex_file_system::directory_case_sensitive(&self.root.join(parent))
                    .ok().flatten() == Some(false)
        });
        #[cfg(not(windows))]
        let insensitive = false;
        self.cache.borrow_mut().insert(parent.to_owned(), insensitive);
        insensitive
    }

    pub(super) fn path(&self, path: &str) -> String {
        let mut offset: usize = 0;
        let mut key = String::with_capacity(path.len());
        for part in path.split('/') {
            if offset > 0 {
                key.push('/');
            }
            // Do not guess Unicode expansions in a filesystem key.
            if self.insensitive(&path[..offset.saturating_sub(1)]) {
                key.push_str(&part.to_ascii_lowercase());
            } else {
                key.push_str(part);
            }
            offset += part.len() + 1;
        }
        key
    }

    pub(super) fn strip_prefix(&self, path: &str, prefix: &str) -> Option<usize> {
        let mut offset: usize = 0;
        let mut parts = path.split('/');
        for expected in prefix.split('/') {
            let found = parts.next()?;
            if found != expected && !(found.eq_ignore_ascii_case(expected)
                && self.insensitive(&path[..offset.saturating_sub(1)]))
            {
                return None;
            }
            offset += found.len() + 1;
        }
        Some(offset.min(path.len()))
    }

    fn matches_literal(&self, literal: &str, path: &str) -> bool {
        let literal = literal.replace('\\', "/");
        if literal.contains('/') {
            self.strip_prefix(&literal, path) == Some(literal.len())
                && literal.split('/').count() == path.split('/').count()
        } else {
            let (parent, leaf) = path.rsplit_once('/').unwrap_or(("", path));
            literal == leaf || (literal.eq_ignore_ascii_case(leaf) && self.insensitive(parent))
        }
    }
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':', '\0', '\n', '\r', '*', '?', '"', '<', '>', '|'])
        && path.split('/').all(|part| {
            !part.is_empty() && !part.ends_with(['.', ' ']) && part != "." && part != ".."
        })
}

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

pub(super) fn is_historical(path: &str) -> bool {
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

fn pruned(path: &str) -> bool {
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

fn eligible(path: &str) -> bool {
    let path = key(path);
    // Probe contracts identify the old spelling intentionally; they are not
    // live consumers of that path and are checked separately at completion.
    if path == super::completion::MANIFEST {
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

fn reparse(metadata: &fs::Metadata) -> bool {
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

fn guarded_metadata(root: &Path, path: &str) -> std::io::Result<fs::Metadata> {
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

#[derive(Default)]
struct Inventory {
    files: BTreeSet<String>,
    all_entries: BTreeSet<String>,
    directories: BTreeSet<String>,
    ignored: BTreeSet<String>,
}

fn inventory(root: &Path, prefix: &str, notes: &mut Notes) -> Inventory {
    let case = CaseKeys::new(root);
    let mut census = Inventory::default();
    let mut dirs = vec![prefix.to_owned()];
    let mut entries = 0;
    let mut keys = BTreeSet::new();
    while let Some(dir) = dirs.pop() {
        let Ok(metadata) = guarded_metadata(root, &dir) else {
            notes.gap(&dir, "cannot inspect directory");
            continue;
        };
        if !metadata.is_dir() || reparse(&metadata) {
            notes.gap(&dir, "directory is not ordinary; not followed");
            continue;
        }
        let children = match fs::read_dir(root.join(&dir)) {
            Ok(children) => children,
            Err(error) => {
                notes.gap(&dir, &format!("cannot enumerate directory: {error}"));
                continue;
            }
        };
        let mut names = BTreeSet::new();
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
                        names.insert(name);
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
        if !guarded_metadata(root, &dir).is_ok_and(|meta| meta.is_dir() && !reparse(&meta)) {
            notes.gap(&dir, "directory changed while enumerating");
            continue;
        }
        let mut nested = Vec::new();
        for name in names {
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
            let Ok(metadata) = fs::symlink_metadata(root.join(&path)) else {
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

fn open_ordinary_file(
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
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(root.join(path))?;
    let opened = file.metadata()?;
    if !opened.is_file()
        || reparse(&opened)
        || !guarded_metadata(root, path).is_ok_and(|meta| meta.is_file() && !reparse(&meta))
    {
        return Err(std::io::Error::other(
            "file changed or became a reparse point",
        ));
    }
    Ok((file, metadata))
}

fn read(root: &Path, path: &str, remaining: &mut usize, notes: &mut Notes) -> Option<Vec<u8>> {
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

pub(super) fn diagnostic_path(path: &str) -> bool {
    valid_path(path)
}

pub(super) fn diagnostic_read(root: &Path, path: &str, mut limit: usize) -> Option<Vec<u8>> {
    if !valid_path(path) {
        return None;
    }
    read(root, path, &mut limit, &mut Notes::default())
}

pub(super) fn diagnostic_hash(root: &Path, path: &str) -> Option<Hash> {
    diagnostic_read(root, path, PER_FILE_LIMIT).map(|bytes| hash(&bytes))
}


pub(super) const LARGE_JS_IMAGE_LIMIT: usize = 8 * 1024 * 1024;

pub(super) fn is_js_source(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|extension| {
        ["js", "mjs", "cjs"]
            .iter()
            .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    })
}

/// Authenticates an exact managed mutation image without materializing its
/// bytes or raising the per-file budget for inventory and diagnostic scans.
pub(super) fn endpoint_hash(root: &Path, path: &str) -> Option<Hash> {
    if !valid_path(path) {
        return None;
    }
    if !is_js_source(path) {
        return diagnostic_hash(root, path);
    }
    let (file, before) = open_ordinary_file(root, path, LARGE_JS_IMAGE_LIMIT).ok()?;
    let mut reader = (&file).take(LARGE_JS_IMAGE_LIMIT as u64 + 1);
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut count = 0;
    loop {
        let read = reader.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        count += read as u64;
        digest.update(&buffer[..read]);
    }
    let after = file.metadata().ok()?;
    let current = guarded_metadata(root, path).ok()?;
    (current.is_file()
        && !reparse(&current)
        && count == before.len()
        && count == after.len()
        && count == current.len()
        && before.modified().ok()? == after.modified().ok()?
        && before.modified().ok()? == current.modified().ok()?)
        .then(|| digest.finalize().into())
}

pub(super) fn diagnostic_program_hash(path: &Path) -> Option<Hash> {
    const MAX: u64 = 256 * 1024 * 1024;
    let before = fs::symlink_metadata(path).ok()?;
    if !before.is_file() || reparse(&before) || before.len() > MAX {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut digest = Sha256::new();
    let mut reader = (&file).take(MAX + 1);
    let mut buffer = [0; 64 * 1024];
    let mut count = 0;
    loop {
        let read = reader.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        count += read as u64;
        digest.update(&buffer[..read]);
    }
    let after = file.metadata().ok()?;
    (count == before.len() && count == after.len() && before.modified().ok()? == after.modified().ok()?)
        .then(|| digest.finalize().into())
}

fn ordinary_target(root: &Path, path: &str) -> bool {
    valid_path(path) && guarded_metadata(root, path)
        .is_ok_and(|meta| (meta.is_dir() || meta.is_file()) && !reparse(&meta))
}

pub(super) fn path_transition_current(root: &Path, transition: &Transition) -> bool {
    transition.new.as_deref().is_some_and(|new| ordinary_target(root, new))
}

struct RelativeTargets<'a> {
    root: &'a Path,
    case: &'a CaseKeys<'a>,
    projection: BTreeMap<String, &'a Option<String>>,
    checked: BTreeMap<String, bool>,
}

impl RelativeTargets<'_> {
    fn exists(&mut self, target: &str) -> Option<bool> {
        if let Some(&exists) = self.checked.get(target) {
            return Some(exists);
        }
        if self.checked.len() == MATCH_LIMIT {
            return None;
        }
        let exists = self.projection.get(&self.case.path(target)).map_or_else(
            || ordinary_target(self.root, target),
            |value| value.is_some(),
        );
        self.checked.insert(target.to_owned(), exists);
        Some(exists)
    }
}

// Name-only transitions never authorize edits. Limit their lexical search
// to the package (or enclosing Cargo workspace), not unrelated checkouts
// embedded in the same Git tree. Keep all paths checkout-relative so guards,
// leases and post-write verification share the original endpoint identity.
fn rust_symbol_prefix(
    root: &Path,
    projected: &BTreeMap<String, Option<String>>,
) -> Option<String> {
    let mut owner = None;
    for (path, body) in projected {
        if body.is_none() || !valid_path(path) || !path.ends_with(".rs") {
            return None;
        }
        let project = super::rust_cargo_proof::project_root(root, path)?;
        if project == root || !root.join(path).starts_with(&project)
            || owner.as_ref().is_some_and(|prior| prior != &project)
        {
            return None;
        }
        owner = Some(project);
    }
    let owner = owner?;
    let prefix = owner.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
    if !valid_path(&prefix) || prefix.split('/').count() >= DEPTH_LIMIT
        || prefix.match_indices('/').any(|(i, _)| pruned(&key(&prefix[..i])))
        || pruned(&key(&prefix))
    {
        return None;
    }
    // project_root conservatively retains unclassifiable manifest owners
    // for Cargo proof. They cannot justify narrowing a reference census.
    let manifest = diagnostic_read(root, &format!("{prefix}/Cargo.toml"), 32 * 1024)?;
    let manifest = toml::from_str::<toml::Value>(std::str::from_utf8(&manifest).ok()?).ok()?;
    (manifest.get("workspace").is_some_and(toml::Value::is_table)
        || manifest.get("package").is_some_and(|package| {
            package.get("name").is_some_and(toml::Value::is_str) && package.get("workspace").is_none()
        })).then_some(prefix)
}

pub(super) fn scan(
    root: &Path,
    transitions: &[Transition],
    projected: &BTreeMap<String, Option<String>>,
    proven_directories: &[Transition],
) -> Scan {
    let mut notes = Notes::default();
    let mut expected = BTreeMap::new();
    let mut original = BTreeMap::new();
    let mut deleted = BTreeSet::new();
    let mut edits = Vec::new();
    let case = CaseKeys::new(root);
    if transitions.is_empty() {
        return projected_only(projected, &case);
    }
    let mut unrelated = Unrelated::new(root);
    let mut relative_targets = RelativeTargets {
        root, case: &case, projection: projected.iter().map(|(path, text)| (case.path(path), text)).collect(),
        checked: BTreeMap::new(),
    };
    let prefix = if proven_directories.is_empty()
        && transitions.iter().all(|change| change.kind == Kind::Symbol && change.new.is_none())
    {
        rust_symbol_prefix(root, projected).unwrap_or_default()
    } else {
        String::new()
    };
    if !prefix.is_empty() {
        notes.at(&prefix, "Rust name search limited to this Cargo owner; other packages not certified");
    }
    let census = inventory(root, &prefix, &mut notes);
    let paths = directory_transitions(&census, transitions, projected, !notes.incomplete, &case);
    let declared_count = transitions.len();
    let transitions: Vec<_> = transitions
        .iter()
        .map(|item| Transition {
            old: item.old.clone(),
            new: item.new.clone(),
            kind: item.kind,
            default_key: item.default_key.clone(),
        })
        .chain(paths.proven.iter().chain(proven_directories).cloned())
        .collect();
    let mut files = census.files;
    let names: BTreeMap<_, _> = files.iter().map(|path| (case.path(path), path.clone())).collect();
    let mut overlay = BTreeMap::new();
    let mut projected_names = BTreeSet::new();
    for (path, text) in projected {
        if !valid_path(path) {
            notes.gap(path, "projected endpoint is not portable");
        } else if eligible(path) {
            if let Some(previous) = names.get(&case.path(path)) {
                files.remove(previous);
            }
            if text.is_some() {
                if !projected_names.insert(case.path(path)) {
                    notes.gap(path, "case-equivalent projected postimages are ambiguous");
                }
                files.insert(path.clone());
            } else {
                deleted.insert(path.clone());
            }
            overlay.insert(path, text);
        }
    }
    // A case-only move leaves one actual endpoint, not two distinct names.
    deleted.retain(|path| !projected_names.contains(&case.path(path)));
    if files.len() > INVENTORY_LIMIT {
        notes.gap(
            ".",
            "projected eligible file count exceeds the inventory bound",
        );
    }

    let valid = declared_count <= TRANSITION_LIMIT
        && transitions.len() <= TRANSITION_LIMIT * 2
        && transitions.iter().all(|t| {
            !t.old.is_empty()
                && t.old.len() <= TOKEN_LIMIT
                && t.new
                    .as_ref()
                    .is_none_or(|new| !new.is_empty() && new.len() <= TOKEN_LIMIT)
                && t.default_key
                    .as_ref()
                    .is_none_or(|key| key.len() <= TOKEN_LIMIT)
                && (t.kind != Kind::Path
                    || (valid_path(&t.old) && t.new.as_deref().is_none_or(valid_path)))
        });
    if !valid {
        notes.gap(".", "transition inventory exceeds limits or contains an invalid transition; no reference analysis performed");
    }
    let patterns = if valid {
        Patterns::new(&transitions)
            .map_err(|error| {
                notes.gap(
                    ".",
                    &format!("transition matching could not be prepared: {error}"),
                );
            })
            .ok()
    } else {
        None
    };

    let mut remaining = BYTE_LIMIT;
    let mut literals = 0;
    let mut edit_bytes = 0;
    for path in files.into_iter().take(INVENTORY_LIMIT) {
        let overlay_text = overlay.get(&path).and_then(|entry| entry.as_deref());
        let bytes;
        let value = if let Some(text) = overlay_text {
            if text.len() > PER_FILE_LIMIT.min(remaining) {
                notes.gap(
                    &path,
                    "projected postimage exceeds per-file or remaining byte budget",
                );
                continue;
            }
            remaining -= text.len();
            text.as_bytes()
        } else {
            let Some(input) = read(root, &path, &mut remaining, &mut notes) else {
                continue;
            };
            bytes = input;
            bytes.as_slice()
        };
        let before = hash(value);
        expected.insert(path.clone(), before);
        let Ok(source) = std::str::from_utf8(value) else {
            notes.gap(
                &path,
                "eligible bytes are not UTF-8; references not analyzed",
            );
            continue;
        };
        if source.contains('\0') {
            notes.gap(
                &path,
                "eligible file contains NUL bytes; references not analyzed",
            );
            continue;
        }
        let Some(patterns) = &patterns else { continue };
        if patterns.paths.is_none()
            && !patterns
                .symbols
                .as_ref()
                .is_some_and(|matcher| matcher.is_match(source))
            && !patterns
                .defaults
                .as_ref()
                .is_some_and(|matcher| matcher.is_match(source))
        {
            continue;
        }
        let changes = analyze(
            (&path, source),
            (&transitions, &paths.uncertain),
            patterns,
            overlay_text.is_some(),
            &mut relative_targets,
            &mut notes,
            &mut unrelated,
        );
        if changes.is_empty() {
            continue;
        }
        let size: usize = changes
            .iter()
            .map(|(_, change)| change.from.len() + change.to.len())
            .sum();
        if edits.len() == super::FILE_LIMIT
            || literals + changes.len() > super::REPLACEMENT_LIMIT
            || edit_bytes + size > EDIT_BYTE_LIMIT
        {
            notes.gap(
                &path,
                "automatic repair budget exceeded; matching references not rewritten",
            );
            continue;
        }
        let mut after = String::with_capacity(source.len());
        let mut cursor = 0;
        let mut replacements = Vec::new();
        for (range, change) in changes {
            after.push_str(&source[cursor..range.start]);
            after.push_str(&change.to);
            cursor = range.end;
            replacements.push(change);
        }
        after.push_str(&source[cursor..]);
        expected.insert(path.clone(), hash(after.as_bytes()));
        original.insert(path.clone(), before);
        literals += replacements.len();
        edit_bytes += size;
        edits.push(Edit {
            path,
            source_sha256: hex::encode(before),
            changes: replacements,
        });
    }
    let complete = !notes.incomplete;
    Scan {
        edits,
        diagnostics: notes.finish(),
        expected,
        original,
        deleted,
        complete,
        inventory_prefix: Some(prefix),
        unrelated: unrelated.finish(),
        proven_directories: paths.proven,
    }
}

struct Patterns {
    paths: Option<Regex>,
    symbols: Option<Regex>,
    defaults: Option<Regex>,
}

impl Patterns {
    fn new(transitions: &[Transition]) -> Result<Self, regex::Error> {
        fn compile(
            parts: BTreeSet<String>,
            ignore_case: bool,
        ) -> Result<Option<Regex>, regex::Error> {
            if parts.is_empty() {
                return Ok(None);
            }
            let mut parts: Vec<_> = parts.into_iter().collect();
            parts.sort_unstable_by_key(|part| std::cmp::Reverse(part.len()));
            RegexBuilder::new(&parts.join("|"))
                .case_insensitive(ignore_case)
                .size_limit(4 * 1024 * 1024)
                .build()
                .map(Some)
        }
        let mut paths = BTreeSet::new();
        let mut symbols = BTreeSet::new();
        let mut defaults = BTreeSet::new();
        for item in transitions {
            match item.kind {
                Kind::Path => {
                    paths.insert(
                        item.old
                            .split('/')
                            .map(regex::escape)
                            .collect::<Vec<_>>()
                            .join(r"[/\\]"),
                    );
                    let leaf = item.old.rsplit('/').next().unwrap_or(&item.old);
                    paths.insert(regex::escape(leaf));
                }
                Kind::Symbol => {
                    symbols.insert(regex::escape(&item.old));
                    if let Some((_, leaf)) = item.old.rsplit_once("::") {
                        symbols.insert(regex::escape(leaf));
                    }
                }
                Kind::Default => {
                    defaults.insert(regex::escape(&item.old));
                }
            }
        }
        Ok(Self {
            paths: compile(paths, true)?,
            symbols: compile(symbols, false)?,
            defaults: compile(defaults, false)?,
        })
    }
}

#[derive(Clone, Copy)]
enum Base {
    Root,
    Relative,
    Either,
    Unknown,
}

#[derive(Clone)]
struct Reference {
    range: Range<usize>,
    base: Base,
}

fn capture_refs(regex: &Regex, source: &str, base: Base, refs: &mut Vec<Reference>) -> bool {
    for captures in regex.captures_iter(source) {
        if refs.len() == MATCH_LIMIT {
            return false;
        }
        if let Some(value) = captures.iter().skip(1).flatten().next() {
            if matches!(base, Base::Relative) {
                let Some(full) = captures.get(0) else { return false };
                let start = full.start();
                let end = value.start();
                if source[start..end].trim_start().starts_with("//") {
                    continue;
                }
            }
            refs.push(Reference {
                range: value.range(),
                base,
            });
        }
    }
    true
}

fn references(path: &str, source: &str, refs: &mut Vec<Reference>) -> bool {
    static MARKDOWN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?m)(?:\]\([ \t]*|^[ \t]*\[[^\]\r\n]+\]:[ \t]*)(?:<([^>\r\n]+)>|([^ \t\r\n)]+))",
        )
        .unwrap_or_else(|error| panic!("fixed Markdown link pattern: {error:?}"))
    });
    static INLINE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\x60([^\x60\r\n]+)\x60").unwrap_or_else(|error| panic!("fixed inline locator pattern: {error:?}"))
    });
    static INCLUDE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?m)^[^"'\r\n]*\binclude(?:_str|_bytes)?![ \t]*\([ \t]*"([^"\r\n]+)""#)
            .unwrap_or_else(|error| panic!("fixed native source include pattern: {error:?}"))
    });
    static PSSCRIPTROOT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?i)\bJoin-Path[ \t]+\$PSScriptRoot[ \t]+(?:'([^'\r\n]+)'|"([^"\r\n]+)")"#)
            .unwrap_or_else(|error| panic!("fixed PowerShell script-relative path pattern: {error:?}"))
    });
    static CONFIG: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?im)^[ \t{"']*(?:path|file|script|entrypoint|working-directory|default[-_]?path)["']?[ \t]*[:=][ \t]*(?:"([^"\r\n]+)"|'([^'\r\n]+)')"#,
    ).unwrap_or_else(|error| panic!("fixed structured path key pattern: {error:?}"))
    });
    static SHELL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?m)^[ \t]*(?:&[ \t]*|(?:call|source|\.)[ \t]+)(?:"([^"\r\n]+)"|'([^'\r\n]+)'|((?:\.[/\\]|\.\.[/\\])[^ \t\r\n;|&]+))"#,
    ).unwrap_or_else(|error| panic!("fixed invocation pattern: {error:?}"))
    });

    let lower = key(path);
    let ext = lower.rsplit_once('.').map_or("", |(_, suffix)| suffix);
    let docs = is_markdown(&lower);
    if docs
        && (!capture_refs(&MARKDOWN, source, Base::Relative, refs)
            || !capture_refs(&INLINE, source, Base::Root, refs))
    {
        return false;
    }
    if ext == "rs" && !capture_refs(&INCLUDE, source, Base::Relative, refs) {
        return false;
    }
    if matches!(ext, "ps1" | "psm1") && !capture_refs(&PSSCRIPTROOT, source, Base::Relative, refs) {
        return false;
    }
    if matches!(
        ext,
        "ps1" | "psm1" | "bat" | "cmd" | "sh" | "bash" | "zsh" | "fish"
    ) && !capture_refs(&SHELL, source, Base::Unknown, refs)
    {
        return false;
    }
    if matches!(
        ext,
        "toml" | "yaml" | "yml" | "json" | "jsonc" | "ini" | "cfg" | "conf"
    ) {
        let base = if lower.rsplit('/').next() == Some("cargo.toml") {
            Base::Relative
        } else {
            Base::Either
        };
        if !capture_refs(&CONFIG, source, base, refs) {
            return false;
        }
    }
    true
}

fn dirname(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn normalized(base: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').filter(|part| !part.is_empty()).collect();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    valid_path(&joined).then_some(joined)
}


fn replace_prefix(path: &str, offset: usize, new: &str) -> String {
    if offset == path.len() {
        new.to_owned()
    } else {
        format!("{new}/{}", &path[offset..])
    }
}

fn relative(base: &str, path: &str, case: &CaseKeys<'_>) -> String {
    let base_key = case.path(base);
    let path_key = case.path(path);
    let base_len = base.split('/').filter(|part| !part.is_empty()).count();
    let path: Vec<_> = path.split('/').collect();
    let common = base_key.split('/').filter(|part| !part.is_empty())
        .zip(path_key.split('/'))
        .take_while(|(a, b)| a == b)
        .count();
    let parts: Vec<_> = std::iter::repeat_n("..", base_len - common)
        .chain(path[common..].iter().copied())
        .collect();
    if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    }
}

fn best_path<'a>(
    path: &str,
    transitions: &'a [Transition],
    case: &CaseKeys<'_>,
) -> Result<Option<(&'a Transition, usize)>, ()> {
    let mut best: Option<(&Transition, usize)> = None;
    let mut ambiguous = false;
    for item in transitions.iter().filter(|item| item.kind == Kind::Path) {
        let Some(offset) = case.strip_prefix(path, &item.old) else {
            continue;
        };
        if let Some((_, prior)) = best {
            if prior > offset {
                continue;
            }
            if prior == offset {
                ambiguous = true;
                continue;
            }
        }
        best = Some((item, offset));
        ambiguous = false;
    }
    if ambiguous { Err(()) } else { Ok(best) }
}

fn former_consumer(path: &str, transitions: &[Transition], case: &CaseKeys<'_>) -> Result<Option<String>, ()> {
    let mut best: Option<(usize, String)> = None;
    let mut ambiguous = false;
    for item in transitions.iter().filter(|item| item.kind == Kind::Path) {
        let Some(new) = &item.new else { continue };
        let Some(offset) = case.strip_prefix(path, new) else {
            continue;
        };
        if let Some((prior, _)) = &best {
            if *prior > offset {
                continue;
            }
            if *prior == offset {
                ambiguous = true;
                continue;
            }
        }
        best = Some((offset, replace_prefix(path, offset, &item.old)));
        ambiguous = false;
    }
    if ambiguous {
        Err(())
    } else {
        Ok(best
            .map(|(_, previous)| previous)
            .filter(|previous| case.path(dirname(previous)) != case.path(dirname(path))))
    }
}

fn path_part(value: &str) -> Option<&str> {
    if value.is_empty()
        || value.starts_with(['#', '/', '\\'])
        || value.contains(['\0', '$', '%', '?', '*', '"', '\'', '<', '>', '|'])
    {
        return None;
    }
    let mut path = value.split_once('#').map_or(value, |(path, _)| path);
    if let Some((before, after)) = path.split_once(':') {
        if before.len() == 1
            || !after
                .split(':')
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return None;
        }
        path = before;
    }
    (!path.is_empty()).then_some(path)
}

fn spelling(new: &str, old: &str) -> String {
    let mut value = new.to_owned();
    if (old.starts_with("./") || old.starts_with(".\\")) && !value.starts_with('.') {
        value.insert_str(0, "./");
    }
    if old.ends_with(['/', '\\']) && !value.ends_with('/') {
        value.push('/');
    }
    if old.contains('\\') && !old.contains('/') {
        value.replace('/', "\\")
    } else {
        value
    }
}

fn token_boundary(source: &str, range: &Range<usize>, path: bool) -> bool {
    let word = |ch: char| ch.is_alphanumeric() || ch == '_' || (path && ch == '-');
    let before = source[..range.start].chars().next_back();
    let after = source[range.end..].chars().next();
    let extension = path && after == Some('.') && source[range.end + 1..].starts_with(word);
    !before.is_some_and(word) && !after.is_some_and(word) && !extension
}

fn detail(path: &str, source: &str, offset: usize, message: &str, notes: &mut Notes) {
    if notes.entries.len() == DIAGNOSTIC_LIMIT {
        notes.overflow += 1;
        return;
    }
    let line = source.as_bytes()[..offset]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1;
    notes.at(path, &format!("line {line}: {message}"));
}

fn qualified(value: &str) -> bool {
    value.contains("::")
        && value.split("::").all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|ch| ch == '_' || ch.is_alphabetic())
                && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
        })
}

fn is_markdown(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.eq_ignore_ascii_case("readme")
        || name.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                key(ext).as_str(),
                "md" | "mdx" | "markdown" | "rst" | "adoc"
            )
        })
}

struct Unrelated<'a> {
    root: &'a Path,
    missing: BTreeMap<String, bool>,
    overflow: usize,
    notes: Notes,
}

impl<'a> Unrelated<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            missing: BTreeMap::new(),
            overflow: 0,
            notes: Notes::default(),
        }
    }

    fn check(&mut self, path: &str, source: &str, offset: usize, target: &str) {
        // Check only a definitively disjoint structured locator with an old
        // spelling inside it. Ignore arbitrary links and inconclusive errors.
        let lookup = target.to_owned();
        let missing = if let Some(missing) = self.missing.get(&lookup) {
            *missing
        } else if self.missing.len() == UNRELATED_PROBE_LIMIT {
            self.overflow += 1;
            return;
        } else {
            let missing = guarded_metadata(self.root, target)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            self.missing.insert(lookup, missing);
            missing
        };
        if missing {
            detail(
                path,
                source,
                offset,
                &format!("unrelated pre-existing missing target {target:?}"),
                &mut self.notes,
            );
        }
    }

    fn finish(self) -> Vec<String> {
        let mut diagnostics = self.notes.finish();
        if self.overflow != 0 {
            diagnostics.push(format!(
                "{} additional disjoint locator(s) not probed (unrelated probe limit {})",
                self.overflow, UNRELATED_PROBE_LIMIT,
            ));
        }
        diagnostics
    }
}

fn coalesce(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut coalesced: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        if let Some(last) = coalesced.last_mut()
            && last.end >= range.start
        {
            last.end = last.end.max(range.end);
            continue;
        }
        coalesced.push(range);
    }
    coalesced
}

fn default_identity(label: &str) -> Option<String> {
    if !label
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'\t' | b'_' | b'-'))
    {
        return None;
    }
    let mut words = label
        .split([' ', '\t', '_', '-'])
        .filter(|word| !word.is_empty())
        .peekable();
    if words
        .peek()
        .is_some_and(|word| word.eq_ignore_ascii_case("default"))
    {
        words.next();
    }
    let key = words.collect::<Vec<_>>().join(" ").to_ascii_lowercase();
    (!key.is_empty()).then_some(key)
}

fn named_defaults(
    path: &str,
    source: &str,
    transitions: &[Transition],
    projected: bool,
    changes: &mut Vec<(Range<usize>, String)>,
    seen: &mut Vec<Range<usize>>,
    notes: &mut Notes,
) {
    let name = path.rsplit('/').next().unwrap_or(path);
    if !name.eq_ignore_ascii_case("readme")
        && !name
            .rsplit_once('.')
            .is_some_and(|(_, ext)| matches!(key(ext).as_str(), "md" | "mdx" | "markdown"))
    {
        return;
    }
    let mut labels: BTreeMap<(String, &str), Option<&str>> = BTreeMap::new();
    for item in transitions.iter().filter(|item| item.kind == Kind::Default) {
        let Some(identity) = item.default_key.as_deref().and_then(default_identity) else {
            continue;
        };
        let new_value = item.new.as_deref();
        labels
            .entry((identity, &item.old))
            .and_modify(|prior| {
                if *prior != new_value {
                    *prior = None;
                }
            })
            .or_insert(new_value);
    }
    if labels.is_empty() {
        return;
    }

    let mut fence: Option<(u8, usize)> = None;
    let mut html_comment = false;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        let line = line.trim_end_matches(['\r', '\n']);
        if fence.is_none() && (html_comment || line.contains("<!--")) {
            let mut rest = line;
            while let Some((_, next)) = rest.split_once(if html_comment { "-->" } else { "<!--" }) {
                rest = next;
                html_comment = !html_comment;
            }
            continue;
        }
        let content = line.trim_start_matches(' ');
        if line.len() - content.len() <= 3
            && let Some(marker @ (b'\x60' | b'~')) = content.as_bytes().first().copied()
        {
            let run = content.bytes().take_while(|byte| *byte == marker).count();
            if run >= 3 {
                match fence {
                    None => fence = Some((marker, run)),
                    Some((open, length))
                        if open == marker && run >= length && content[run..].trim().is_empty() =>
                    {
                        fence = None
                    }
                    _ => {}
                }
                continue;
            }
        }
        if fence.is_some() {
            continue;
        }
        // A single standalone marker at the beginning of a line is distinct
        // from prose examples or inline values with a coincident spelling.
        let Some((label, rest)) = line.split_once(':') else {
            continue;
        };
        if !label
            .as_bytes()
            .get(..8)
            .is_some_and(|word| word.eq_ignore_ascii_case(b"Default "))
        {
            continue;
        }
        let Some(identity) = default_identity(label) else {
            continue;
        };
        let value = rest.trim();
        let Some(old) = value
            .strip_prefix('\x60')
            .and_then(|value| value.strip_suffix('\x60'))
        else {
            continue;
        };
        if old.contains('\x60') || old.trim() != old {
            continue;
        }
        let Some(Some(new)) = labels.get(&(identity, old)).copied() else {
            continue;
        };
        if new.contains(['\x60', '\n', '\r', '\0']) || new.trim() != new {
            continue;
        }
        let value_start = start + label.len() + 1 + (rest.len() - rest.trim_start().len()) + 1;
        let range = value_start..value_start + old.len();
        if seen.len() == MATCH_LIMIT {
            // Fall back to the scanner's bounded literal diagnostics.
            notes.gap(
                path,
                "named default reference count exceeds analysis budget",
            );
            changes.clear();
            seen.clear();
            return;
        }
        seen.push(range.clone());
        if new == old {
            continue;
        }
        if projected {
            detail(
                path,
                source,
                value_start,
                "submitted postimage still names the old default",
                notes,
            );
        } else {
            changes.push((range, new.to_owned()));
        }
    }
}

fn analyze(
    (path, source): (&str, &str),
    (transitions, uncertain_dirs): (&[Transition], &BTreeSet<String>),
    patterns: &Patterns,
    projected: bool,
    relative_targets: &mut RelativeTargets<'_>,
    notes: &mut Notes,
    unrelated: &mut Unrelated<'_>,
) -> Vec<(Range<usize>, Replacement)> {
    let case = relative_targets.case;
    let former = match former_consumer(path, transitions, case) {
        Ok(former) => former,
        Err(()) => {
            notes.at(
                path,
                "ambiguous moved-consumer origin; relative references not rewritten",
            );
            return Vec::new();
        }
    };
    let mut refs = Vec::new();
    if !references(path, source, &mut refs) {
        notes.gap(path, "structured reference count exceeds analysis budget");
        return Vec::new();
    }

    let mut seen_paths = Vec::new();
    let mut seen_symbols = Vec::new();
    let mut seen_defaults = Vec::new();
    let mut changes = Vec::new();
    if is_markdown(path)
        && patterns
            .defaults
            .as_ref()
            .is_some_and(|pattern| pattern.is_match(source))
    {
        named_defaults(
            path,
            source,
            transitions,
            projected,
            &mut changes,
            &mut seen_defaults,
            notes,
        );
    }
    for reference in refs {
        let value = &source[reference.range.clone()];
        let locator = matches!(reference.base, Base::Root);
        if locator && qualified(value) {
            let mut matching = transitions
                .iter()
                .filter(|item| item.kind == Kind::Symbol && item.old == value);
            if let Some(item) = matching.next() {
                seen_symbols.push(reference.range.clone());
                if let Some(new) = &item.new
                    && qualified(new)
                    && matching.next().is_none()
                    && !projected
                {
                    if new != value {
                        changes.push((reference.range, new.clone()));
                    }
                } else {
                    detail(
                        path,
                        source,
                        reference.range.start,
                        "qualified symbol locator needs manual review",
                        notes,
                    );
                }
            }
            continue;
        }
        let Some(raw) = path_part(value) else {
            continue;
        };
        if raw.contains([' ', '\t']) && !raw.contains(['/', '\\', '.']) {
            continue;
        }
        let range = reference.range.start..reference.range.start + raw.len();
        let old_dir = former.as_deref().map_or_else(|| dirname(path), dirname);
        let relative_path = normalized(old_dir, raw);
        let root_path = normalized("", raw);
        let mut candidates = Vec::new();
        let mut ambiguous = false;
        let mut partial = false;
        for (is_relative, candidate) in [
            (false, root_path.as_deref()),
            (true, relative_path.as_deref()),
        ] {
            let allowed = match reference.base {
                Base::Root => !is_relative,
                Base::Relative => is_relative,
                Base::Either | Base::Unknown => true,
            };
            if !allowed {
                continue;
            }
            let Some(candidate) = candidate else { continue };
            partial |= uncertain_dirs.contains(&case.path(candidate));
            match best_path(candidate, transitions, case) {
                Ok(Some((item, offset))) => candidates.push((is_relative, candidate, item, offset)),
                Ok(None) => {}
                Err(()) => {
                    ambiguous = true;
                    seen_paths.push(range.clone());
                    detail(
                        path,
                        source,
                        range.start,
                        "multiple path transitions match this reference equally",
                        notes,
                    );
                }
            }
        }
        if ambiguous {
            continue;
        }
        if candidates.is_empty() {
            if partial {
                seen_paths.push(range.clone());
                detail(
                    path,
                    source,
                    range.start,
                    "directory reference may be affected by a partial or unproven move",
                    notes,
                );
            } else if former.is_some() && matches!(reference.base, Base::Relative) {
                // Unlike a spelling advisory, a checked relative locator has
                // a concrete obligation at the consumer's new location.
                seen_paths.push(range.clone());
                match normalized(dirname(path), raw).map(|target| relative_targets.exists(&target)) {
                    Some(Some(true)) => {}
                    Some(None) => notes.gap(path, "moved-consumer relative-target read budget exceeded"),
                    _ => detail(path, source, range.start,
                        "relative reference does not resolve from the moved consumer's new location", notes),
                }
            } else if former.is_none() {
                // Only recognized, single-base locators can override textual
                // fallback. In particular a shell invocation's cwd is unknown.
                let target = match reference.base {
                    Base::Root if !raw.contains([' ', '\t']) && raw.contains(['/', '\\', '.']) => {
                        root_path.as_deref()
                    }
                    Base::Relative => relative_path.as_deref(),
                    Base::Either if dirname(path).is_empty() => root_path.as_deref(),
                    _ => None,
                };
                if let Some(target) = target
                    && patterns.paths.as_ref().is_some_and(|pattern| {
                        pattern
                            .find_iter(raw)
                            .any(|candidate| token_boundary(raw, &candidate.range(), true))
                    })
                {
                    seen_paths.push(range.clone());
                    unrelated.check(path, source, range.start, target);
                }
            }
            continue;
        }
        seen_paths.push(range.clone());
        let (is_relative, candidate, item, offset) = candidates[0];
        if candidates.len() > 1 && candidates[1].1 != candidate {
            detail(
                path,
                source,
                range.start,
                "root and consumer-relative interpretations are both affected",
                notes,
            );
            continue;
        }
        if matches!(reference.base, Base::Unknown)
            || (matches!(reference.base, Base::Either) && !dirname(path).is_empty())
            || (locator && !raw.contains(['/', '\\', '.']))
        {
            detail(
                path,
                source,
                range.start,
                "path-like reference has no proven interpretation",
                notes,
            );
            continue;
        }
        let Some(new) = &item.new else {
            detail(
                path,
                source,
                range.start,
                "structured reference targets a removed path",
                notes,
            );
            continue;
        };
        let target = replace_prefix(candidate, offset, new);
        let replacement = if is_relative {
            relative(dirname(path), &target, case)
        } else {
            target
        };
        let replacement = spelling(&replacement, raw);
        if replacement == raw {
            continue;
        }
        if projected {
            detail(
                path,
                source,
                range.start,
                "submitted postimage still references the affected path",
                notes,
            );
        } else {
            changes.push((range, replacement));
        }
    }

    // Catch unstructured spellings without guessing what they resolve to.
    // Use a sorted interval census so occurrences inside a recognized path
    // (including its directory suffix) do not produce duplicate diagnostics.
    let mut count = 0;
    for (kind, matcher, recognized, message) in [
        (
            Kind::Path,
            &patterns.paths,
            seen_paths,
            "path spelling outside a recognized, unambiguous locator",
        ),
        (
            Kind::Symbol,
            &patterns.symbols,
            seen_symbols,
            "symbol spelling is not a unique qualified locator",
        ),
        (
            Kind::Default,
            &patterns.defaults,
            seen_defaults,
            "old default literal; confirm intended behavior",
        ),
    ] {
        let coalesced = coalesce(recognized);
        let Some(matcher) = matcher else { continue };
        for matched in matcher.find_iter(source) {
            count += 1;
            if count > MATCH_LIMIT {
                notes.gap(path, "literal match count exceeds analysis budget");
                return Vec::new();
            }
            let range = matched.range();
            if kind != Kind::Default && !token_boundary(source, &range, kind == Kind::Path) {
                continue;
            }
            if kind == Kind::Path && !transitions.iter().any(|item| {
                item.kind == Kind::Path && case.matches_literal(matched.as_str(), &item.old)
            }) {
                continue;
            }
            let index = coalesced.partition_point(|seen| seen.end <= range.start);
            if coalesced
                .get(index)
                .is_some_and(|seen| seen.start <= range.start && seen.end >= range.end)
            {
                continue;
            }
            detail(path, source, range.start, message, notes);
        }
    }
    guarded_replacements(path, source, changes, notes)
}

fn guarded_replacements(
    path: &str,
    source: &str,
    mut changes: Vec<(Range<usize>, String)>,
    notes: &mut Notes,
) -> Vec<(Range<usize>, Replacement)> {
    changes.sort_unstable_by_key(|(range, _)| (range.start, range.end));
    changes.dedup();
    if changes
        .windows(2)
        .any(|pair| pair[0].0.end > pair[1].0.start)
    {
        notes.at(
            path,
            "overlapping interpretations; no automatic edit to this file",
        );
        return Vec::new();
    }
    if changes.len() > super::REPLACEMENT_LIMIT {
        notes.gap(
            path,
            "references exceed per-file automatic replacement budget",
        );
        return Vec::new();
    }
    // Group replacements by physical line. Match exactly one whole preimage
    // in the original bytes so the native patch never replaces another site.
    let mut groups: BTreeMap<(usize, usize), Vec<_>> = BTreeMap::new();
    for (range, replacement) in changes {
        let start = source[..range.start]
            .rfind('\n')
            .map_or(0, |offset| offset + 1);
        let end = source[range.end..]
            .find('\n')
            .map_or(source.len(), |offset| range.end + offset + 1);
        groups
            .entry((start, end))
            .or_default()
            .push((range, replacement));
    }
    let mut plan = Vec::new();
    for ((start, end), replacements) in groups {
        let from = &source[start..end];
        if from.len() > 4_096 || source.match_indices(from).take(2).count() != 1 {
            detail(
                path,
                source,
                start,
                "reference line has no bounded unique literal preimage",
                notes,
            );
            continue;
        }
        let mut to = String::new();
        let mut cursor = start;
        for (range, replacement) in replacements {
            to.push_str(&source[cursor..range.start]);
            to.push_str(&replacement);
            cursor = range.end;
        }
        to.push_str(&source[cursor..end]);
        plan.push((
            start..end,
            Replacement {
                from: from.into(),
                to,
                count: 1,
            },
        ));
    }
    plan
}

fn projected_only(projected: &BTreeMap<String, Option<String>>, case: &CaseKeys<'_>) -> Scan {
    let mut notes = Notes::default();
    let mut expected = BTreeMap::new();
    let mut deleted = BTreeSet::new();
    let mut present = BTreeSet::new();
    let mut remaining = BYTE_LIMIT;
    for (path, text) in projected {
        if !valid_path(path) {
            notes.gap(path, "projected endpoint is not portable");
        } else if let Some(text) = text {
            if text.len() > PER_FILE_LIMIT.min(remaining) {
                notes.gap(
                    path,
                    "projected postimage exceeds per-file or remaining byte budget",
                );
            } else if !present.insert(case.path(path)) {
                notes.gap(path, "case-equivalent projected endpoints are ambiguous");
            } else {
                remaining -= text.len();
                expected.insert(path.clone(), hash(text.as_bytes()));
            }
        } else {
            deleted.insert(path.clone());
        }
    }
    deleted.retain(|path| !present.contains(&case.path(path)));
    Scan {
        edits: Vec::new(),
        complete: !notes.incomplete,
        diagnostics: notes.finish(),
        expected,
        original: BTreeMap::new(),
        deleted,
        inventory_prefix: None,
        unrelated: Vec::new(),
        proven_directories: Vec::new(),
    }
}

#[derive(Default)]
struct DirectoryTransitions {
    proven: Vec<Transition>,
    uncertain: BTreeSet<String>,
}

fn directory_transitions(
    census: &Inventory,
    transitions: &[Transition],
    projected: &BTreeMap<String, Option<String>>,
    complete: bool,
    case: &CaseKeys<'_>,
) -> DirectoryTransitions {
    let mut result = DirectoryTransitions::default();
    let mut aliases: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut endpoints = BTreeMap::new();
    if transitions.len() > TRANSITION_LIMIT {
        return result;
    }
    for item in transitions.iter().filter(|item| item.kind == Kind::Path) {
        let Some(new) = &item.new else { continue };
        if projected.get(&item.old) != Some(&None)
            || !projected.get(new).is_some_and(Option::is_some)
        {
            continue;
        }
        let mut a = item.old.as_str();
        let mut b = new.as_str();
        let from = case.path(a);
        if endpoints.insert(from.clone(), b.to_owned()).is_some() {
            endpoints.insert(from, String::new()); // Duplicate source evidence is ambiguous.
        }
        while let (Some((ad, leaf)), Some((bd, other))) = (a.rsplit_once('/'), b.rsplit_once('/')) {
            if case.path(ad) == case.path(bd) {
                break;
            }
            result.uncertain.insert(case.path(ad));
            if leaf != other {
                break;
            }
            if aliases.len() >= TRANSITION_LIMIT && !aliases.contains_key(ad) {
                break;
            }
            aliases
                .entry(ad.to_owned())
                .or_default()
                .insert(bd.to_owned());
            (a, b) = (ad, bd);
        }
    }
    for (origin, destinations) in aliases {
        if !complete || destinations.len() != 1 {
            continue;
        }
        let Some(destination) = destinations.into_iter().next() else {
            unreachable!("one destination");
        };
        let old = case.path(&origin);
        let new = case.path(&destination);
        if !census.directories.contains(&old)
            || census.all_entries.contains(&new)
            || new.starts_with(&format!("{old}/"))
        {
            continue;
        }
        let prefix = format!("{old}/");
        let mut has_file = false;
        let all_moving = census
            .all_entries
            .range(prefix.clone()..)
            .take_while(|entry| entry.starts_with(&prefix))
            .all(|entry| {
                if census.ignored.contains(entry) {
                    return false;
                }
                if census.directories.contains(entry) {
                    let child = format!("{entry}/");
                    return census
                        .all_entries
                        .range(child.clone()..)
                        .next()
                        .is_some_and(|path| path.starts_with(&child));
                }
                has_file = true;
                endpoints.get(entry).is_some_and(|target| {
                    let Some(offset) = case.strip_prefix(target, &destination) else { return false; };
                    offset != target.len()
                        && case.path(&replace_prefix(target, offset, &origin)) == *entry
                })
            });
        if all_moving && has_file {
            result.uncertain.remove(&old);
            if !transitions
                .iter()
                .any(|item| item.kind == Kind::Path && case.path(&item.old) == old)
            {
                result.proven.push(Transition {
                    old: origin,
                    new: Some(destination),
                    kind: Kind::Path,
                    default_key: None,
                });
            }
        }
    }
    result
}
