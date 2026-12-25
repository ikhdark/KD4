//! Owns turning one enumerated entry into a path and its classification.

use std::io;

use codex_utils_path_uri::PathUri;

use crate::ExecutorFileSystem;
use crate::FileSystemSandboxContext;
use crate::walk::entry::NativeWalkDirectoryEntry;
use crate::walk::entry::WalkDirectoryEntry;
use crate::walk::entry::WalkEntryMetadata;

pub(super) struct ProbedEntry {
    pub(super) file_name: String,
    pub(super) name_is_lossless: bool,
    /// An outer error has no usable path; an inner one belongs to the path.
    pub(super) result: io::Result<(PathUri, io::Result<WalkEntryMetadata>)>,
}

pub(super) async fn probe_entry<F: ExecutorFileSystem + ?Sized>(
    file_system: &F,
    directory: &PathUri,
    entry: WalkDirectoryEntry,
    no_follow: bool,
    read_metadata: bool,
    sandbox: Option<&FileSystemSandboxContext>,
) -> ProbedEntry {
    let (file_name, name_is_lossless, mut retained_metadata, native_path) =
        match entry {
            WalkDirectoryEntry::Entry {
                file_name,
                metadata,
            } => (file_name, true, metadata, None),
            WalkDirectoryEntry::NativeEntry(entry) => {
                let NativeWalkDirectoryEntry {
                    path,
                    file_name,
                    name_is_lossless,
                    metadata,
                } = *entry;
                (file_name, name_is_lossless, metadata, Some(path))
            }
            WalkDirectoryEntry::Error { path, message } => {
                return ProbedEntry {
                    file_name: String::new(),
                    name_is_lossless: false,
                    result: Ok((path, Err(io::Error::other(message)))),
                };
            }
            WalkDirectoryEntry::UnrepresentableName { escaped_name } => {
                return ProbedEntry {
                    file_name: String::new(),
                    name_is_lossless: false,
                    result: Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "unrepresentable native entry name: {escaped_name}"
                        ),
                    )),
                };
            }
        };
    let path = match native_path {
        Some(path) => Ok(path),
        None => directory.join(&file_name).map_err(|error| {
            io::Error::new(io::ErrorKind::InvalidInput, error.to_string())
        }),
    };
    match path {
        Ok(path) => {
            let metadata = match retained_metadata.take() {
                Some(metadata) => Ok(metadata),
                None if no_follow => Err(io::Error::other("entry classification unavailable from no-follow enumeration; no target probe performed")),
                None => file_system
                    .get_metadata(&path, sandbox)
                    .await
                    .map(|metadata| WalkEntryMetadata::from_probe(metadata, read_metadata)),
            };
            ProbedEntry { file_name, name_is_lossless, result: Ok((path, metadata)) }
        }
        Err(error) => ProbedEntry { file_name, name_is_lossless, result: Err(error) },
    }
}
