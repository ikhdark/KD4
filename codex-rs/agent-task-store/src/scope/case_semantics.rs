//! Owns whether two path spellings name the same entry under each directory's lookup policy.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use crate::StoreResult;
use super::RepoScope;
use super::is_descendant;
use super::is_scratch;

/// Whether lookups in a directory resolve spellings that differ only by case
/// to the same entry. Observed from the filesystem rather than the platform:
/// Windows enables case sensitivity per directory.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ScopeCaseSemantics {
    /// Lookups distinguish case.
    Exact,
    IgnoresCase,
    /// Unknown policy must not turn a possible writer collision into disjointness.
    #[default]
    Unknown,
}

/// Case semantics observed for an admission candidate's scopes before its
/// transaction opens, so admission never holds the database while it waits
/// on the filesystem.
#[derive(Clone, Debug, Default)]
pub(crate) struct CandidateScopeCase {
    read: Vec<Vec<ScopeCaseSemantics>>,
    write: Vec<Vec<ScopeCaseSemantics>>,
}

impl CandidateScopeCase {
    pub(crate) fn observe(
        repo_root: &Path,
        read_scope: &[RepoScope],
        write_scope: &[RepoScope],
    ) -> Self {
        let Ok(mut observer) = CaseObserver::new(repo_root) else {
            // Missing observations use conservative per-component comparison.
            return Self::default();
        };
        Self {
            read: observer.scopes(read_scope),
            write: observer.scopes(write_scope),
        }
    }

    pub(crate) fn read(&self, index: usize) -> &[ScopeCaseSemantics] {
        self.read.get(index).map(Vec::as_slice).unwrap_or_default()
    }

    pub(crate) fn write(&self, index: usize) -> &[ScopeCaseSemantics] {
        self.write.get(index).map(Vec::as_slice).unwrap_or_default()
    }
}

/// Overlap between a persisted scope and an admission candidate under the
/// case semantics observed for the candidate. Normalization keeps the declared
/// spelling of components that did not exist yet, so a persisted scope can
/// differ from a candidate alias by case alone. Aliases share directories, so
/// the candidate's observation governs both spellings.
pub(crate) fn scopes_overlap_observed(
    existing: &RepoScope,
    candidate: &RepoScope,
    semantics: &[ScopeCaseSemantics],
) -> bool {
    // A scope around the disposable folder does not own what lies in it.
    if is_scratch(&existing.path) != is_scratch(&candidate.path) {
        return false;
    }
    if existing.overlaps(candidate) {
        return true;
    }
    let existing_key = component_comparison_key(&existing.path, semantics);
    let candidate_key = component_comparison_key(&candidate.path, semantics);
    existing_key == candidate_key
        || existing.recursive && is_descendant(&existing_key, &candidate_key)
        || candidate.recursive && is_descendant(&candidate_key, &existing_key)
}

/// Deduplication keys for normalized repository paths, in input order.
///
/// Normalization resolves existing aliases to the filesystem's spelling, so
/// only spellings that still differ by case alone can name one entry: a path
/// that does not exist yet, or one created after it was declared. Those keys
/// compare each component using its own parent directory's lookup policy.
/// Keys compare paths; persist the normalized paths themselves.
pub fn repo_path_identity_keys(repo_root: &Path, paths: &[String]) -> StoreResult<Vec<String>> {
    path_identity_keys(repo_root, paths, true)
}

/// Ownership requires positive evidence of an alias; an unknown case policy
/// does not turn a different spelling into another actor's write.
pub(crate) fn ownership_path_identity_keys(repo_root: &Path, paths: &[String]) -> StoreResult<Vec<String>> {
    path_identity_keys(repo_root, paths, false)
}

fn path_identity_keys(repo_root: &Path, paths: &[String], unknown_aliases: bool)
    -> StoreResult<Vec<String>>
{
    let mut spellings = HashMap::<String, HashSet<&str>>::new();
    for path in paths {
        spellings
            .entry(case_folded(path))
            .or_default()
            .insert(path.as_str());
    }
    if spellings.values().all(|spellings| spellings.len() < 2) {
        return Ok(paths.to_vec());
    }
    let mut observer = CaseObserver::new(repo_root)?;
    Ok(paths
        .iter()
        .map(|path| {
            let folded = case_folded(path);
            let ambiguous = spellings
                .get(&folded)
                .is_some_and(|spellings| spellings.len() > 1);
            if ambiguous {
                let semantics = observer.semantics_with_inheritance(path, unknown_aliases);
                component_comparison_key(path, &semantics)
            } else {
                path.clone()
            }
        })
        .collect())
}

/// Entries read while looking for a name whose case can be swapped, bounded
/// so a very large directory cannot stall normalization or admission.
const CASE_PROBE_ENTRY_LIMIT: usize = 64;

/// Observes each directory's case semantics once per operation.
pub(crate) struct CaseObserver {
    canonical_root: PathBuf,
    observed: HashMap<PathBuf, ScopeCaseSemantics>,
}

impl CaseObserver {
    pub(crate) fn new(repo_root: &Path) -> StoreResult<Self> {
        Ok(Self {
            canonical_root: std::fs::canonicalize(repo_root)?,
            observed: HashMap::new(),
        })
    }

    /// For ownership/positive authority, an unknown policy cannot prove an
    /// alias. For prohibitions/advisories, it cannot rule a possible alias out.
    pub(crate) fn covers(&mut self, scope: &RepoScope, path: &str, unknown_aliases: bool) -> bool {
        if scope.covers_path(path) {
            return true;
        }
        let folded_scope = case_folded(&scope.path);
        let folded_path = case_folded(path);
        if folded_scope != folded_path && !(scope.recursive && is_descendant(&folded_scope, &folded_path)) {
            return false;
        }
        let semantics = self.comparison_semantics(path, unknown_aliases);
        let scope_key = component_comparison_key(&scope.path, &semantics);
        let path_key = component_comparison_key(path, &semantics);
        scope_key == path_key || scope.recursive && is_descendant(&scope_key, &path_key)
    }

    fn comparison_semantics(&mut self, path: &str, unknown_aliases: bool) -> Vec<ScopeCaseSemantics> {
        let mut semantics = self.semantics(path);
        if !unknown_aliases {
            for policy in &mut semantics {
                if *policy == ScopeCaseSemantics::Unknown {
                    *policy = ScopeCaseSemantics::Exact;
                }
            }
        }
        semantics
    }

    pub(super) fn scopes(&mut self, scopes: &[RepoScope]) -> Vec<Vec<ScopeCaseSemantics>> {
        scopes
            .iter()
            .map(|scope| self.semantics(&scope.path))
            .collect()
    }

    /// Each component is looked up under its parent, not under the deepest
    /// child. Prospective directories inherit the last existing parent's mode.
    fn semantics(&mut self, normalized_path: &str) -> Vec<ScopeCaseSemantics> {
        self.semantics_with_inheritance(normalized_path, true)
    }

    fn semantics_with_inheritance(&mut self, normalized_path: &str, inherit_missing: bool) -> Vec<ScopeCaseSemantics> {
        let mut directory = self.canonical_root.clone();
        let mut inherited = ScopeCaseSemantics::Unknown;
        let mut semantics = Vec::new();
        for component in normalized_path.split('/') {
            if directory.is_dir() {
                inherited = *self.observed.entry(directory.clone())
                    .or_insert_with_key(|directory| observe_case_semantics(directory));
            }
            if inherit_missing {
                semantics.push(inherited);
            } else {
                // Deleted directories have no observed policy for former
                // descendants. Do not infer ownership from an ancestor.
                let policy = self.observed.get(&directory).copied().unwrap_or_default();
                semantics.push(if policy == ScopeCaseSemantics::IgnoresCase {
                    ScopeCaseSemantics::IgnoresCase
                } else {
                    ScopeCaseSemantics::Exact
                });
            }
            directory.push(component);
        }
        semantics
    }
}

fn component_comparison_key(path: &str, semantics: &[ScopeCaseSemantics]) -> String {
    path.split('/').enumerate().map(|(index, component)| {
        if semantics.get(index) == Some(&ScopeCaseSemantics::Exact) {
            component.to_string()
        } else {
            case_folded(component)
        }
    }).collect::<Vec<_>>().join("/")
}

fn observe_case_semantics(directory: &Path) -> ScopeCaseSemantics {
    if let Ok(Some(sensitive)) = codex_file_system::directory_case_sensitive(directory) {
        return if sensitive { ScopeCaseSemantics::Exact } else { ScopeCaseSemantics::IgnoresCase };
    }
    let observed = std::fs::read_dir(directory).ok().and_then(|entries| {
        entries
            .take(CASE_PROBE_ENTRY_LIMIT)
            .filter_map(Result::ok)
            // A symlink's target can satisfy both spellings in a case-sensitive directory.
            .filter(|entry| entry.file_type().is_ok_and(|kind| !kind.is_symlink()))
            .find_map(|entry| lookup_ignores_case(directory, &entry.file_name()))
    });
    match observed {
        Some(true) => ScopeCaseSemantics::IgnoresCase,
        Some(false) => ScopeCaseSemantics::Exact,
        None => ScopeCaseSemantics::Unknown,
    }
}

/// Resolve an existing entry through its case-swapped spelling. A miss, or a
/// distinct sibling under that spelling, proves the lookup is case-sensitive.
fn lookup_ignores_case(directory: &Path, name: &std::ffi::OsStr) -> Option<bool> {
    let name = name.to_str()?;
    let original_metadata = std::fs::symlink_metadata(directory.join(name)).ok()?;
    if metadata_is_alias(&original_metadata) { return None; }
    let swapped = swap_ascii_case(name);
    if swapped == name {
        return None;
    }
    let swapped = directory.join(swapped);
    match std::fs::symlink_metadata(&swapped) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
        Ok(metadata) => {
            if metadata_is_alias(&metadata) { return None; }
            let original = std::fs::canonicalize(directory.join(name)).ok()?;
            let swapped = std::fs::canonicalize(&swapped).ok()?;
            Some(original == swapped)
        }
    }
}

fn metadata_is_alias(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_type().is_symlink() || metadata.file_attributes() & 0x400 != 0
}

fn swap_ascii_case(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_uppercase() {
                character.to_ascii_lowercase()
            } else {
                character.to_ascii_uppercase()
            }
        })
        .collect()
}

/// One-to-one simple uppercase mapping of BMP characters, the per-UTF-16-unit
/// comparison case-insensitive filesystems apply. Unlike full Unicode folding
/// it never changes a name's length.
fn case_folded(path: &str) -> String {
    path.chars()
        .map(|character| {
            if u32::from(character) > 0xFFFF {
                return character;
            }
            let mut upper = character.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(single), None) => single,
                _ => character,
            }
        })
        .collect()
}
