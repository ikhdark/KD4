//! Defines the filesystem permission overlay in its canonical wire form.

use std::io;
use std::num::NonZeroUsize;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::ser::Serializer;
use ts_rs::TS;

use crate::permissions::FileSystemAccessMode;
use crate::permissions::FileSystemPath;
use crate::permissions::FileSystemSandboxEntry;

#[derive(Debug, Clone, Eq, Hash, PartialEq, TS)]
#[ts(as = "FileSystemPermissionsDe<PathType>")]
pub struct FileSystemPermissions<PathType = AbsolutePathBuf> {
    pub entries: Vec<FileSystemSandboxEntry<PathType>>,
    pub glob_scan_max_depth: Option<NonZeroUsize>,
}

impl<PathType: JsonSchema> JsonSchema for FileSystemPermissions<PathType> {
    fn schema_name() -> String {
        format!("FileSystemPermissions_for_{}", PathType::schema_name())
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        FileSystemPermissionsDe::<PathType>::json_schema(generator)
    }
}

impl From<FileSystemPermissions<AbsolutePathBuf>> for FileSystemPermissions<PathUri> {
    fn from(value: FileSystemPermissions<AbsolutePathBuf>) -> Self {
        FileSystemPermissions {
            entries: value
                .entries
                .into_iter()
                .map(FileSystemSandboxEntry::<PathUri>::from)
                .collect(),
            glob_scan_max_depth: value.glob_scan_max_depth,
        }
    }
}

impl TryFrom<FileSystemPermissions<PathUri>> for FileSystemPermissions<AbsolutePathBuf> {
    type Error = io::Error;

    fn try_from(value: FileSystemPermissions<PathUri>) -> Result<Self, Self::Error> {
        Ok(FileSystemPermissions {
            entries: value
                .entries
                .into_iter()
                .map(FileSystemSandboxEntry::<AbsolutePathBuf>::try_from)
                .collect::<io::Result<_>>()?,
            glob_scan_max_depth: value.glob_scan_max_depth,
        })
    }
}

impl<PathType> Default for FileSystemPermissions<PathType> {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            glob_scan_max_depth: None,
        }
    }
}

pub type LegacyReadWriteRoots<PathType = AbsolutePathBuf> =
    (Option<Vec<PathType>>, Option<Vec<PathType>>);

impl<PathType> FileSystemPermissions<PathType> {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn from_read_write_roots(
        read: Option<Vec<PathType>>,
        write: Option<Vec<PathType>>,
    ) -> Self {
        let mut entries = Vec::new();
        if let Some(read) = read {
            entries.extend(read.into_iter().map(|path| FileSystemSandboxEntry {
                path: FileSystemPath::Path { path },
                access: FileSystemAccessMode::Read,
            }));
        }
        if let Some(write) = write {
            entries.extend(write.into_iter().map(|path| FileSystemSandboxEntry {
                path: FileSystemPath::Path { path },
                access: FileSystemAccessMode::Write,
            }));
        }
        Self {
            entries,
            glob_scan_max_depth: None,
        }
    }


    pub fn legacy_read_write_roots(&self) -> Option<LegacyReadWriteRoots<PathType>>
    where
        PathType: Clone,
    {
        self.as_legacy_permissions(PathType::clone)
            .map(|legacy| (legacy.read, legacy.write))
    }

    fn as_legacy_permissions<'a, T>(
        &'a self,
        mut map_path: impl FnMut(&'a PathType) -> T,
    ) -> Option<LegacyFileSystemPermissions<T>> {
        // Check the representation before building either list, so a late
        // non-legacy entry never allocates or copies a partial legacy view.
        if self.glob_scan_max_depth.is_some()
            || self.entries.iter().any(|entry| {
                !matches!(entry.path, FileSystemPath::Path { .. })
                    || entry.access == FileSystemAccessMode::Deny
            })
        {
            return None;
        }

        let mut read = Vec::new();
        let mut write = Vec::new();

        for entry in &self.entries {
            let FileSystemPath::Path { path } = &entry.path else {
                unreachable!("checked legacy permission path");
            };
            match entry.access {
                FileSystemAccessMode::Read => read.push(map_path(path)),
                FileSystemAccessMode::Write => write.push(map_path(path)),
                FileSystemAccessMode::Deny => unreachable!("checked legacy permission access"),
            }
        }

        Some(LegacyFileSystemPermissions {
            read: (!read.is_empty()).then_some(read),
            write: (!write.is_empty()).then_some(write),
        })
    }
}

#[derive(Debug, Clone, Default, Eq, Hash, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "PathType: Deserialize<'de>"))]
struct LegacyFileSystemPermissions<PathType = AbsolutePathBuf> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    read: Option<Vec<PathType>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    write: Option<Vec<PathType>>,
}

#[derive(Debug, Clone, Default, Eq, Hash, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
#[serde(bound(deserialize = "PathType: Deserialize<'de>"))]
struct CanonicalFileSystemPermissions<PathType = AbsolutePathBuf> {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    entries: Vec<FileSystemSandboxEntry<PathType>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    glob_scan_max_depth: Option<NonZeroUsize>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema, TS)]
#[serde(untagged)]
enum FileSystemPermissionsDe<PathType = AbsolutePathBuf> {
    Canonical(#[ts(inline)] CanonicalFileSystemPermissions<PathType>),
    Legacy(#[ts(inline)] LegacyFileSystemPermissions<PathType>),
}

#[derive(Serialize)]
#[serde(rename = "CanonicalFileSystemPermissions")]
struct CanonicalFileSystemPermissionsRef<'a, PathType> {
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    entries: &'a [FileSystemSandboxEntry<PathType>],
    #[serde(skip_serializing_if = "Option::is_none")]
    glob_scan_max_depth: Option<NonZeroUsize>,
}

impl<PathType: Serialize> Serialize for FileSystemPermissions<PathType> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if let Some(legacy) = self.as_legacy_permissions(|path| path) {
            legacy.serialize(serializer)
        } else {
            CanonicalFileSystemPermissionsRef {
                entries: &self.entries,
                glob_scan_max_depth: self.glob_scan_max_depth,
            }
            .serialize(serializer)
        }
    }
}

impl<'de, PathType> Deserialize<'de> for FileSystemPermissions<PathType>
where
    PathType: Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match FileSystemPermissionsDe::deserialize(deserializer)? {
            FileSystemPermissionsDe::Canonical(CanonicalFileSystemPermissions {
                entries,
                glob_scan_max_depth,
            }) => Ok(Self {
                entries,
                glob_scan_max_depth,
            }),
            FileSystemPermissionsDe::Legacy(LegacyFileSystemPermissions { read, write }) => {
                Ok(Self::from_read_write_roots(read, write))
            }
        }
    }
}
