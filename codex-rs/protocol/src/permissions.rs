use std::cell::OnceCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::OnceLock;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_preserving_symlinks;
use codex_utils_path_uri::PathUri;
use globset::GlobBuilder;
use globset::GlobMatcher;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use strum_macros::Display;
use tracing::error;
use ts_rs::TS;

use crate::protocol::NetworkAccess;
use crate::protocol::SandboxPolicy;
use crate::protocol::WritableRoot;

const PROTECTED_METADATA_GIT_PATH_NAME: &str = ".git";
const PROTECTED_METADATA_AGENTS_PATH_NAME: &str = ".agents";
const PROTECTED_METADATA_CODEX_PATH_NAME: &str = ".codex";

/// Top-level workspace metadata paths that stay protected under writable roots.
pub const PROTECTED_METADATA_PATH_NAMES: &[&str] = &[
    PROTECTED_METADATA_GIT_PATH_NAME,
    PROTECTED_METADATA_AGENTS_PATH_NAME,
    PROTECTED_METADATA_CODEX_PATH_NAME,
];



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


#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, Default, JsonSchema, TS,
)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum NetworkSandboxPolicy {
    #[default]
    Restricted,
    Enabled,
}

impl NetworkSandboxPolicy {
    pub fn is_enabled(self) -> bool {
        matches!(self, NetworkSandboxPolicy::Enabled)
    }
}

/// Access mode for a filesystem entry.
///
/// When two equally specific entries target the same path, we compare these by
/// conflict precedence rather than by capability breadth: `deny` beats
/// `write`, and `write` beats `read`.
#[derive(
    Debug,
    Clone,
    Copy,
    Hash,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    Display,
    JsonSchema,
    TS,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum FileSystemAccessMode {
    Read,
    Write,
    /// Use `deny` in schema-validated requests. Runtime decoding also accepts
    /// `none` as a legacy input alias; responses always serialize as `deny`.
    #[serde(alias = "none")]
    Deny,
}

impl FileSystemAccessMode {
    pub fn can_read(self) -> bool {
        match self {
            Self::Read | Self::Write => true,
            Self::Deny => false,
        }
    }

    pub fn can_write(self) -> bool {
        match self {
            Self::Write => true,
            Self::Read | Self::Deny => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(tag = "kind")]
pub enum FileSystemSpecialPath {
    Root,
    Minimal,
    #[serde(alias = "current_working_directory")]
    ProjectRoots {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        subpath: Option<PathBuf>,
    },
    Tmpdir,
    SlashTmp,
    /// WARNING: `:special_path` tokens are part of config compatibility.
    /// Do not make older runtimes reject newly introduced tokens.
    /// New parser support should be additive, while unknown values must stay
    /// representable so config from a newer Codex degrades to warn-and-ignore
    /// instead of failing to load. Codex 0.112.0 rejected unknown values here,
    /// which broke forward compatibility for newer config.
    /// Preserves future special-path tokens so older runtimes can ignore them
    /// without rejecting config authored by a newer release.
    Unknown {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        subpath: Option<PathBuf>,
    },
}

impl FileSystemSpecialPath {
    pub fn project_roots(subpath: Option<PathBuf>) -> Self {
        Self::ProjectRoots { subpath }
    }

    pub fn unknown(path: impl Into<String>, subpath: Option<PathBuf>) -> Self {
        Self::Unknown {
            path: path.into(),
            subpath,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
pub struct FileSystemSandboxEntry<PathType = AbsolutePathBuf> {
    pub path: FileSystemPath<PathType>,
    pub access: FileSystemAccessMode,
}

impl From<FileSystemSandboxEntry<AbsolutePathBuf>> for FileSystemSandboxEntry<PathUri> {
    fn from(value: FileSystemSandboxEntry<AbsolutePathBuf>) -> Self {
        FileSystemSandboxEntry {
            path: value.path.into(),
            access: value.access,
        }
    }
}

impl TryFrom<FileSystemSandboxEntry<PathUri>> for FileSystemSandboxEntry<AbsolutePathBuf> {
    type Error = io::Error;

    fn try_from(value: FileSystemSandboxEntry<PathUri>) -> Result<Self, Self::Error> {
        Ok(FileSystemSandboxEntry {
            path: value.path.try_into()?,
            access: value.access,
        })
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, Default, JsonSchema, TS,
)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum FileSystemSandboxKind {
    #[default]
    Restricted,
    Unrestricted,
    ExternalSandbox,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct FileSystemSandboxPolicy {
    pub kind: FileSystemSandboxKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub glob_scan_max_depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<FileSystemSandboxEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedFileSystemEntry {
    path: AbsolutePathBuf,
    access: FileSystemAccessMode,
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSystemSemanticSignature {
    has_full_disk_read_access: bool,
    has_full_disk_write_access: bool,
    include_platform_defaults: bool,
    readable_roots: Vec<AbsolutePathBuf>,
    writable_roots: Vec<WritableRoot>,
    unreadable_roots: Vec<AbsolutePathBuf>,
    unreadable_globs: Vec<String>,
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

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type")]
pub enum FileSystemPath<PathType = AbsolutePathBuf> {
    Path {
        path: PathType,
    },
    /// A git-style glob pattern. Pattern entries currently support
    /// FileSystemAccessMode::Deny only.
    GlobPattern {
        pattern: String,
    },
    Special {
        value: FileSystemSpecialPath,
    },
}

impl From<FileSystemPath<AbsolutePathBuf>> for FileSystemPath<PathUri> {
    fn from(value: FileSystemPath<AbsolutePathBuf>) -> Self {
        match value {
            FileSystemPath::Path { path } => FileSystemPath::Path {
                path: PathUri::from_abs_path(&path),
            },
            FileSystemPath::GlobPattern { pattern } => FileSystemPath::GlobPattern { pattern },
            FileSystemPath::Special { value } => FileSystemPath::Special { value },
        }
    }
}

impl TryFrom<FileSystemPath<PathUri>> for FileSystemPath<AbsolutePathBuf> {
    type Error = io::Error;

    fn try_from(value: FileSystemPath<PathUri>) -> Result<Self, Self::Error> {
        Ok(match value {
            FileSystemPath::Path { path } => FileSystemPath::Path {
                path: path.to_abs_path()?,
            },
            FileSystemPath::GlobPattern { pattern } => FileSystemPath::GlobPattern { pattern },
            FileSystemPath::Special { value } => FileSystemPath::Special { value },
        })
    }
}

const PROJECT_ROOTS_GLOB_PATTERN_PREFIX: &str = "codex-project-roots://";

pub fn project_roots_glob_pattern(subpath: &Path) -> String {
    format!("{PROJECT_ROOTS_GLOB_PATTERN_PREFIX}{}", subpath.display())
}

fn read_only_file_system_entries() -> Vec<FileSystemSandboxEntry> {
    vec![FileSystemSandboxEntry {
        path: FileSystemPath::Special {
            value: FileSystemSpecialPath::Root,
        },
        access: FileSystemAccessMode::Read,
    }]
}

impl Default for FileSystemSandboxPolicy {
    fn default() -> Self {
        Self::read_only()
    }
}

impl FileSystemSandboxPolicy {
    pub fn read_only() -> Self {
        Self::restricted(read_only_file_system_entries())
    }

    pub fn unrestricted() -> Self {
        Self {
            kind: FileSystemSandboxKind::Unrestricted,
            glob_scan_max_depth: None,
            entries: Vec::new(),
        }
    }

    pub fn external_sandbox() -> Self {
        Self {
            kind: FileSystemSandboxKind::ExternalSandbox,
            glob_scan_max_depth: None,
            entries: Vec::new(),
        }
    }

    pub fn restricted(entries: Vec<FileSystemSandboxEntry>) -> Self {
        Self {
            kind: FileSystemSandboxKind::Restricted,
            glob_scan_max_depth: None,
            entries,
        }
    }

    fn has_root_access(&self, predicate: impl Fn(FileSystemAccessMode) -> bool) -> bool {
        matches!(self.kind, FileSystemSandboxKind::Restricted)
            && self.entries.iter().any(|entry| {
                matches!(
                    &entry.path,
                    FileSystemPath::Special { value }
                        if matches!(value, FileSystemSpecialPath::Root) && predicate(entry.access)
                )
            })
    }

    pub fn has_denied_read_restrictions(&self) -> bool {
        matches!(self.kind, FileSystemSandboxKind::Restricted)
            && self.entries.iter().any(|entry| {
                entry.access == FileSystemAccessMode::Deny
                    && !matches!(
                        &entry.path,
                        FileSystemPath::Special {
                            value: FileSystemSpecialPath::Unknown { .. }
                                | FileSystemSpecialPath::Minimal,
                        }
                    )
            })
    }

    pub fn from_legacy_sandbox_policy_preserving_deny_entries(
        sandbox_policy: &SandboxPolicy,
        cwd: &Path,
        existing: &Self,
    ) -> Self {
        let mut rebuilt = Self::from_legacy_sandbox_policy_for_cwd(sandbox_policy, cwd);
        if !matches!(rebuilt.kind, FileSystemSandboxKind::Restricted) {
            return rebuilt;
        }
        rebuilt.glob_scan_max_depth = existing.glob_scan_max_depth;

        for deny_entry in existing
            .entries
            .iter()
            .filter(|entry| entry.access == FileSystemAccessMode::Deny)
        {
            if !rebuilt.entries.iter().any(|entry| entry == deny_entry) {
                rebuilt.entries.push(deny_entry.clone());
            }
        }

        rebuilt
    }

    /// Preserve explicit read-deny rules from `existing` when a caller
    /// replaces the allow side of a policy.
    pub fn preserve_deny_read_restrictions_from(&mut self, existing: &Self) {
        let has_deny_read_entries = existing
            .entries
            .iter()
            .any(|entry| entry.access == FileSystemAccessMode::Deny);
        if matches!(self.kind, FileSystemSandboxKind::Unrestricted) && has_deny_read_entries {
            *self = Self::restricted(vec![FileSystemSandboxEntry {
                path: FileSystemPath::Special {
                    value: FileSystemSpecialPath::Root,
                },
                access: FileSystemAccessMode::Write,
            }]);
        }

        if !matches!(self.kind, FileSystemSandboxKind::Restricted) {
            return;
        }

        if self.glob_scan_max_depth.is_none() {
            self.glob_scan_max_depth = existing.glob_scan_max_depth;
        }

        for deny_entry in existing
            .entries
            .iter()
            .filter(|entry| entry.access == FileSystemAccessMode::Deny)
        {
            if !self.entries.iter().any(|entry| entry == deny_entry) {
                self.entries.push(deny_entry.clone());
            }
        }
    }

    /// Returns true when a restricted policy contains any entry that really
    /// reduces a broader `:root = write` grant.
    ///
    /// Raw entry presence is not enough here: an equally specific `write`
    /// entry for the same target wins under the normal precedence rules, so a
    /// shadowed `read` entry must not downgrade the policy out of full-disk
    /// write mode.
    fn has_write_narrowing_entries(&self) -> bool {
        if self.kind != FileSystemSandboxKind::Restricted {
            return false;
        }

        let write_targets = OnceCell::new();
        self.entries.iter().any(|entry| {
            if entry.access.can_write() {
                return false;
            }
            match &entry.path {
                FileSystemPath::GlobPattern { .. } => return true,
                FileSystemPath::Special { value } => match value {
                    FileSystemSpecialPath::Root => return entry.access == FileSystemAccessMode::Deny,
                    FileSystemSpecialPath::Minimal | FileSystemSpecialPath::Unknown { .. } => {
                        return false;
                    }
                    _ => {}
                },
                FileSystemPath::Path { .. } => {}
            }
            if entry.access == FileSystemAccessMode::Deny {
                return true;
            }

            let (writes, writes_root, writes_slash_tmp) = write_targets.get_or_init(|| {
                let writes: HashSet<_> = self.entries.iter()
                    .filter(|entry| entry.access.can_write())
                    .map(|entry| &entry.path)
                    .collect();
                let writes_root = writes.contains(&FileSystemPath::Special {
                    value: FileSystemSpecialPath::Root,
                });
                let writes_slash_tmp = writes.iter().any(|path| {
                    matches!(path, FileSystemPath::Path { path } if path.as_path() == Path::new("/tmp"))
                        || matches!(path, FileSystemPath::Special { value: FileSystemSpecialPath::SlashTmp })
                });
                (writes, writes_root, writes_slash_tmp)
            });
            !writes.contains(&entry.path)
                && !match &entry.path {
                    FileSystemPath::Path { path } => {
                        (*writes_root && path.as_path().parent().is_none())
                            || (*writes_slash_tmp && path.as_path() == Path::new("/tmp"))
                    }
                    FileSystemPath::Special { value: FileSystemSpecialPath::SlashTmp } => *writes_slash_tmp,
                    _ => false,
                }
        })
    }

    /// Filesystem policy matching `WorkspaceWrite` semantics without requiring
    /// callers to construct a legacy [`SandboxPolicy`] first.
    pub fn workspace_write(
        writable_roots: &[AbsolutePathBuf],
        exclude_tmpdir_env_var: bool,
        exclude_slash_tmp: bool,
    ) -> Self {
        Self::workspace_write_with_gitdirs(
            writable_roots,
            exclude_tmpdir_env_var,
            exclude_slash_tmp,
            &mut GitdirCache::default(),
        )
    }

    fn workspace_write_with_gitdirs(
        writable_roots: &[AbsolutePathBuf],
        exclude_tmpdir_env_var: bool,
        exclude_slash_tmp: bool,
        gitdirs: &mut GitdirCache,
    ) -> Self {
        let mut entries = vec![FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
        }];

        entries.push(FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(/*subpath*/ None),
            },
            access: FileSystemAccessMode::Write,
        });
        // Retain the legacy field in persisted and wire representations, but
        // `/tmp` has no Windows runtime meaning and must never grant access.
        let _ = exclude_slash_tmp;
        if !exclude_tmpdir_env_var {
            entries.push(FileSystemSandboxEntry {
                path: FileSystemPath::Special {
                    value: FileSystemSpecialPath::Tmpdir,
                },
                access: FileSystemAccessMode::Write,
            });
        }
        entries.extend(
            writable_roots
                .iter()
                .cloned()
                .map(|path| FileSystemSandboxEntry {
                    path: FileSystemPath::Path { path },
                    access: FileSystemAccessMode::Write,
                }),
        );

        append_default_read_only_project_root_subpath_if_no_explicit_rule(&mut entries, ".git");
        append_default_read_only_project_root_subpath_if_no_explicit_rule(&mut entries, ".agents");
        append_default_read_only_project_root_subpath_if_no_explicit_rule(&mut entries, ".codex");
        for writable_root in writable_roots {
            for protected_path in gitdirs
                .default_read_only_subpaths(writable_root, /*protect_missing_dot_codex*/ false)
            {
                append_default_read_only_path_if_no_explicit_rule(&mut entries, protected_path);
            }
        }

        FileSystemSandboxPolicy::restricted(entries)
    }

    /// Converts a legacy sandbox policy into an equivalent filesystem policy
    /// after resolving cwd-sensitive legacy defaults for the provided cwd.
    ///
    /// Legacy `WorkspaceWrite` policies may list readable roots that live
    /// under an already-writable root. Those paths were redundant in the
    /// legacy model and should not become read-only carveouts when projected
    /// into split filesystem policy.
    pub fn from_legacy_sandbox_policy_for_cwd(sandbox_policy: &SandboxPolicy, cwd: &Path) -> Self {
        let SandboxPolicy::WorkspaceWrite {
            writable_roots,
            exclude_tmpdir_env_var,
            exclude_slash_tmp,
            ..
        } = sandbox_policy
        else {
            return Self::from(sandbox_policy);
        };
        let mut gitdirs = GitdirCache::default();
        let mut file_system_policy = Self::workspace_write_with_gitdirs(
            writable_roots,
            *exclude_tmpdir_env_var,
            *exclude_slash_tmp,
            &mut gitdirs,
        );
        // workspace_write already expands the explicit roots. Only the cwd
        // needs the additional expansion that protects a missing .codex.
        if let Ok(cwd_root) = AbsolutePathBuf::from_absolute_path(cwd) {
            for protected_path in gitdirs
                .default_read_only_subpaths(&cwd_root, /*protect_missing_dot_codex*/ true)
            {
                append_default_read_only_path_if_no_explicit_rule(
                    &mut file_system_policy.entries,
                    protected_path,
                );
            }
        }

        file_system_policy
    }

    /// Returns true when filesystem reads are unrestricted.
    pub fn has_full_disk_read_access(&self) -> bool {
        match self.kind {
            FileSystemSandboxKind::Unrestricted | FileSystemSandboxKind::ExternalSandbox => true,
            FileSystemSandboxKind::Restricted => {
                self.has_root_access(FileSystemAccessMode::can_read)
                    && !self.has_denied_read_restrictions()
            }
        }
    }

    /// Returns true when filesystem writes are unrestricted.
    pub fn has_full_disk_write_access(&self) -> bool {
        match self.kind {
            FileSystemSandboxKind::Unrestricted | FileSystemSandboxKind::ExternalSandbox => true,
            FileSystemSandboxKind::Restricted => {
                self.has_root_access(FileSystemAccessMode::can_write)
                    && !self.has_write_narrowing_entries()
            }
        }
    }

    /// Returns true when platform-default readable roots should be included.
    pub fn include_platform_defaults(&self) -> bool {
        !self.has_full_disk_read_access()
            && matches!(self.kind, FileSystemSandboxKind::Restricted)
            && self.entries.iter().any(|entry| {
                matches!(
                    &entry.path,
                    FileSystemPath::Special { value }
                        if matches!(value, FileSystemSpecialPath::Minimal)
                            && entry.access.can_read()
                )
            })
    }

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

    /// Replaces symbolic `:workspace_roots` entries with concrete entries for
    /// each workspace root.
    pub fn materialize_project_roots_with_workspace_roots(
        mut self,
        workspace_roots: &[AbsolutePathBuf],
    ) -> Self {
        let mut entries = Vec::with_capacity(self.entries.len());
        for entry in self.entries {
            match entry.path {
                FileSystemPath::Special {
                    value: FileSystemSpecialPath::ProjectRoots { subpath },
                } => {
                    entries.extend(workspace_roots.iter().map(|root| FileSystemSandboxEntry {
                        path: FileSystemPath::Path {
                            path: match subpath.as_ref() {
                                Some(subpath) => AbsolutePathBuf::resolve_path_against_base(
                                    subpath,
                                    root.as_path(),
                                ),
                                None => root.clone(),
                            },
                        },
                        access: entry.access,
                    }));
                }
                FileSystemPath::GlobPattern { pattern } => {
                    if let Some(subpath) = parse_project_roots_glob_pattern(&pattern) {
                        entries.extend(workspace_roots.iter().map(|root| FileSystemSandboxEntry {
                            path: FileSystemPath::GlobPattern {
                                pattern: resolve_project_roots_glob_pattern(subpath, root),
                            },
                            access: entry.access,
                        }));
                    } else {
                        entries.push(FileSystemSandboxEntry {
                            path: FileSystemPath::GlobPattern { pattern },
                            access: entry.access,
                        });
                    }
                }
                FileSystemPath::Path { path } => {
                    entries.push(FileSystemSandboxEntry {
                        path: FileSystemPath::Path { path },
                        access: entry.access,
                    });
                }
                FileSystemPath::Special { value } => {
                    entries.push(FileSystemSandboxEntry {
                        path: FileSystemPath::Special { value },
                        access: entry.access,
                    });
                }
            }
        }
        self.entries = entries;
        self
    }

    /// Preserves symbolic `:workspace_roots` entries while also adding concrete
    /// entries for each provided workspace root.
    pub fn with_materialized_project_roots_for_workspace_roots(
        mut self,
        workspace_roots: &[AbsolutePathBuf],
    ) -> Self {
        let materialized = self
            .clone()
            .materialize_project_roots_with_workspace_roots(workspace_roots);
        for entry in materialized.entries {
            if !self.entries.contains(&entry) {
                self.entries.push(entry);
            }
        }
        self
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



    pub fn needs_direct_runtime_enforcement(
        &self,
        network_policy: NetworkSandboxPolicy,
        cwd: &Path,
    ) -> bool {
        if !matches!(self.kind, FileSystemSandboxKind::Restricted) {
            return false;
        }

        let Ok(legacy_policy) = self.to_legacy_sandbox_policy(network_policy, cwd) else {
            return true;
        };

        let mut gitdirs = GitdirCache::default();
        let signature = self.semantic_signature(cwd, &mut gitdirs);
        if protected_metadata_names_need_direct_runtime_enforcement(
            &signature.writable_roots,
            &legacy_policy,
            cwd,
            &mut gitdirs,
        ) {
            return true;
        }

        signature
            != legacy_runtime_file_system_policy_for_cwd(&legacy_policy, cwd, &mut gitdirs)
                .semantic_signature(cwd, &mut gitdirs)
    }

    /// Returns true when two policies resolve to the same filesystem access
    /// model for `cwd`, ignoring incidental entry ordering.
    pub fn is_semantically_equivalent_to(&self, other: &Self, cwd: &Path) -> bool {
        let mut gitdirs = GitdirCache::default();
        self.semantic_signature(cwd, &mut gitdirs) == other.semantic_signature(cwd, &mut gitdirs)
    }

    /// Returns the explicit readable roots resolved against the provided cwd.
    pub fn get_readable_roots_with_cwd(&self, cwd: &Path) -> Vec<AbsolutePathBuf> {
        if self.has_full_disk_read_access() {
            return Vec::new();
        }
        let entries = self.resolved_entries_with_cwd(cwd);
        Self::readable_roots(&entries, &PathAccessIndex::new(&entries))
    }

    fn readable_roots(
        entries: &[ResolvedFileSystemEntry],
        index: &PathAccessIndex,
    ) -> Vec<AbsolutePathBuf> {
        dedup_absolute_paths(
            entries
                .iter()
                .filter(|entry| entry.access.can_read())
                .filter(|entry| index.resolve(entry.path.as_path()).can_read())
                .map(|entry| entry.path.clone())
                .collect(),
            /*normalize_effective_paths*/ true,
        )
    }

    /// Returns the writable roots together with read-only carveouts resolved
    /// against the provided cwd.
    pub fn get_writable_roots_with_cwd(&self, cwd: &Path) -> Vec<WritableRoot> {
        if self.has_full_disk_write_access() {
            return Vec::new();
        }

        let entries = self.resolved_entries_with_cwd(cwd);
        Self::writable_roots(
            cwd,
            &entries,
            &PathAccessIndex::new(&entries),
            &mut GitdirCache::default(),
        )
    }

    fn writable_roots(
        cwd: &Path,
        resolved_entries: &[ResolvedFileSystemEntry],
        index: &PathAccessIndex,
        gitdirs: &mut GitdirCache,
    ) -> Vec<WritableRoot> {
        let mut effective_writes = HashMap::new();
        let mut writable_entries = Vec::new();
        for entry in resolved_entries
            .iter()
            .filter(|entry| entry.access.can_write())
        {
            let can_write = *effective_writes
                .entry(&entry.path)
                .or_insert_with(|| index.can_write(entry.path.as_path(), || false));
            if can_write {
                writable_entries.push(&entry.path);
            }
        }
        if writable_entries.is_empty() {
            return Vec::new();
        }

        let carveouts: Vec<_> = resolved_entries
            .iter()
            .filter(|entry| !entry.access.can_write())
            .filter_map(|entry| {
                let can_write = *effective_writes
                    .entry(&entry.path)
                    .or_insert_with(|| index.can_write(entry.path.as_path(), || false));
                (!can_write).then_some(&entry.path)
            })
            .collect();
        let mut normalized_paths = HashMap::new();
        for &path in writable_entries.iter().chain(&carveouts) {
            normalized_paths
                .entry(path)
                .or_insert_with(|| normalize_effective_absolute_path(path.clone()));
        }

        // Group the raw aliases by effective path, retaining first-seen root order
        // and the order of aliases used to rebase logical carveouts.
        let mut roots: Vec<(&AbsolutePathBuf, Vec<&AbsolutePathBuf>)> = Vec::new();
        let mut root_indices = HashMap::new();
        let mut seen_writable_entries = HashSet::new();
        for path in writable_entries {
            if !seen_writable_entries.insert(path) {
                continue;
            }
            let root = &normalized_paths[path];
            let index = *root_indices.entry(root).or_insert_with(|| {
                roots.push((root, Vec::new()));
                roots.len() - 1
            });
            roots[index].1.push(path);
        }
        let normalized_cwd = AbsolutePathBuf::from_absolute_path(cwd).ok().map(|cwd| {
            normalized_paths
                .get(&cwd)
                .cloned()
                .unwrap_or_else(|| normalize_effective_absolute_path(cwd))
        });

        let carveouts_by_root = writable_root_carveouts(&roots, &carveouts, &normalized_paths);
        roots
            .into_iter()
            .zip(carveouts_by_root)
            .map(|((root, raw_writable_roots), carveouts)| {
                // Filesystem-root policies stay in their effective canonical form
                // so root-wide aliases do not create duplicate top-level masks.
                // Example: keep `/var/...` normalized under `/` instead of
                // materializing both `/var/...` and `/private/var/...`.
                // Nested symlink paths under a writable root stay logical so
                // downstream sandboxes can still bind the real target while
                // masking the user-visible symlink inode when needed.
                let preserve_raw_carveout_paths = root.as_path().parent().is_some();
                let protected_metadata_names =
                    protected_metadata_names_for_writable_root(index, root, &raw_writable_roots);
                let protect_missing_dot_codex = normalized_cwd.as_ref() == Some(root);
                let mut read_only_subpaths: Vec<AbsolutePathBuf> = gitdirs
                    .default_read_only_subpaths(root, protect_missing_dot_codex)
                    .into_iter()
                    .filter(|path| !index.access.contains_key(path.as_path()))
                    .collect();
                // Narrower explicit non-write entries carve out broader writable roots.
                // More specific write entries still remain writable because they appear
                // as separate WritableRoot values and are checked independently.
                // Preserve symlink path components that live under the writable root
                // so the Windows sandbox can still mask the symlink inode itself.
                // Example: if `<root>/.codex -> <root>/decoy`, the sandbox must still see
                // `<root>/.codex`, not only the resolved `<root>/decoy`.
                read_only_subpaths.extend(carveouts.into_iter().filter_map(|path| {
                    // Preserve the literal in-root path whenever the carveout
                    // itself lives under this writable root, even if following
                    // symlinks would resolve back to the root or escape outside
                    // it. Downstream needs the raw path to mask the symlink inode.
                    // Examples:
                    // - `<root>/linked-private -> <root>/decoy-private`
                    // - `<root>/linked-private -> /tmp/outside-private`
                    // - `<root>/alias-root -> <root>`
                    if preserve_raw_carveout_paths && path != root {
                        if path.as_path().starts_with(root.as_path()) {
                            return Some(path.clone());
                        }
                        if let Some(rebased) = raw_writable_roots.iter().find_map(|raw_root| {
                            let suffix = path.as_path().strip_prefix(raw_root.as_path()).ok()?;
                            (!suffix.as_os_str().is_empty()).then(|| root.join(suffix))
                        }) {
                            return Some(rebased);
                        }
                    }

                    // A differently cased restriction is not a new grant.
                    // Rebase it under the literal root for downstream masks.
                    let rebase_denied_path = |path: &AbsolutePathBuf, base: &AbsolutePathBuf| {
                        let suffix = strip_denied_root_prefix(path.as_path(), base.as_path())?;
                        (!suffix.as_os_str().is_empty()).then(|| root.join(suffix))
                    };
                    if preserve_raw_carveout_paths {
                        if let Some(rebased) = rebase_denied_path(path, root) {
                            return Some(rebased);
                        }
                        for raw_root in &raw_writable_roots {
                            if let Some(rebased) = rebase_denied_path(path, raw_root) {
                                return Some(rebased);
                            }
                        }
                    }

                    let effective_path = &normalized_paths[path];
                    if effective_path != root
                        && effective_path.as_path().starts_with(root.as_path())
                    {
                        Some(effective_path.clone())
                    } else {
                        rebase_denied_path(effective_path, root)
                    }
                }));
                WritableRoot {
                    protected_metadata_names,
                    root: root.clone(),
                    // Preserve literal in-root protected paths like `.git` and
                    // `.codex` so downstream sandboxes can still detect and mask
                    // the symlink itself instead of only its resolved target.
                    read_only_subpaths: dedup_absolute_paths(
                        read_only_subpaths,
                        /*normalize_effective_paths*/ false,
                    ),
                }
            })
            .collect()
    }

    /// Returns explicit unreadable roots resolved against the provided cwd.
    pub fn get_unreadable_roots_with_cwd(&self, cwd: &Path) -> Vec<AbsolutePathBuf> {
        if !matches!(self.kind, FileSystemSandboxKind::Restricted) {
            return Vec::new();
        }

        let entries = self.resolved_entries_with_cwd(cwd);
        Self::unreadable_roots(cwd, &entries)
    }

    fn unreadable_roots(cwd: &Path, entries: &[ResolvedFileSystemEntry]) -> Vec<AbsolutePathBuf> {
        let root = AbsolutePathBuf::from_absolute_path(cwd)
            .ok()
            .map(|cwd| absolute_root_path_for_cwd(&cwd));

        dedup_absolute_paths(
            entries
                .iter()
                // A deny is at least as specific as any rule at its own path,
                // and wins equal-specificity conflicts without another lookup.
                .filter(|entry| entry.access == FileSystemAccessMode::Deny)
                // Restricted policies already deny reads outside explicit allow roots,
                // so materializing the filesystem root here would erase narrower
                // readable carveouts when downstream sandboxes apply deny masks last.
                .filter(|entry| root.as_ref() != Some(&entry.path))
                .map(|entry| entry.path.clone())
                .collect(),
            /*normalize_effective_paths*/ true,
        )
    }

    /// Returns unreadable glob patterns resolved against the provided cwd.
    pub fn get_unreadable_globs_with_cwd(&self, cwd: &Path) -> Vec<String> {
        if !matches!(self.kind, FileSystemSandboxKind::Restricted) {
            return Vec::new();
        }

        let mut patterns = self
            .entries
            .iter()
            .filter(|entry| entry.access == FileSystemAccessMode::Deny)
            .filter_map(|entry| match &entry.path {
                FileSystemPath::GlobPattern { pattern } => {
                    // Only the supplied pattern is glob syntax; cwd is a literal path.
                    let literal_cwd = globset::escape(&cwd.to_string_lossy());
                    Some(AbsolutePathBuf::resolve_path_against_base(
                        pattern,
                        literal_cwd,
                    ))
                }
                FileSystemPath::Path { .. } | FileSystemPath::Special { .. } => None,
            })
            .map(|pattern| pattern.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        patterns.sort();
        patterns.dedup();
        patterns
    }

    pub fn to_legacy_sandbox_policy(
        &self,
        network_policy: NetworkSandboxPolicy,
        cwd: &Path,
    ) -> io::Result<SandboxPolicy> {
        Ok(match self.kind {
            FileSystemSandboxKind::ExternalSandbox => SandboxPolicy::ExternalSandbox {
                network_access: if network_policy.is_enabled() {
                    NetworkAccess::Enabled
                } else {
                    NetworkAccess::Restricted
                },
            },
            FileSystemSandboxKind::Unrestricted => {
                if network_policy.is_enabled() {
                    SandboxPolicy::DangerFullAccess
                } else {
                    SandboxPolicy::ExternalSandbox {
                        network_access: NetworkAccess::Restricted,
                    }
                }
            }
            FileSystemSandboxKind::Restricted => {
                let cwd_absolute = AbsolutePathBuf::from_absolute_path(cwd).ok();
                let has_full_disk_write_access = self.has_full_disk_write_access();
                let mut workspace_root_writable = false;
                let mut writable_roots = Vec::new();
                let mut tmpdir_writable = false;
                let mut slash_tmp_writable = false;
                let mut unbridgeable_root_write = false;

                for entry in &self.entries {
                    match &entry.path {
                        FileSystemPath::GlobPattern { .. } => {}
                        FileSystemPath::Path { path } => {
                            if entry.access.can_write() {
                                if cwd_absolute.as_ref().is_some_and(|cwd| cwd == path) {
                                    workspace_root_writable = true;
                                } else {
                                    writable_roots.push(path.clone());
                                }
                            }
                        }
                        FileSystemPath::Special { value } => match value {
                            FileSystemSpecialPath::Root => match entry.access {
                                FileSystemAccessMode::Deny => {}
                                FileSystemAccessMode::Read => {}
                                FileSystemAccessMode::Write => {
                                    unbridgeable_root_write = true;
                                }
                            },
                            FileSystemSpecialPath::Minimal => {}
                            FileSystemSpecialPath::ProjectRoots { subpath } => {
                                if subpath.is_none() && entry.access.can_write() {
                                    workspace_root_writable = true;
                                } else if let Some(path) =
                                    resolve_file_system_special_path(value, cwd_absolute.as_ref())
                                    && entry.access.can_write()
                                {
                                    writable_roots.push(path);
                                }
                            }
                            FileSystemSpecialPath::Tmpdir => {
                                if entry.access.can_write() {
                                    tmpdir_writable = true;
                                }
                            }
                            FileSystemSpecialPath::SlashTmp => {
                                if entry.access.can_write() {
                                    slash_tmp_writable = true;
                                }
                            }
                            FileSystemSpecialPath::Unknown { .. } => {}
                        },
                    }
                }

                if has_full_disk_write_access {
                    return Ok(if network_policy.is_enabled() {
                        SandboxPolicy::DangerFullAccess
                    } else {
                        SandboxPolicy::ExternalSandbox {
                            network_access: NetworkAccess::Restricted,
                        }
                    });
                }

                if workspace_root_writable {
                    SandboxPolicy::WorkspaceWrite {
                        writable_roots: dedup_absolute_paths(
                            writable_roots,
                            /*normalize_effective_paths*/ false,
                        ),
                        network_access: network_policy.is_enabled(),
                        exclude_tmpdir_env_var: !tmpdir_writable,
                        exclude_slash_tmp: !slash_tmp_writable,
                    }
                } else if unbridgeable_root_write
                    || !writable_roots.is_empty()
                    || tmpdir_writable
                    || slash_tmp_writable
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "permissions profile requests filesystem writes outside the workspace root, which is not supported until the runtime enforces FileSystemSandboxPolicy directly",
                    ));
                } else {
                    SandboxPolicy::ReadOnly {
                        network_access: network_policy.is_enabled(),
                    }
                }
            }
        })
    }

    fn resolved_entries_with_cwd(&self, cwd: &Path) -> Vec<ResolvedFileSystemEntry> {
        let cwd_absolute = AbsolutePathBuf::from_absolute_path(cwd).ok();
        self.entries
            .iter()
            .filter_map(|entry| {
                resolve_entry_path(&entry.path, cwd_absolute.as_ref()).map(|path| {
                    ResolvedFileSystemEntry {
                        path,
                        access: entry.access,
                    }
                })
            })
            .collect()
    }

    fn semantic_signature(
        &self,
        cwd: &Path,
        gitdirs: &mut GitdirCache,
    ) -> FileSystemSemanticSignature {
        let has_full_disk_read_access = self.has_full_disk_read_access();
        let has_full_disk_write_access = self.has_full_disk_write_access();
        let entries = if self.kind == FileSystemSandboxKind::Restricted {
            self.resolved_entries_with_cwd(cwd)
        } else {
            Vec::new()
        };
        let index = PathAccessIndex::new(&entries);
        let readable_roots = if has_full_disk_read_access {
            Vec::new()
        } else {
            Self::readable_roots(&entries, &index)
        };
        let writable_roots = if has_full_disk_write_access {
            Vec::new()
        } else {
            Self::writable_roots(cwd, &entries, &index, gitdirs)
        };
        let unreadable_roots = if self.kind == FileSystemSandboxKind::Restricted {
            Self::unreadable_roots(cwd, &entries)
        } else {
            Vec::new()
        };
        FileSystemSemanticSignature {
            has_full_disk_read_access,
            has_full_disk_write_access,
            include_platform_defaults: self.include_platform_defaults(),
            readable_roots: sorted_absolute_paths(readable_roots),
            writable_roots: sorted_writable_roots(writable_roots),
            unreadable_roots: sorted_absolute_paths(unreadable_roots),
            unreadable_globs: self.get_unreadable_globs_with_cwd(cwd),
        }
    }
}

impl From<&SandboxPolicy> for NetworkSandboxPolicy {
    fn from(value: &SandboxPolicy) -> Self {
        if value.has_full_network_access() {
            NetworkSandboxPolicy::Enabled
        } else {
            NetworkSandboxPolicy::Restricted
        }
    }
}

impl From<&SandboxPolicy> for FileSystemSandboxPolicy {
    fn from(value: &SandboxPolicy) -> Self {
        match value {
            SandboxPolicy::DangerFullAccess => FileSystemSandboxPolicy::unrestricted(),
            SandboxPolicy::ExternalSandbox { .. } => FileSystemSandboxPolicy::external_sandbox(),
            SandboxPolicy::ReadOnly { .. } => {
                FileSystemSandboxPolicy::restricted(vec![FileSystemSandboxEntry {
                    path: FileSystemPath::Special {
                        value: FileSystemSpecialPath::Root,
                    },
                    access: FileSystemAccessMode::Read,
                }])
            }
            SandboxPolicy::WorkspaceWrite {
                writable_roots,
                exclude_tmpdir_env_var,
                exclude_slash_tmp,
                ..
            } => FileSystemSandboxPolicy::workspace_write(
                writable_roots,
                *exclude_tmpdir_env_var,
                *exclude_slash_tmp,
            ),
        }
    }
}

fn resolve_file_system_path(
    path: &FileSystemPath,
    cwd: Option<&AbsolutePathBuf>,
) -> Option<AbsolutePathBuf> {
    match path {
        FileSystemPath::Path { path } => Some(path.clone()),
        FileSystemPath::GlobPattern { .. } => None,
        FileSystemPath::Special { value } => resolve_file_system_special_path(value, cwd),
    }
}

fn resolve_entry_path(
    path: &FileSystemPath,
    cwd: Option<&AbsolutePathBuf>,
) -> Option<AbsolutePathBuf> {
    match path {
        FileSystemPath::Special {
            value: FileSystemSpecialPath::Root,
        } => cwd.map(absolute_root_path_for_cwd),
        _ => resolve_file_system_path(path, cwd),
    }
}

fn parse_project_roots_glob_pattern(pattern: &str) -> Option<&Path> {
    pattern
        .strip_prefix(PROJECT_ROOTS_GLOB_PATTERN_PREFIX)
        .map(Path::new)
}

/// Escape only a literal path anchor, leaving caller-supplied glob syntax intact.
pub fn escape_glob_literal_path(path: &str) -> String {
    globset::escape(path)
}

fn resolve_project_roots_glob_pattern(subpath: &Path, root: &AbsolutePathBuf) -> String {
    // The root is a literal directory; only the caller's subpath is glob syntax.
    let literal_root = globset::escape(&root.to_string_lossy());
    AbsolutePathBuf::resolve_path_against_base(subpath, literal_root)
        .to_string_lossy()
        .into_owned()
}

fn resolve_candidate_path(path: &Path, cwd: &Path) -> Option<AbsolutePathBuf> {
    if path.is_absolute() {
        AbsolutePathBuf::from_absolute_path(path).ok()
    } else {
        Some(AbsolutePathBuf::from_absolute_path(cwd).ok()?.join(path))
    }
}

/// Returns true when two config paths refer to the same exact target before
/// any prefix matching is applied.
///
/// This is intentionally narrower than full path resolution: it only answers
/// the "can one entry shadow another at the same specificity?" question used
/// by `has_write_narrowing_entries`.
fn file_system_paths_share_target(left: &FileSystemPath, right: &FileSystemPath) -> bool {
    match (left, right) {
        (FileSystemPath::Path { path: left }, FileSystemPath::Path { path: right }) => {
            left == right
        }
        (FileSystemPath::Special { value: left }, FileSystemPath::Special { value: right }) => {
            special_paths_share_target(left, right)
        }
        (FileSystemPath::Path { path }, FileSystemPath::Special { value })
        | (FileSystemPath::Special { value }, FileSystemPath::Path { path }) => {
            special_path_matches_absolute_path(value, path)
        }
        (
            FileSystemPath::GlobPattern { pattern: left },
            FileSystemPath::GlobPattern { pattern: right },
        ) => left == right,
        (FileSystemPath::GlobPattern { .. }, _) | (_, FileSystemPath::GlobPattern { .. }) => false,
    }
}

/// Compares special-path tokens that resolve to the same concrete target
/// without needing a cwd.
fn special_paths_share_target(left: &FileSystemSpecialPath, right: &FileSystemSpecialPath) -> bool {
    match (left, right) {
        (FileSystemSpecialPath::Root, FileSystemSpecialPath::Root)
        | (FileSystemSpecialPath::Minimal, FileSystemSpecialPath::Minimal)
        | (FileSystemSpecialPath::Tmpdir, FileSystemSpecialPath::Tmpdir)
        | (FileSystemSpecialPath::SlashTmp, FileSystemSpecialPath::SlashTmp) => true,
        (
            FileSystemSpecialPath::ProjectRoots { subpath: left },
            FileSystemSpecialPath::ProjectRoots { subpath: right },
        ) => left == right,
        (
            FileSystemSpecialPath::Unknown {
                path: left,
                subpath: left_subpath,
            },
            FileSystemSpecialPath::Unknown {
                path: right,
                subpath: right_subpath,
            },
        ) => left == right && left_subpath == right_subpath,
        _ => false,
    }
}

/// Matches cwd-independent special paths against absolute `Path` entries when
/// they name the same location.
///
/// We intentionally only fold the special paths whose concrete meaning is
/// stable without a cwd, such as `/` and `/tmp`.
fn special_path_matches_absolute_path(
    value: &FileSystemSpecialPath,
    path: &AbsolutePathBuf,
) -> bool {
    match value {
        FileSystemSpecialPath::Root => path.as_path().parent().is_none(),
        FileSystemSpecialPath::SlashTmp => path.as_path() == Path::new("/tmp"),
        _ => false,
    }
}

/// Orders resolved entries so the most specific path wins first, then applies
/// the access tie-breaker from [`FileSystemAccessMode`].
fn resolved_entry_precedence(entry: &ResolvedFileSystemEntry) -> (usize, FileSystemAccessMode) {
    let specificity = entry.path.as_path().components().count();
    (specificity, entry.access)
}

fn absolute_root_path_for_cwd(cwd: &AbsolutePathBuf) -> AbsolutePathBuf {
    let root = cwd
        .as_path()
        .ancestors()
        .last()
        .unwrap_or_else(|| panic!("cwd must have a filesystem root"));
    AbsolutePathBuf::from_absolute_path(root)
        .unwrap_or_else(|err| panic!("cwd root must be an absolute path: {err}"))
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
        .map(|glob| glob.compile_matcher())
        .map_err(|err| err.to_string())
}

fn resolve_file_system_special_path(
    value: &FileSystemSpecialPath,
    cwd: Option<&AbsolutePathBuf>,
) -> Option<AbsolutePathBuf> {
    match value {
        FileSystemSpecialPath::Root
        | FileSystemSpecialPath::Minimal
        | FileSystemSpecialPath::Unknown { .. } => None,
        FileSystemSpecialPath::ProjectRoots { subpath } => {
            let cwd = cwd?;
            match subpath.as_ref() {
                Some(subpath) => Some(AbsolutePathBuf::resolve_path_against_base(
                    subpath,
                    cwd.as_path(),
                )),
                None => Some(cwd.clone()),
            }
        }
        FileSystemSpecialPath::Tmpdir => {
            let tmpdir = std::env::var_os("TMPDIR")?;
            if tmpdir.is_empty() {
                None
            } else {
                let tmpdir = AbsolutePathBuf::from_absolute_path(PathBuf::from(tmpdir)).ok()?;
                Some(tmpdir)
            }
        }
        FileSystemSpecialPath::SlashTmp => None,
    }
}

fn dedup_absolute_paths(
    paths: Vec<AbsolutePathBuf>,
    normalize_effective_paths: bool,
) -> Vec<AbsolutePathBuf> {
    let mut deduped = Vec::with_capacity(paths.len());
    let mut seen = HashSet::new();
    for path in paths {
        let dedup_path = if normalize_effective_paths {
            normalize_effective_absolute_path(path)
        } else {
            path
        };
        if seen.insert(dedup_path.to_path_buf()) {
            deduped.push(dedup_path);
        }
    }
    deduped
}

/// Associate carveouts with only those writable roots that could contain them.
/// Index both the literal and effective names, then keep input carveout order
/// for the rebase and deduplication rules in the projection.
fn writable_root_carveouts<'a>(
    roots: &[(&AbsolutePathBuf, Vec<&AbsolutePathBuf>)],
    carveouts: &[&'a AbsolutePathBuf],
    normalized_paths: &HashMap<&AbsolutePathBuf, AbsolutePathBuf>,
) -> Vec<Vec<&'a AbsolutePathBuf>> {
    let mut literal_roots = RestrictionIndex::<Vec<usize>>::new();
    let mut effective_roots = RestrictionIndex::<Vec<usize>>::new();
    for (i, (root, aliases)) in roots.iter().enumerate() {
        let key = restriction_path_components(root.as_path());
        if root.as_path().parent().is_some() {
            literal_roots
                .entry(restriction_path_components(root.as_path()))
                .or_default()
                .push(i);
            for alias in aliases {
                literal_roots
                    .entry(restriction_path_components(alias.as_path()))
                    .or_default()
                    .push(i);
            }
        }
        effective_roots.entry(key).or_default().push(i);
    }

    let mut by_root = vec![Vec::new(); roots.len()];
    for (position, &path) in carveouts.iter().enumerate() {
        for (candidate, index) in [
            (path, &literal_roots),
            (&normalized_paths[path], &effective_roots),
        ] {
            let components = restriction_path_components(candidate.as_path());
            for depth in 1..components.len() {
                if let Some(root_indices) = index.get(&components[..depth]) {
                    for &i in root_indices {
                        if by_root[i].last().is_none_or(|&(last, _)| last != position) {
                            by_root[i].push((position, path));
                        }
                    }
                }
            }
        }
    }
    by_root
        .into_iter()
        .map(|paths| paths.into_iter().map(|(_, path)| path).collect())
        .collect()
}

fn sorted_absolute_paths(mut paths: Vec<AbsolutePathBuf>) -> Vec<AbsolutePathBuf> {
    paths.sort_by(|left, right| left.as_path().cmp(right.as_path()));
    paths
}

fn sorted_writable_roots(mut roots: Vec<WritableRoot>) -> Vec<WritableRoot> {
    for root in &mut roots {
        root.read_only_subpaths =
            sorted_absolute_paths(std::mem::take(&mut root.read_only_subpaths));
        root.protected_metadata_names.sort();
        root.protected_metadata_names.dedup();
    }
    roots.sort_by(|left, right| left.root.as_path().cmp(right.root.as_path()));
    roots
}

fn normalize_effective_absolute_path(path: AbsolutePathBuf) -> AbsolutePathBuf {
    let raw_path = path.to_path_buf();
    for ancestor in raw_path.ancestors() {
        if std::fs::symlink_metadata(ancestor).is_err() {
            continue;
        }
        let Ok(normalized_ancestor) = canonicalize_preserving_symlinks(ancestor) else {
            continue;
        };
        let Ok(suffix) = raw_path.strip_prefix(ancestor) else {
            continue;
        };
        if let Ok(normalized_path) =
            AbsolutePathBuf::from_absolute_path(normalized_ancestor.join(suffix))
        {
            return normalized_path;
        }
    }
    path
}

// Cache metadata only within the owning policy preparation pass. Do not reuse
// the result across calls where the pointer or its target may have changed.
#[derive(Default)]
pub(crate) struct GitdirCache {
    pointers: HashMap<AbsolutePathBuf, Option<AbsolutePathBuf>>,
}

impl GitdirCache {
    pub(crate) fn default_read_only_subpaths(
        &mut self,
        writable_root: &AbsolutePathBuf,
        protect_missing_dot_codex: bool,
    ) -> Vec<AbsolutePathBuf> {
        let mut subpaths: Vec<AbsolutePathBuf> = Vec::new();
        let top_level_git = writable_root.join(PROTECTED_METADATA_GIT_PATH_NAME);
        // This applies to typical repos (directory .git), worktrees/submodules
        // (file .git with gitdir pointer), and bare repos when the gitdir is the
        // writable root itself.
        let top_level_git_is_file = top_level_git.as_path().is_file();
        let top_level_git_is_dir = top_level_git.as_path().is_dir();
        let should_protect_top_level = top_level_git_is_dir || top_level_git_is_file;
        if should_protect_top_level {
            if top_level_git_is_file
                && let Some(gitdir) = self
                    .pointers
                    .entry(top_level_git.clone())
                    .or_insert_with(|| resolve_gitdir_from_file(&top_level_git))
            {
                subpaths.push(gitdir.clone());
            }
            subpaths.push(top_level_git);
        }

        let top_level_agents = writable_root.join(PROTECTED_METADATA_AGENTS_PATH_NAME);
        if top_level_agents.as_path().is_dir() {
            subpaths.push(top_level_agents);
        }

        // Keep top-level project metadata under .codex read-only to the agent by
        // default. For the workspace root itself, protect it even before the
        // directory exists so first-time creation still goes through the
        // protected-path approval flow.
        let top_level_codex = writable_root.join(PROTECTED_METADATA_CODEX_PATH_NAME);
        if protect_missing_dot_codex || top_level_codex.as_path().is_dir() {
            subpaths.push(top_level_codex);
        }

        dedup_absolute_paths(subpaths, /*normalize_effective_paths*/ false)
    }
}

/// Rebuilds the filesystem policy that legacy sandbox runtimes enforce for a
/// concrete cwd.
///
/// Unlike [`FileSystemSandboxPolicy::from_legacy_sandbox_policy_for_cwd`], this
/// intentionally does not add symbolic project-root metadata carveouts. Legacy
/// runtime expansion only protected `.git`/`.agents` when those paths already
/// existed, so missing-path carveouts still require direct profile enforcement.
fn legacy_runtime_file_system_policy_for_cwd(
    sandbox_policy: &SandboxPolicy,
    cwd: &Path,
    gitdirs: &mut GitdirCache,
) -> FileSystemSandboxPolicy {
    let SandboxPolicy::WorkspaceWrite {
        writable_roots,
        exclude_tmpdir_env_var,
        exclude_slash_tmp,
        ..
    } = sandbox_policy
    else {
        return FileSystemSandboxPolicy::from(sandbox_policy);
    };

    let mut entries = vec![
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Root,
            },
            access: FileSystemAccessMode::Read,
        },
        FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::project_roots(/*subpath*/ None),
            },
            access: FileSystemAccessMode::Write,
        },
    ];

    // Compatibility-only on Windows; do not materialize a POSIX `/tmp` root.
    let _ = exclude_slash_tmp;
    if !*exclude_tmpdir_env_var {
        entries.push(FileSystemSandboxEntry {
            path: FileSystemPath::Special {
                value: FileSystemSpecialPath::Tmpdir,
            },
            access: FileSystemAccessMode::Write,
        });
    }
    entries.extend(
        writable_roots
            .iter()
            .cloned()
            .map(|path| FileSystemSandboxEntry {
                path: FileSystemPath::Path { path },
                access: FileSystemAccessMode::Write,
            }),
    );

    if let Ok(cwd_root) = AbsolutePathBuf::from_absolute_path(cwd) {
        for protected_path in
            gitdirs.default_read_only_subpaths(&cwd_root, /*protect_missing_dot_codex*/ true)
        {
            append_default_read_only_path_if_no_explicit_rule(&mut entries, protected_path);
        }
    }
    for writable_root in writable_roots {
        for protected_path in gitdirs
            .default_read_only_subpaths(writable_root, /*protect_missing_dot_codex*/ false)
        {
            append_default_read_only_path_if_no_explicit_rule(&mut entries, protected_path);
        }
    }

    FileSystemSandboxPolicy::restricted(entries)
}

fn append_default_read_only_project_root_subpath_if_no_explicit_rule(
    entries: &mut Vec<FileSystemSandboxEntry>,
    subpath: impl Into<PathBuf>,
) {
    append_default_read_only_entry_if_no_explicit_rule(
        entries,
        FileSystemPath::Special {
            value: FileSystemSpecialPath::project_roots(Some(subpath.into())),
        },
    );
}

fn append_default_read_only_path_if_no_explicit_rule(
    entries: &mut Vec<FileSystemSandboxEntry>,
    path: AbsolutePathBuf,
) {
    append_default_read_only_entry_if_no_explicit_rule(entries, FileSystemPath::Path { path });
}

fn append_default_read_only_entry_if_no_explicit_rule(
    entries: &mut Vec<FileSystemSandboxEntry>,
    path: FileSystemPath,
) {
    if entries
        .iter()
        .any(|entry| file_system_paths_share_target(&entry.path, &path))
    {
        return;
    }

    entries.push(FileSystemSandboxEntry {
        path,
        access: FileSystemAccessMode::Read,
    });
}

fn metadata_path_name(name: &OsStr) -> Option<&'static str> {
    PROTECTED_METADATA_PATH_NAMES
        .iter()
        .copied()
        .find(|metadata_name| path_component_matches(name, OsStr::new(metadata_name)))
}

fn protected_metadata_names_for_writable_root(
    index: &PathAccessIndex,
    root: &AbsolutePathBuf,
    raw_writable_roots: &[&AbsolutePathBuf],
) -> Vec<String> {
    let mut protected_names = Vec::new();
    for metadata_name in PROTECTED_METADATA_PATH_NAMES {
        let mut metadata_paths = vec![root.join(*metadata_name)];
        metadata_paths.extend(
            raw_writable_roots
                .iter()
                .map(|raw_root| raw_root.join(*metadata_name)),
        );

        if metadata_paths
            .iter()
            .all(|metadata_path| !index.can_write(metadata_path.as_path(), || false))
        {
            protected_names.push((*metadata_name).to_string());
        }
    }
    protected_names
}

fn protected_metadata_names_need_direct_runtime_enforcement(
    writable_roots: &[WritableRoot],
    legacy_policy: &SandboxPolicy,
    cwd: &Path,
    gitdirs: &mut GitdirCache,
) -> bool {
    let legacy_roots = legacy_policy.get_writable_roots_with_gitdirs(cwd, gitdirs);
    writable_roots.iter().any(|writable_root| {
        let Some(legacy_root) = legacy_roots
            .iter()
            .find(|candidate| candidate.root == writable_root.root)
        else {
            return !writable_root.protected_metadata_names.is_empty();
        };

        writable_root
            .protected_metadata_names
            .iter()
            .any(|metadata_name| {
                let metadata_path = writable_root.root.join(metadata_name);
                !legacy_root
                    .read_only_subpaths
                    .iter()
                    .any(|subpath| subpath == &metadata_path)
            })
    })
}

// Git's read_gitfile_gently accepts pointers up to (and including) 1 MiB.
const MAX_GITFILE_SIZE: u64 = 1024 * 1024;

fn resolve_gitdir_from_file(dot_git: &AbsolutePathBuf) -> Option<AbsolutePathBuf> {
    let read_pointer = || -> io::Result<_> {
        let file = std::fs::File::open(dot_git.as_path())?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "not a regular file",
            ));
        }
        if metadata.len() > MAX_GITFILE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gitdir pointer exceeds 1 MiB",
            ));
        }
        let mut contents = Vec::new();
        // Bound the read even if the file grows after the metadata check.
        file.take(MAX_GITFILE_SIZE + 1).read_to_end(&mut contents)?;
        if contents.len() as u64 > MAX_GITFILE_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gitdir pointer exceeds 1 MiB",
            ));
        }
        Ok(contents)
    };
    let contents = match read_pointer() {
        Ok(contents) => contents,
        Err(err) => {
            error!(
                "Failed to read {path} for gitdir pointer: {err}",
                path = dot_git.as_path().display()
            );
            return None;
        }
    };

    // Match Git's delimiter and strip only the CR/LF terminator. Spaces (and
    // non-Unicode bytes on Unix) are part of the target path.
    let mut path_bytes = contents.as_slice();
    while let Some((b'\n' | b'\r', rest)) = path_bytes.split_last() {
        path_bytes = rest;
    }
    let Some(path_bytes) = path_bytes.strip_prefix(b"gitdir: ") else {
        error!(
            "Expected {path} to contain a gitdir pointer, but it did not match `gitdir: <path>`.",
            path = dot_git.as_path().display()
        );
        return None;
    };
    if path_bytes.is_empty() || path_bytes.contains(&0) {
        error!(
            "Expected {path} to contain a nonempty gitdir path without NUL bytes.",
            path = dot_git.as_path().display()
        );
        return None;
    }
    #[cfg(unix)]
    let gitdir_raw = {
        use std::os::unix::ffi::OsStrExt;
        OsStr::from_bytes(path_bytes)
    };
    #[cfg(not(unix))]
    let gitdir_raw = match std::str::from_utf8(path_bytes) {
        Ok(path) => OsStr::new(path),
        Err(err) => {
            error!(
                "Invalid gitdir path encoding in {path}: {err}",
                path = dot_git.as_path().display()
            );
            return None;
        }
    };
    let base = dot_git.as_path().parent()?;
    let gitdir_path = AbsolutePathBuf::resolve_literal_path_against_base(gitdir_raw, base);
    if !gitdir_path.as_path().exists() {
        error!(
            "Resolved gitdir path {path} does not exist.",
            path = gitdir_path.as_path().display()
        );
        return None;
    }
    Some(gitdir_path)
}

