//! Declared live-reference inventory for native source transitions.
//!
//! The scope is ordinary checkout text files with the extensions/names in
//! `filesystem::eligible`, including untracked files, minus the explicitly pruned
//! dependency/build/cache/history trees. Rust name-only diagnostics can be
//! scoped to the common Cargo owner. This is not a language resolver:
//! an unproven spelling is reported, not rewritten. Exact readback describes
//! the observed scope, not a filesystem snapshot or future concurrency guarantee.

mod analysis;
mod filesystem;
mod references;

use analysis::Unrelated;
use analysis::analyze;
use filesystem::Inventory;
use filesystem::Reader;
use filesystem::eligible;
pub(super) use filesystem::guarded_metadata;
use filesystem::inventory;
use filesystem::pruned;
use filesystem::read;
pub(super) use filesystem::reparse;
pub(super) use filesystem::is_historical;
use references::Patterns;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::Path;

use sha2::Digest;
use sha2::Sha256;

use super::CoverageGap;
use super::Edit;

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

pub(super) const GENERATED_RESULTS: &str = "KD4binarybench/astra-high/results/kd4";

/// The same operation scope governs projection, guarded readback and
/// settlement. Legacy records retain their original unpruned census.
#[derive(Clone, Default, serde::Deserialize, serde::Serialize)]
pub(super) struct SourceScope {
    pub(super) prune_results: bool,
    pub(super) large_js: BTreeSet<String>,
}

impl SourceScope {
    pub(super) fn legacy(&self) -> bool {
        !self.prune_results && self.large_js.is_empty()
    }

    pub(super) fn image_limit(&self, path: &str) -> usize {
        if self.large_js.contains(path) && is_js_source(path) {
            LARGE_JS_IMAGE_LIMIT
        } else {
            PER_FILE_LIMIT
        }
    }
}

pub(super) struct Scan {
    pub edits: Vec<Edit>,
    pub diagnostics: Vec<String>,
    pub unrelated: Vec<String>,
    pub proven_directories: Vec<Transition>,
    expected: BTreeMap<String, Hash>,
    original: BTreeMap<String, Hash>,
    deleted: BTreeSet<String>,
    pub(super) gap: Option<CoverageGap>,
    pub(super) scope: SourceScope,
    // Enumeration can succeed even if content or reference analysis did not.
    membership_complete: bool,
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
        if self.gap.is_some() {
            notes.add(
                "pre-patch reference scope was incomplete; readback cannot prove coverage".into(),
            );
        }
        let actual = self.inventory_prefix.as_ref().map(|prefix| {
            inventory(root, prefix, &CaseKeys::new(root), &self.scope, &mut notes).files
        });
        let enumerated = notes.gap.is_none();
        let paths: Vec<_> = self.expected.keys().map(|path| {
            let length = actual.as_ref().and_then(|files| files.get(path)).copied().flatten();
            (path.as_str(), length)
        }).collect();
        let mut reader = Reader::new(root, &paths, &self.scope);
        for (path, expected) in &self.expected {
            // A bounded walk can stop before a guarded endpoint. Verify it
            // directly under the same ordinary-file and byte limits.
            if enumerated && actual.as_ref().is_some_and(|files| !files.contains_key(path)) {
                notes.at(path, "expected eligible file missing after patch");
                continue;
            }
            if let Some(bytes) = reader.read(path, &mut notes)
                && hash(&bytes) != *expected
            {
                notes.at(
                    path,
                    "post-patch bytes differ from scanned or guarded postimage",
                );
            }
        }
        for (path, _) in actual.into_iter().flatten() {
            if self.expected.contains_key(&path) {
                continue;
            }
            let detail = if !self.membership_complete {
                "eligible file observed after patch; no verified baseline or projected hash"
            } else {
                "unexpected eligible file after patch"
            };
            notes.at(&path, detail);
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
    gap: Option<CoverageGap>,
}

impl Notes {
    fn valid_projection(&mut self, path: &str) -> bool {
        if valid_path(path) {
            return true;
        }
        self.gap(path, "projected endpoint is not portable");
        false
    }

    fn within_projection_budget(
        &mut self, path: &str, text: &str, remaining: usize, scope: &SourceScope,
    ) -> bool {
        if text.len() <= scope.image_limit(path).min(remaining) {
            return true;
        }
        self.gap(path, "projected postimage exceeds per-file or remaining byte budget");
        false
    }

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
        // This survives diagnostic sampling and name-only transition filtering.
        self.gap.get_or_insert_with(|| CoverageGap::new(detail));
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
        let insensitive = (parent.is_empty() || valid_path(parent))
            && codex_file_system::PinnedDirectory::open(&self.root.join(parent))
                .and_then(|directory| directory.case_sensitive())
                .ok().flatten() == Some(false);
        self.cache.borrow_mut().insert(parent.to_owned(), insensitive);
        insensitive
    }

    fn observe_ordinary(&self, directory: &str, pinned: &codex_file_system::PinnedDirectory) {
        self.cache
            .borrow_mut()
            .entry(directory.to_owned())
            .or_insert_with(|| pinned.case_sensitive().ok().flatten() == Some(false));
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

pub(super) fn diagnostic_path(path: &str) -> bool {
    valid_path(path)
}

pub(super) fn diagnostic_read(root: &Path, path: &str, mut limit: usize) -> Option<Vec<u8>> {
    if !valid_path(path) {
        return None;
    }
    read(root, path, &mut limit, PER_FILE_LIMIT, &mut Notes::default())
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
    let (file, before) = codex_file_system::open_guarded_file_no_follow(&root.join(path)).ok()?;
    if before.len() > LARGE_JS_IMAGE_LIMIT as u64 {
        return None;
    }
    let digest = stable_open_file_hash(&file, &before, LARGE_JS_IMAGE_LIMIT as u64)?;
    // An endpoint must still be the same ordinary path, not just a stable handle.
    let current = guarded_metadata(root, path).ok()?;
    (current.is_file()
        && !reparse(&current)
        && before.len() == current.len()
        && before.modified().ok()? == current.modified().ok()?)
        .then_some(digest)
}

pub(super) fn diagnostic_program_hash(path: &Path) -> Option<Hash> {
    const MAX: u64 = 256 * 1024 * 1024;
    let before = fs::symlink_metadata(path).ok()?;
    if !before.is_file() || reparse(&before) || before.len() > MAX {
        return None;
    }
    stable_open_file_hash(&fs::File::open(path).ok()?, &before, MAX)
}

// Both callers bound the preimage before hashing. Read one byte past the
// limit to reject growth, then compare against the opened file as well.
fn stable_open_file_hash(file: &fs::File, before: &fs::Metadata, limit: u64) -> Option<Hash> {
    let mut reader = file.take(limit + 1);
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
    scope: &SourceScope,
) -> Scan {
    let mut notes = Notes::default();
    let mut expected = BTreeMap::new();
    let mut original = BTreeMap::new();
    let mut deleted = BTreeSet::new();
    let mut edits = Vec::new();
    let case = CaseKeys::new(root);
    if transitions.is_empty() {
        return projected_only(projected, &case, scope);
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
    let census = inventory(root, &prefix, &case, scope, &mut notes);
    let census_complete = notes.gap.is_none();
    let paths = directory_transitions(&census, transitions, projected, census_complete, &case);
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
    let names: BTreeMap<_, _> = files.keys().map(|path| (case.path(path), path.clone())).collect();
    let mut overlay = BTreeMap::new();
    let mut projected_names = BTreeSet::new();
    for (path, text) in projected {
        if !notes.valid_projection(path) {
            continue;
        }
        if eligible(path) {
            if let Some(previous) = names.get(&case.path(path)) {
                files.remove(previous);
            }
            if text.is_some() {
                if !projected_names.insert(case.path(path)) {
                    notes.gap(path, "case-equivalent projected postimages are ambiguous");
                }
                files.insert(path.clone(), None);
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

    let mut literals = 0;
    let mut edit_bytes = 0;
    let eligible_count = files.len();
    let projected_text = |path: &String| overlay.get(path).and_then(|entry| entry.as_deref());
    let read_paths: Vec<_> = files
        .iter()
        .take(INVENTORY_LIMIT)
        .map(|(path, length)| (path.as_str(), *length))
        .collect();
    let mut reader = Reader::new(root, &read_paths, scope);
    for path in files.keys().take(INVENTORY_LIMIT).cloned() {
        let overlay_text = projected_text(&path);
        let bytes;
        let value = if let Some(text) = overlay_text {
            if !notes.within_projection_budget(&path, text, reader.remaining, scope) {
                continue;
            }
            reader.remaining -= text.len();
            text.as_bytes()
        } else {
            let Some(input) = reader.read(&path, &mut notes) else {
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
    let gap = notes.gap.take();
    let membership_complete = census_complete && expected.len() == eligible_count;
    Scan {
        edits,
        diagnostics: notes.finish(),
        expected,
        original,
        deleted,
        gap,
        scope: scope.clone(),
        membership_complete,
        inventory_prefix: Some(prefix),
        unrelated: unrelated.finish(),
        proven_directories: paths.proven,
    }
}

fn replace_prefix(path: &str, offset: usize, new: &str) -> String {
    if offset == path.len() {
        new.to_owned()
    } else {
        format!("{new}/{}", &path[offset..])
    }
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

fn projected_only(
    projected: &BTreeMap<String, Option<String>>, case: &CaseKeys<'_>, scope: &SourceScope,
) -> Scan {
    let mut notes = Notes::default();
    let mut expected = BTreeMap::new();
    let mut deleted = BTreeSet::new();
    let mut present = BTreeSet::new();
    let mut remaining = BYTE_LIMIT;
    for (path, text) in projected {
        if !notes.valid_projection(path) {
            continue;
        }
        if let Some(text) = text {
            if !notes.within_projection_budget(path, text, remaining, scope) {
                continue;
            }
            if !present.insert(case.path(path)) {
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
        gap: notes.gap.take(),
        scope: scope.clone(),
        membership_complete: false,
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
