//! Owns turning one enumerated entry into a path and its classification.

use std::io;

use codex_utils_path_uri::PathUri;

use crate::walk::entry::NativeWalkDirectoryEntry;
use crate::walk::entry::WalkDirectoryEntry;
use crate::walk::entry::WalkEntryMetadata;

pub(super) struct ProbedEntry {
    pub(super) file_name: String,
    pub(super) name_is_lossless: bool,
    pub(super) result: io::Result<(PathUri, WalkEntryMetadata)>,
}

pub(super) fn probe_entry(directory: &PathUri, entry: WalkDirectoryEntry) -> ProbedEntry {
    match entry {
        WalkDirectoryEntry::Entry { file_name, metadata } => {
            let result = directory
                .join(&file_name)
                .map(|path| (path, metadata))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error.to_string()));
            ProbedEntry { file_name, name_is_lossless: true, result }
        }
        WalkDirectoryEntry::NativeEntry(entry) => {
            let NativeWalkDirectoryEntry { path, file_name, name_is_lossless, metadata } = *entry;
            ProbedEntry { file_name, name_is_lossless, result: Ok((path, metadata)) }
        }
    }
}
