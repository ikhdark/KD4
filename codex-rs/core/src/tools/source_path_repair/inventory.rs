//! Declared live-reference inventory for native source transitions.
//!
//! The scope is ordinary checkout text files with the extensions/names in
//! `filesystem::eligible`, including untracked files, minus the explicitly pruned
//! dependency/build/cache/history trees, checkouts nested inside this one, and
//! git-ignored directories that hold no operation endpoint. Rust name-only
//! diagnostics can be scoped to the common Cargo owner. This is not a language resolver:
//! an unproven spelling is reported, not rewritten. Exact readback describes
//! the observed scope, not a filesystem snapshot or future concurrency guarantee.

mod analysis;
mod case_keys;
mod directory_moves;
mod endpoint_hash;
mod filesystem;
mod notes;
mod references;
mod rust_owner;

use analysis::Unrelated;
use analysis::analyze;
use filesystem::Reader;
use filesystem::eligible;
pub(super) use filesystem::guarded_metadata;
use filesystem::inventory;
use filesystem::pruned;
pub(super) use filesystem::reparse;
pub(super) use filesystem::is_historical;
use references::Patterns;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use sha2::Digest;
use sha2::Sha256;

use super::CoverageGap;
use super::Edit;
pub(super) use case_keys::CaseKeys;
pub(super) use case_keys::diagnostic_path;
pub(super) use endpoint_hash::LARGE_JS_IMAGE_LIMIT;
pub(super) use endpoint_hash::diagnostic_hash;
pub(super) use endpoint_hash::diagnostic_program_hash;
pub(super) use endpoint_hash::diagnostic_read;
pub(super) use endpoint_hash::endpoint_hash;
pub(super) use endpoint_hash::is_js_source;
use case_keys::valid_path;
use directory_moves::directory_transitions;
use directory_moves::replace_prefix;
use notes::Notes;
use notes::advisory_detail;
use notes::detail;

const ENTRY_LIMIT: usize = 24_000;
const DEPTH_LIMIT: usize = 48;
const INVENTORY_LIMIT: usize = 8_192;
/// Bounds the durable scope record. Further ignored trees are searched.
const IGNORED_TREE_LIMIT: usize = 256;
pub(super) const PER_FILE_LIMIT: usize = 2 * 1024 * 1024;
const BYTE_LIMIT: usize = 128 * 1024 * 1024;
pub(super) const TRANSITION_LIMIT: usize = 64;
const TOKEN_LIMIT: usize = 1_024;
const MATCH_LIMIT: usize = 8_192;
const UNRELATED_PROBE_LIMIT: usize = 256;
const EDIT_BYTE_LIMIT: usize = 128 * 1024;

type Hash = [u8; 32];

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RepairBudgetLimit {
    Files,
    Literals,
    Bytes,
    ReferencesPerFile,
}

impl RepairBudgetLimit {
    pub(super) fn diagnostic(self) -> &'static str {
        match self {
            Self::Files | Self::Literals | Self::Bytes =>
                "automatic repair budget exceeded; matching references not rewritten",
            Self::ReferencesPerFile => "references exceed per-file automatic replacement budget",
        }
    }
}

#[derive(serde::Serialize)]
pub(super) struct SkippedRepair {
    pub(super) path: String,
    limit: RepairBudgetLimit,
}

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

impl Transition {
    pub(super) fn name_only(&self) -> bool {
        self.kind == Kind::Symbol && self.new.is_none()
    }
}

pub(super) const GENERATED_RESULTS: &str = "KD4binarybench/astra-high/results/kd4";

/// The same operation scope governs projection, guarded readback and
/// settlement. Legacy records retain their original unpruned census.
#[derive(Clone, Default, serde::Deserialize, serde::Serialize)]
pub(super) struct SourceScope {
    pub(super) prune_results: bool,
    pub(super) large_js: BTreeSet<String>,
    /// Recompute the same bounded name census on current manifest metadata.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    rust_inputs: BTreeSet<String>,
    /// Census only what this checkout owns: skip nested checkouts, and use the
    /// budget that frees for whole JS bundles. Older records keep their rules.
    #[serde(default)]
    pub(super) checkout_census: bool,
    /// Git-ignored directories left out of every census of this operation, so
    /// a later ignore-file edit cannot look like a changed source inventory.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    ignored_trees: BTreeSet<String>,
}

impl SourceScope {
    /// Leave out ignored directories unless they hold an operation endpoint.
    pub(super) fn exclude_ignored(
        &mut self, root: &Path, directories: Vec<String>, projected: &BTreeMap<String, Option<String>>,
    ) {
        let case = CaseKeys::new(root);
        self.ignored_trees = directories.into_iter()
            .filter(|tree| valid_path(tree) && !pruned(&key(tree))
                && !projected.keys().any(|endpoint| case.strip_prefix(endpoint, tree).is_some()))
            .take(IGNORED_TREE_LIMIT)
            .collect();
    }

    pub(super) fn legacy(&self) -> bool {
        !self.prune_results && self.large_js.is_empty() && self.rust_inputs.is_empty()
            && !self.checkout_census && self.ignored_trees.is_empty()
    }

    pub(super) fn image_limit(&self, path: &str) -> usize {
        if (self.checkout_census || self.large_js.contains(path)) && is_js_source(path) {
            LARGE_JS_IMAGE_LIMIT
        } else {
            PER_FILE_LIMIT
        }
    }
}

pub(super) struct Scan {
    pub edits: Vec<Edit>,
    pub(super) skipped_repairs: Vec<SkippedRepair>,
    pub diagnostics: Vec<String>,
    pub(super) unresolved: bool,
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

fn hash(bytes: &[u8]) -> Hash {
    Sha256::digest(bytes).into()
}

fn key(path: &str) -> String {
    path.to_lowercase()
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
    let mut rust_inputs = scope.rust_inputs.clone();
    let prefix = if proven_directories.is_empty()
        && transitions.iter().all(Transition::name_only)
    {
        if !projected.is_empty() && projected.values().all(Option::is_some) {
            rust_inputs = projected.keys().cloned().collect();
        }
        rust_owner::prefix(root, &rust_inputs).unwrap_or_default()
    } else {
        String::new()
    };
    if !prefix.is_empty() {
        notes.notice(&prefix, "Rust name search limited to this manifest owner; other packages not certified");
    } else {
        rust_inputs.clear();
    }
    let left_out: Vec<_> = scope.ignored_trees.iter().map(String::as_str)
        .filter(|tree| Path::new(tree).starts_with(&prefix)).collect();
    // Say so once, with the patch. Settlement rescans without projections.
    if !left_out.is_empty() && !projected.is_empty() {
        notes.notice(".", &format!("git-ignored directories not searched: {}", left_out.join(", ")));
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
        let limit = if edits.len() == super::FILE_LIMIT {
            Some(RepairBudgetLimit::Files)
        } else if literals + changes.len() > super::REPLACEMENT_LIMIT {
            Some(RepairBudgetLimit::Literals)
        } else if edit_bytes + size > EDIT_BYTE_LIMIT {
            Some(RepairBudgetLimit::Bytes)
        } else {
            None
        };
        if let Some(limit) = limit {
            notes.skip_repair(&path, limit);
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
        skipped_repairs: std::mem::take(&mut notes.skipped_repairs),
        unresolved: notes.unresolved,
        diagnostics: notes.finish(),
        expected,
        original,
        deleted,
        gap,
        scope: SourceScope { rust_inputs, ..scope.clone() },
        membership_complete,
        inventory_prefix: Some(prefix),
        unrelated: unrelated.finish(),
        proven_directories: paths.proven,
    }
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
        skipped_repairs: Vec::new(),
        gap: notes.gap.take(),
        scope: scope.clone(),
        membership_complete: false,
        unresolved: notes.unresolved,
        diagnostics: notes.finish(),
        expected,
        original: BTreeMap::new(),
        deleted,
        inventory_prefix: None,
        unrelated: Vec::new(),
        proven_directories: Vec::new(),
    }
}
