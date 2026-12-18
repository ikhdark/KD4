//! Indexed access checks and deny matching for a policy resolved against a working directory.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use codex_utils_absolute_path::AbsolutePathBuf;
use globset::GlobBuilder;
use globset::GlobMatcher;

use super::FileSystemAccessMode;
use super::FileSystemPath;
use super::FileSystemSandboxEntry;
use super::FileSystemSandboxKind;
use super::FileSystemSandboxPolicy;
use super::PROTECTED_METADATA_PATH_NAMES;
use super::ResolvedFileSystemEntry;
use super::normalize_effective_absolute_path;

mod roots;

#[cfg(not(windows))]
type RestrictionComponent = std::ffi::OsString;
#[cfg(not(windows))]
type RestrictionIndex<V> = HashMap<Vec<RestrictionComponent>, V>;

#[cfg(windows)]
use windows_path_restriction::RestrictionComponent;
#[cfg(windows)]
type RestrictionIndex<V> = std::collections::BTreeMap<Vec<RestrictionComponent>, V>;

fn restriction_path_components(path: &Path) -> Vec<RestrictionComponent> {
    path.components()
        .map(|component| {
            #[cfg(windows)]
            {
                RestrictionComponent::new(component.as_os_str())
            }
            #[cfg(not(windows))]
            {
                component.as_os_str().to_os_string()
            }
        })
        .collect()
}

pub(crate) fn path_component_matches(left: &OsStr, right: &OsStr) -> bool {
    #[cfg(windows)]
    {
        left == right || RestrictionComponent::new(left) == RestrictionComponent::new(right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

#[cfg(windows)]
mod windows_path_restriction {
    use std::cmp::Ordering;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    // Compare native code units, including ill-formed UTF-16, without lossy
    // Unicode conversion. Use the same comparison for indexed and direct
    // restrictions. Literal Rust path comparison still governs grants.
    pub(super) struct RestrictionComponent(Vec<u16>);

    impl RestrictionComponent {
        pub(super) fn new(component: &OsStr) -> Self {
            Self(component.encode_wide().collect())
        }
    }

    impl PartialEq for RestrictionComponent {
        fn eq(&self, other: &Self) -> bool {
            self.cmp(other).is_eq()
        }
    }

    impl Eq for RestrictionComponent {}

    impl PartialOrd for RestrictionComponent {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }

    impl Ord for RestrictionComponent {
        fn cmp(&self, other: &Self) -> Ordering {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn CompareStringOrdinal(
                    left: *const u16,
                    left_len: i32,
                    right: *const u16,
                    right_len: i32,
                    ignore_case: i32,
                ) -> i32;
            }

            let (left, right) = (&self.0, &other.0);
            if left == right {
                return Ordering::Equal;
            }
            let (Ok(left_len), Ok(right_len)) =
                (i32::try_from(left.len()), i32::try_from(right.len()))
            else {
                // Oversized components cannot name native filesystem objects.
                return left.cmp(right);
            };
            // SAFETY: Both slices are live and passed with their exact lengths.
            match unsafe {
                CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1)
            } {
                1 => Ordering::Less,
                2 => Ordering::Equal,
                3 => Ordering::Greater,
                _ => left.cmp(right),
            }
        }
    }
}

/// Denial checks must also cover Windows case aliases of not-yet-created paths.
/// Compare complete components, not string prefixes; do not broaden write grants.
pub(crate) fn path_is_within_denied_root(path: &Path, root: &Path) -> bool {
    strip_denied_root_prefix(path, root).is_some()
}

fn strip_denied_root_prefix<'a>(path: &'a Path, root: &Path) -> Option<&'a Path> {
    let mut components = path.components();
    for root_component in root.components() {
        let component = components.next()?;
        if !path_component_matches(component.as_os_str(), root_component.as_os_str()) {
            return None;
        }
    }
    Some(components.as_path())
}

/// Cwd-resolved rules indexed for bounded ancestor lookups. Keep the ordered
/// entries separately for callers that project concrete roots.
#[derive(Default)]
struct PathAccessIndex {
    access: HashMap<PathBuf, FileSystemAccessMode>,
    write_paths: HashSet<PathBuf>,
    #[cfg(windows)]
    restrictions: RestrictionIndex<FileSystemAccessMode>,
}

impl PathAccessIndex {
    fn new(entries: &[ResolvedFileSystemEntry]) -> Self {
        let mut index = Self::default();
        for entry in entries {
            index.insert(entry.path.as_path(), entry.access);
        }
        index
    }

    fn insert(&mut self, path: &Path, access: FileSystemAccessMode) {
        self.access
            .entry(path.to_path_buf())
            .and_modify(|existing| *existing = (*existing).max(access))
            .or_insert(access);
        if access.can_write() {
            self.write_paths.insert(path.to_path_buf());
        }
        #[cfg(windows)]
        if !access.can_write() {
            self.restrictions
                .entry(restriction_path_components(path))
                .and_modify(|existing| *existing = (*existing).max(access))
                .or_insert(access);
        }
    }

    fn matching_literal_rule<'a>(
        &self,
        target: &'a Path,
    ) -> Option<(&'a Path, FileSystemAccessMode)> {
        target
            .ancestors()
            .find_map(|path| self.access.get(path).map(|&access| (path, access)))
    }

    fn resolve(&self, target: &Path) -> FileSystemAccessMode {
        let Some((rule, access)) = self.matching_literal_rule(target) else {
            return FileSystemAccessMode::Deny;
        };
        self.apply_restrictions(target, rule, access)
    }

    #[cfg(not(windows))]
    fn apply_restrictions(
        &self,
        _target: &Path,
        _rule: &Path,
        access: FileSystemAccessMode,
    ) -> FileSystemAccessMode {
        access
    }

    #[cfg(windows)]
    fn apply_restrictions(
        &self,
        target: &Path,
        rule: &Path,
        access: FileSystemAccessMode,
    ) -> FileSystemAccessMode {
        if access == FileSystemAccessMode::Deny || self.restrictions.is_empty() {
            return access;
        }
        let components = restriction_path_components(target);
        let specificity = rule.components().count();
        let mut result = access;
        for depth in specificity..=components.len() {
            match self.restrictions.get(&components[..depth]).copied() {
                Some(FileSystemAccessMode::Deny) => return FileSystemAccessMode::Deny,
                Some(FileSystemAccessMode::Read) if depth > specificity => {
                    // An alias may narrow a literal grant, but cannot grant a
                    // read or override a deny on a case-sensitive directory.
                    result = FileSystemAccessMode::Read;
                }
                _ => {}
            }
        }
        result
    }

    fn can_write(&self, target: &Path, has_full_disk_write_access: impl FnOnce() -> bool) -> bool {
        let Some((rule, access)) = self.matching_literal_rule(target) else {
            return false;
        };
        if !self.apply_restrictions(target, rule, access).can_write() {
            return false;
        }
        if has_full_disk_write_access() {
            return true;
        }
        // Find the deepest boundary introduced by any literal write entry,
        // including one shadowed by a deny at that path. A deeper boundary
        // cannot be bypassed by an exception for an outer metadata directory.
        for ancestor in target.ancestors() {
            let Some((root, metadata_name)) = ancestor
                .parent()
                .zip(ancestor.file_name().and_then(metadata_path_name))
            else {
                continue;
            };
            if self.write_paths.contains(root) {
                return rule.starts_with(root.join(metadata_name));
            }
        }
        true
    }
}

/// A filesystem-policy query snapshot for one cwd. Reuse it for a batch of
/// paths; prepare a new snapshot when the policy, cwd, or symbolic roots change.
/// Glob matching still checks the candidate against current filesystem aliases.
pub struct PreparedFileSystemAccess<'a> {
    policy: &'a FileSystemSandboxPolicy,
    cwd: &'a Path,
    index: PathAccessIndex,
    deny_globs: OnceLock<ReadDenyGlobs>,
    full_disk_write: OnceLock<bool>,
}

impl PreparedFileSystemAccess<'_> {
    /// Resolves path rules and unconditional deny globs. Use
    /// [Self::can_write_path] to also check implicit metadata write restrictions.
    pub fn resolve_access(&self, path: &Path) -> FileSystemAccessMode {
        self.resolve_access_impl(path, /*check_globs*/ true)
    }

    /// Resolves only concrete path rules for callers already applying a
    /// [ReadDenyMatcher] for the same policy and cwd.
    pub fn resolve_path_rules(&self, path: &Path) -> FileSystemAccessMode {
        self.resolve_access_impl(path, /*check_globs*/ false)
    }

    fn resolve_access_impl(&self, path: &Path, check_globs: bool) -> FileSystemAccessMode {
        if self.policy.kind != FileSystemSandboxKind::Restricted {
            return FileSystemAccessMode::Write;
        }
        let Some(path) = resolve_candidate_path(path, self.cwd) else {
            return FileSystemAccessMode::Deny;
        };
        let access = self.index.resolve(path.as_path());
        if check_globs && access.can_read() && self.is_glob_denied(path.as_path()) {
            FileSystemAccessMode::Deny
        } else {
            access
        }
    }

    pub fn can_read_path(&self, path: &Path) -> bool {
        self.resolve_access(path).can_read()
    }

    pub fn can_write_path(&self, path: &Path) -> bool {
        if self.policy.kind != FileSystemSandboxKind::Restricted {
            return true;
        }
        let Some(path) = resolve_candidate_path(path, self.cwd) else {
            return false;
        };
        self.index.can_write(path.as_path(), || {
            *self
                .full_disk_write
                .get_or_init(|| self.policy.has_full_disk_write_access())
        }) && !self.is_glob_denied(path.as_path())
    }

    fn is_glob_denied(&self, path: &Path) -> bool {
        let deny_globs = self.deny_globs.get_or_init(|| {
            ReadDenyGlobs::fail_closed(self.policy.get_unreadable_globs_with_cwd(self.cwd))
        });
        deny_globs.invalid_pattern
            || (!deny_globs.matchers.is_empty()
                && deny_globs.matches_candidates(&normalized_and_canonical_candidates(path).0))
    }
}

struct ReadDenyRoot {
    path: AbsolutePathBuf,
    candidates: Vec<PathBuf>,
}

/// Runtime matcher for read-deny entries in a filesystem sandbox policy.
pub struct ReadDenyMatcher {
    denied_roots: Vec<ReadDenyRoot>,
    readable_entries: Vec<ResolvedFileSystemEntry>,
    deny_globs: ReadDenyGlobs,
}

impl ReadDenyMatcher {
    /// Builds a matcher from exact deny-read roots and deny-read glob entries.
    ///
    /// Returns `None` when the policy has no deny-read restrictions, so callers
    /// can skip read-deny checks without allocating matcher state. The `cwd`
    /// resolves cwd-relative policy paths and special paths before matching.
    pub fn new(file_system_sandbox_policy: &FileSystemSandboxPolicy, cwd: &Path) -> Option<Self> {
        match Self::build(
            file_system_sandbox_policy,
            cwd,
            InvalidDenyReadGlobBehavior::FailClosed,
        ) {
            Ok(matcher) => matcher,
            Err(_) => unreachable!("fail-closed glob handling does not return errors"),
        }
    }

    /// Builds a matcher for callers that must reject malformed glob patterns.
    ///
    /// Runtime read checks intentionally fail closed on malformed deny patterns.
    /// Host-side expansion work should use this constructor instead so a typo
    /// cannot broaden the set of paths it mutates before execution starts.
    pub fn try_new(
        file_system_sandbox_policy: &FileSystemSandboxPolicy,
        cwd: &Path,
    ) -> Result<Option<Self>, String> {
        Self::build(
            file_system_sandbox_policy,
            cwd,
            InvalidDenyReadGlobBehavior::ReturnError,
        )
    }

    fn build(
        file_system_sandbox_policy: &FileSystemSandboxPolicy,
        cwd: &Path,
        invalid_glob_behavior: InvalidDenyReadGlobBehavior,
    ) -> Result<Option<Self>, String> {
        if !file_system_sandbox_policy.has_denied_read_restrictions() {
            return Ok(None);
        }

        let mut denied_roots = Vec::new();
        let mut readable_entries = Vec::new();
        let mut seen_denied_paths = HashSet::new();
        for entry in file_system_sandbox_policy.resolved_entries_with_cwd(cwd) {
            if entry.access.can_read() {
                readable_entries.push(entry);
            } else if seen_denied_paths.insert(entry.path.clone()) {
                // Keep the literal rule for precedence and the effective and
                // canonical spellings for defensive deny matching. Unlike
                // downstream deny masks, this matcher can also keep a root deny.
                let effective_path = normalize_effective_absolute_path(entry.path.clone());
                let (mut candidates, _) =
                    normalized_and_canonical_candidates(effective_path.as_path());
                push_unique(&mut candidates, entry.path.to_path_buf());
                denied_roots.push(ReadDenyRoot {
                    path: entry.path,
                    candidates,
                });
            }
        }
        let deny_globs = ReadDenyGlobs::build(
            file_system_sandbox_policy.get_unreadable_globs_with_cwd(cwd),
            invalid_glob_behavior,
        )?;
        if denied_roots.is_empty() && deny_globs.matchers.is_empty() && !deny_globs.invalid_pattern
        {
            return Ok(None);
        }

        Ok(Some(Self {
            readable_entries: if denied_roots.is_empty() {
                Vec::new()
            } else {
                readable_entries
            },
            denied_roots,
            deny_globs,
        }))
    }

    /// Returns whether `path` is denied by the policy used to build this matcher.
    pub fn is_read_denied(&self, path: &Path) -> bool {
        if self.deny_globs.invalid_pattern {
            // Direct tool reads fail closed on malformed deny patterns. Silent
            // allow would turn a config typo into a policy bypass.
            return true;
        }

        let (path_candidates, canonical) = normalized_and_canonical_candidates(path);
        // Globs are unconditional constraints, not specificity-ranked paths.
        if self.deny_globs.matches_candidates(&path_candidates) {
            return true;
        }

        let allow = OnceCell::new();
        self.denied_roots.iter().any(|root| {
            root.candidates.iter().any(|denied_candidate| {
                path_candidates
                    .iter()
                    .any(|candidate| path_is_within_denied_root(candidate, denied_candidate))
                    && !allow
                        .get_or_init(|| {
                            self.matching_read_exception(path, &path_candidates, &canonical)
                        })
                        .is_some_and(|entry| {
                            let allow_path = entry.path.as_path();
                            is_strict_descendant(allow_path, root.path.as_path())
                                && is_strict_descendant(allow_path, denied_candidate)
                        })
            })
        })
    }

    fn matching_read_exception(
        &self,
        path: &Path,
        candidates: &[PathBuf],
        canonical: &io::Result<()>,
    ) -> Option<&ResolvedFileSystemEntry> {
        // Grants stay literal: an exception must cover both names rather than
        // grant access through a symlink into a different subtree.
        let entry = self
            .readable_entries
            .iter()
            .filter(|entry| {
                candidates
                    .iter()
                    .all(|candidate| candidate.starts_with(entry.path.as_path()))
            })
            .max_by_key(|entry| resolved_entry_precedence(entry))?;
        if canonical.is_ok()
            || (canonical
                .as_ref()
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
                && missing_read_path_is_unaliased(path, &candidates[0]))
        {
            Some(entry)
        } else {
            None
        }
    }
}

#[derive(Default)]
struct ReadDenyGlobs {
    matchers: Vec<GlobMatcher>,
    invalid_pattern: bool,
}

impl ReadDenyGlobs {
    fn fail_closed(patterns: Vec<String>) -> Self {
        match Self::build(patterns, InvalidDenyReadGlobBehavior::FailClosed) {
            Ok(globs) => globs,
            Err(_) => unreachable!("fail-closed glob handling does not return errors"),
        }
    }

    fn build(
        patterns: Vec<String>,
        invalid_glob_behavior: InvalidDenyReadGlobBehavior,
    ) -> Result<Self, String> {
        let mut globs = Self::default();
        for pattern in patterns {
            match build_glob_matcher(&pattern) {
                Ok(matcher) => globs.matchers.push(matcher),
                Err(err) => match invalid_glob_behavior {
                    InvalidDenyReadGlobBehavior::FailClosed => globs.invalid_pattern = true,
                    InvalidDenyReadGlobBehavior::ReturnError => {
                        return Err(format!("invalid deny-read glob pattern `{pattern}`: {err}"));
                    }
                },
            }
        }
        Ok(globs)
    }

    fn matches_candidates(&self, paths: &[PathBuf]) -> bool {
        self.matchers
            .iter()
            .any(|matcher| paths.iter().any(|path| matcher.is_match(path)))
    }
}

#[derive(Clone, Copy)]
enum InvalidDenyReadGlobBehavior {
    FailClosed,
    ReturnError,
}

impl FileSystemSandboxPolicy {
    pub fn prepare_access_with_cwd<'a>(&'a self, cwd: &'a Path) -> PreparedFileSystemAccess<'a> {
        let index = if self.kind == FileSystemSandboxKind::Restricted {
            PathAccessIndex::new(&self.resolved_entries_with_cwd(cwd))
        } else {
            PathAccessIndex::default()
        };
        PreparedFileSystemAccess {
            policy: self,
            cwd,
            index,
            deny_globs: OnceLock::new(),
            full_disk_write: OnceLock::new(),
        }
    }

    pub fn resolve_access_with_cwd(&self, path: &Path, cwd: &Path) -> FileSystemAccessMode {
        self.prepare_access_with_cwd(cwd).resolve_access(path)
    }

    pub fn can_read_path_with_cwd(&self, path: &Path, cwd: &Path) -> bool {
        self.prepare_access_with_cwd(cwd).can_read_path(path)
    }

    pub fn can_write_path_with_cwd(&self, path: &Path, cwd: &Path) -> bool {
        self.prepare_access_with_cwd(cwd).can_write_path(path)
    }

    pub fn with_additional_readable_roots(
        mut self,
        cwd: &Path,
        additional_readable_roots: &[AbsolutePathBuf],
    ) -> Self {
        if self.has_full_disk_read_access() {
            return self;
        }

        let mut index = PathAccessIndex::new(&self.resolved_entries_with_cwd(cwd));
        for path in additional_readable_roots {
            // Globs are permanent constraints; adding a path grant cannot
            // override them. Determine whether a concrete grant is missing.
            if index.resolve(path.as_path()).can_read() {
                continue;
            }
            index.insert(path.as_path(), FileSystemAccessMode::Read);
            self.entries.push(FileSystemSandboxEntry {
                path: FileSystemPath::Path { path: path.clone() },
                access: FileSystemAccessMode::Read,
            });
        }

        self
    }
}

fn resolve_candidate_path(path: &Path, cwd: &Path) -> Option<AbsolutePathBuf> {
    if path.is_absolute() {
        AbsolutePathBuf::from_absolute_path(path).ok()
    } else {
        Some(AbsolutePathBuf::from_absolute_path(cwd).ok()?.join(path))
    }
}

/// Orders resolved entries so the most specific path wins first, then applies
/// the access tie-breaker from [`FileSystemAccessMode`].
fn resolved_entry_precedence(entry: &ResolvedFileSystemEntry) -> (usize, FileSystemAccessMode) {
    let specificity = entry.path.as_path().components().count();
    (specificity, entry.access)
}

fn normalized_and_canonical_candidates(path: &Path) -> (Vec<PathBuf>, io::Result<()>) {
    // Compare the lexical absolute form plus the canonical target when it
    // exists. Missing paths still need the lexical candidate so future-created
    // denied paths remain blocked by direct tool checks.
    let mut candidates = Vec::new();

    if let Ok(normalized) = AbsolutePathBuf::from_absolute_path(path) {
        push_unique(&mut candidates, normalized.to_path_buf());
    } else {
        push_unique(&mut candidates, path.to_path_buf());
    }

    let canonical = path
        .canonicalize()
        .and_then(AbsolutePathBuf::from_absolute_path)
        .map(|absolute| push_unique(&mut candidates, absolute.into_path_buf()));
    (candidates, canonical)
}

fn is_strict_descendant(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

fn missing_read_path_is_unaliased(path: &Path, normalized: &Path) -> bool {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
    {
        return false;
    }
    for ancestor in path.ancestors() {
        match ancestor.symlink_metadata() {
            Ok(_) => {
                let Ok(canonical) = ancestor
                    .canonicalize()
                    .and_then(AbsolutePathBuf::from_absolute_path)
                else {
                    // In particular, a broken symlink is not a missing directory.
                    return false;
                };
                return path
                    .strip_prefix(ancestor)
                    .is_ok_and(|suffix| canonical.as_path().join(suffix) == normalized);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    false
}

fn push_unique(candidates: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !candidates.iter().any(|existing| existing == &candidate) {
        candidates.push(candidate);
    }
}

fn build_glob_matcher(pattern: &str) -> Result<GlobMatcher, String> {
    // Keep `*` and `?` within a single path component and preserve an unclosed
    // `[` as a literal so matcher behavior stays aligned with config parsing.
    GlobBuilder::new(pattern)
        .literal_separator(true)
        .allow_unclosed_class(true)
        .build()
        .and_then(|glob| glob.try_compile_matcher())
        .map_err(|err| err.to_string())
}

fn metadata_path_name(name: &OsStr) -> Option<&'static str> {
    PROTECTED_METADATA_PATH_NAMES
        .iter()
        .copied()
        .find(|metadata_name| path_component_matches(name, OsStr::new(metadata_name)))
}
