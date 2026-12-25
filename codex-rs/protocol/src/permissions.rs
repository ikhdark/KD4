//! The filesystem and network sandbox policy types with their whole-disk queries.

use std::cell::OnceCell;
use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::str::FromStr;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_preserving_symlinks;
use codex_utils_path_uri::PathUri;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use strum_macros::Display;
use ts_rs::TS;

mod access;
pub(crate) mod legacy;
mod projection;
mod protected_metadata;
mod workspace_roots;

pub use access::PreparedFileSystemAccess;
pub use access::ReadDenyMatcher;
pub use protected_metadata::PROTECTED_METADATA_PATH_NAMES;
pub use workspace_roots::escape_glob_literal_path;
pub use workspace_roots::project_roots_glob_pattern;
pub(crate) use protected_metadata::GitdirCache;
use protected_metadata::dedup_absolute_paths;
use workspace_roots::ResolvedFileSystemEntry;
use workspace_roots::resolve_file_system_special_path;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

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

impl FromStr for NetworkSandboxPolicy {
    type Err = serde_json::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(s)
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
    ProjectRoots {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        subpath: Option<PathBuf>,
    },
    Tmpdir,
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

impl FromStr for FileSystemSandboxPolicy {
    type Err = serde_json::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        serde_json::from_str(s)
    }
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

            let (writes, writes_root) = write_targets.get_or_init(|| {
                let writes: HashSet<_> = self.entries.iter()
                    .filter(|entry| entry.access.can_write())
                    .map(|entry| &entry.path)
                    .collect();
                let writes_root = writes.contains(&FileSystemPath::Special {
                    value: FileSystemSpecialPath::Root,
                });
                (writes, writes_root)
            });
            !writes.contains(&entry.path)
                && !matches!(&entry.path, FileSystemPath::Path { path }
                    if *writes_root && path.as_path().parent().is_none())
        })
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
