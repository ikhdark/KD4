//! Owns the filesystem permission rules on the wire.

use std::borrow::Cow;
use std::io;
use std::num::NonZeroUsize;
use std::path::PathBuf;

use codex_protocol::models::FileSystemPermissions as CoreFileSystemPermissions;
use codex_protocol::permissions::FileSystemAccessMode as CoreFileSystemAccessMode;
use codex_protocol::permissions::FileSystemPath as CoreFileSystemPath;
use codex_protocol::permissions::FileSystemSandboxEntry as CoreFileSystemSandboxEntry;
use codex_protocol::permissions::FileSystemSpecialPath as CoreFileSystemSpecialPath;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::Schema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use super::super::shared::v2_enum_from_core;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct AdditionalFileSystemPermissions {
    /// This will be removed in favor of `entries`.
    pub read: Option<Vec<LegacyAppPathString>>,
    /// This will be removed in favor of `entries`.
    pub write: Option<Vec<LegacyAppPathString>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "optional_glob_scan_max_depth_schema")]
    #[ts(optional)]
    pub glob_scan_max_depth: Option<NonZeroUsize>,
    /// A non-null array replaces legacy `read` and `write`, even when empty.
    /// Omission and explicit null both fall back to the legacy fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub entries: Option<Vec<FileSystemSandboxEntry>>,
}

fn optional_glob_scan_max_depth_schema(generator: &mut SchemaGenerator) -> Schema {
    let mut schema = Option::<NonZeroUsize>::json_schema(generator).into_object();
    // Schemars stores numeric bounds as f64, which rounds usize::MAX on 64-bit targets.
    schema
        .extensions
        .insert("maximum".to_owned(), usize::MAX.into());
    schema.into()
}

// TODO(anp): Remove this conversion once core permission paths use PathUri.
impl From<CoreFileSystemPermissions<AbsolutePathBuf>> for AdditionalFileSystemPermissions {
    fn from(value: CoreFileSystemPermissions<AbsolutePathBuf>) -> Self {
        if let Some((read, write)) = value.legacy_read_write_roots() {
            let mut entries = Vec::with_capacity(
                read.as_ref().map_or(0, Vec::len) + write.as_ref().map_or(0, Vec::len),
            );
            // Legacy absolute-path entries are grouped by access, read before write.
            let mut project = |paths: Option<Vec<AbsolutePathBuf>>, access: FileSystemAccessMode| {
                paths.map(|paths| {
                    paths.iter().map(|path| {
                        let path = LegacyAppPathString::from_abs_path(path);
                        entries.push(FileSystemSandboxEntry {
                            path: FileSystemPath::Path { path: path.clone() },
                            access,
                        });
                        path
                    }).collect()
                })
            };
            Self {
                read: project(read, FileSystemAccessMode::Read),
                write: project(write, FileSystemAccessMode::Write),
                glob_scan_max_depth: None,
                entries: Some(entries),
            }
        } else {
            Self {
                read: None,
                write: None,
                glob_scan_max_depth: value.glob_scan_max_depth,
                entries: Some(
                    value
                        .entries
                        .into_iter()
                        .map(FileSystemSandboxEntry::from)
                        .collect(),
                ),
            }
        }
    }
}

impl From<CoreFileSystemPermissions<PathUri>> for AdditionalFileSystemPermissions {
    fn from(value: CoreFileSystemPermissions<PathUri>) -> Self {
        let (read, write) = value.legacy_read_write_roots().unwrap_or_default();
        Self {
            read: read.map(|paths| paths.into_iter().map(Into::into).collect()),
            write: write.map(|paths| paths.into_iter().map(Into::into).collect()),
            glob_scan_max_depth: value.glob_scan_max_depth,
            entries: Some(value.entries.into_iter().map(FileSystemSandboxEntry::from).collect()),
        }
    }
}

impl AdditionalFileSystemPermissions {
    pub(super) fn into_core_uri(self, cwd: &PathUri) -> io::Result<CoreFileSystemPermissions<PathUri>> {
        self.into_core(
            |entry| entry.into_core_uri(cwd),
            |path| resolve_api_path_uri(path, cwd),
        )
    }

    pub(super) fn into_core<P>(
        self,
        convert_entry: impl Fn(FileSystemSandboxEntry) -> io::Result<CoreFileSystemSandboxEntry<P>>,
        resolve: impl Fn(LegacyAppPathString) -> io::Result<P>,
    ) -> io::Result<CoreFileSystemPermissions<P>> {
        // Explicit entries, even an empty list, supersede the legacy path lists.
        if let Some(entries) = self.entries {
            return Ok(CoreFileSystemPermissions {
                entries: entries.into_iter().map(convert_entry).collect::<io::Result<_>>()?,
                glob_scan_max_depth: self.glob_scan_max_depth,
            });
        }
        let roots = |paths: Option<Vec<LegacyAppPathString>>| {
            paths.map(|paths| paths.into_iter().map(&resolve).collect::<io::Result<Vec<_>>>())
                .transpose()
        };
        let mut permissions = CoreFileSystemPermissions::from_read_write_roots(
            roots(self.read)?,
            roots(self.write)?,
        );
        permissions.glob_scan_max_depth = self.glob_scan_max_depth;
        Ok(permissions)
    }
}

fn resolve_api_path_uri(path: LegacyAppPathString, cwd: &PathUri) -> io::Result<PathUri> {
    path.to_inferred_path_uri()
        .or_else(|| PathUri::parse(path.as_str()).ok())
        .map(Ok)
        .unwrap_or_else(|| {
            cwd.join(path.as_str())
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))
        })
}

fn resolve_native_path(path: LegacyAppPathString) -> io::Result<AbsolutePathBuf> {
    path.to_path_uri(PathConvention::native())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?
        .to_abs_path()
}

// TODO(anp): Remove this conversion once core permission paths use PathUri.
impl TryFrom<AdditionalFileSystemPermissions> for CoreFileSystemPermissions<AbsolutePathBuf> {
    type Error = io::Error;

    fn try_from(value: AdditionalFileSystemPermissions) -> Result<Self, Self::Error> {
        value.into_core(CoreFileSystemSandboxEntry::<AbsolutePathBuf>::try_from, resolve_native_path)
    }
}

v2_enum_from_core!(
    #[schemars(rename = "V2FileSystemAccessMode")]
    pub enum FileSystemAccessMode from CoreFileSystemAccessMode {
        Read,
        Write,
        Deny
    }
);

#[derive(Serialize, Debug, Clone, PartialEq, Eq, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[ts(tag = "kind")]
#[ts(export_to = "v2/")]
pub enum FileSystemSpecialPath {
    Root,
    Minimal,
    ProjectRoots {
        subpath: Option<PathBuf>,
    },
    Tmpdir,
    Unknown {
        path: String,
        subpath: Option<PathBuf>,
    },
}

// Serde's internally tagged unit variants ignore extra fields. Empty struct
// variants enforce the closed input shape without changing the public Rust or
// TypeScript type. An explicit legacy variant also makes the alias visible in
// the input schema, while serialization continues to emit only project_roots.
#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "V2FileSystemSpecialPath")]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum FileSystemSpecialPathInput {
    Root {},
    Minimal {},
    ProjectRoots {
        subpath: Option<PathBuf>,
    },
    Tmpdir {},
    Unknown {
        path: String,
        subpath: Option<PathBuf>,
    },
    CurrentWorkingDirectory {
        subpath: Option<PathBuf>,
    },
}

impl<'de> Deserialize<'de> for FileSystemSpecialPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Ok(match FileSystemSpecialPathInput::deserialize(deserializer)? {
            FileSystemSpecialPathInput::Root {} => Self::Root,
            FileSystemSpecialPathInput::Minimal {} => Self::Minimal,
            FileSystemSpecialPathInput::ProjectRoots { subpath }
            | FileSystemSpecialPathInput::CurrentWorkingDirectory { subpath } => {
                Self::ProjectRoots { subpath }
            }
            FileSystemSpecialPathInput::Tmpdir {} => Self::Tmpdir,
            FileSystemSpecialPathInput::Unknown { path, subpath } => Self::Unknown { path, subpath },
        })
    }
}

impl JsonSchema for FileSystemSpecialPath {
    fn schema_name() -> String {
        FileSystemSpecialPathInput::schema_name()
    }

    fn schema_id() -> Cow<'static, str> {
        FileSystemSpecialPathInput::schema_id()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        FileSystemSpecialPathInput::json_schema(generator)
    }
}

impl From<CoreFileSystemSpecialPath> for FileSystemSpecialPath {
    fn from(value: CoreFileSystemSpecialPath) -> Self {
        match value {
            CoreFileSystemSpecialPath::Root => Self::Root,
            CoreFileSystemSpecialPath::Minimal => Self::Minimal,
            CoreFileSystemSpecialPath::ProjectRoots { subpath } => Self::ProjectRoots { subpath },
            CoreFileSystemSpecialPath::Tmpdir => Self::Tmpdir,
            CoreFileSystemSpecialPath::Unknown { path, subpath } => Self::Unknown { path, subpath },
        }
    }
}

impl From<FileSystemSpecialPath> for CoreFileSystemSpecialPath {
    fn from(value: FileSystemSpecialPath) -> Self {
        match value {
            FileSystemSpecialPath::Root => Self::Root,
            FileSystemSpecialPath::Minimal => Self::Minimal,
            FileSystemSpecialPath::ProjectRoots { subpath } => Self::ProjectRoots { subpath },
            FileSystemSpecialPath::Tmpdir => Self::Tmpdir,
            FileSystemSpecialPath::Unknown { path, subpath } => Self::Unknown { path, subpath },
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[schemars(rename = "V2FileSystemPath")]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
// TODO(anp): Rename this type to distinguish it from the generic protocol FileSystemPath.
pub enum FileSystemPath {
    Path { path: LegacyAppPathString },
    GlobPattern { pattern: String },
    Special { value: FileSystemSpecialPath },
}

// TODO(anp): Remove this conversion once core permission paths use PathUri.
impl From<CoreFileSystemPath<AbsolutePathBuf>> for FileSystemPath {
    fn from(value: CoreFileSystemPath<AbsolutePathBuf>) -> Self {
        match value {
            CoreFileSystemPath::Path { path } => Self::Path {
                path: LegacyAppPathString::from_abs_path(&path),
            },
            CoreFileSystemPath::GlobPattern { pattern } => Self::GlobPattern { pattern },
            CoreFileSystemPath::Special { value } => Self::Special {
                value: value.into(),
            },
        }
    }
}

impl From<CoreFileSystemPath<PathUri>> for FileSystemPath {
    fn from(value: CoreFileSystemPath<PathUri>) -> Self {
        match value {
            CoreFileSystemPath::Path { path } => Self::Path { path: path.into() },
            CoreFileSystemPath::GlobPattern { pattern } => Self::GlobPattern { pattern },
            CoreFileSystemPath::Special { value } => Self::Special {
                value: value.into(),
            },
        }
    }
}

impl FileSystemPath {
    pub(super) fn into_core_uri(self, cwd: &PathUri) -> io::Result<CoreFileSystemPath<PathUri>> {
        Ok(match self {
            Self::Path { path } => CoreFileSystemPath::Path {
                path: resolve_api_path_uri(path, cwd)?,
            },
            Self::GlobPattern { pattern } => CoreFileSystemPath::GlobPattern { pattern },
            Self::Special { value } => CoreFileSystemPath::Special {
                value: value.into(),
            },
        })
    }
}

// TODO(anp): Remove this conversion once core permission paths use PathUri.
impl TryFrom<FileSystemPath> for CoreFileSystemPath<AbsolutePathBuf> {
    type Error = io::Error;

    fn try_from(value: FileSystemPath) -> Result<Self, Self::Error> {
        Ok(match value {
            FileSystemPath::Path { path } => Self::Path {
                path: resolve_native_path(path)?,
            },
            FileSystemPath::GlobPattern { pattern } => Self::GlobPattern { pattern },
            FileSystemPath::Special { value } => Self::Special {
                value: value.into(),
            },
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[schemars(rename = "V2FileSystemSandboxEntry")]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct FileSystemSandboxEntry {
    pub path: FileSystemPath,
    pub access: FileSystemAccessMode,
}

// TODO(anp): Remove this conversion once core permission paths use PathUri.
impl From<CoreFileSystemSandboxEntry<AbsolutePathBuf>> for FileSystemSandboxEntry {
    fn from(value: CoreFileSystemSandboxEntry<AbsolutePathBuf>) -> Self {
        Self {
            path: value.path.into(),
            access: value.access.into(),
        }
    }
}

impl From<CoreFileSystemSandboxEntry<PathUri>> for FileSystemSandboxEntry {
    fn from(value: CoreFileSystemSandboxEntry<PathUri>) -> Self {
        Self {
            path: value.path.into(),
            access: value.access.into(),
        }
    }
}

impl FileSystemSandboxEntry {
    pub(super) fn into_core_uri(self, cwd: &PathUri) -> io::Result<CoreFileSystemSandboxEntry<PathUri>> {
        Ok(CoreFileSystemSandboxEntry {
            path: self.path.into_core_uri(cwd)?,
            access: self.access.to_core(),
        })
    }
}

impl TryFrom<FileSystemSandboxEntry> for CoreFileSystemSandboxEntry<AbsolutePathBuf> {
    type Error = io::Error;

    fn try_from(value: FileSystemSandboxEntry) -> Result<Self, Self::Error> {
        Ok(Self {
            path: value.path.try_into()?,
            access: value.access.to_core(),
        })
    }
}
