//! Owns turning native directory entries into listing entries with bounded examination.

use std::path::Path;

use tokio::io;
use tokio_util::sync::CancellationToken;

use crate::ReadDirectoryEntry;
use crate::ReadDirectoryOutcome;
use super::check_file_system_cancelled;

pub(super) fn directory_entry(
    name: std::ffi::OsString,
    metadata: Option<&std::fs::Metadata>,
    is_symlink: Option<bool>,
    error: Option<&io::Error>,
) -> io::Result<Option<ReadDirectoryEntry>> {
    // A display approximation must never become another entry's identity.
    let file_name = name.into_string().map_err(|name| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("directory entry has an unrepresentable native name: {name:?}"),
        )
    })?;
    if let Some(error) = error
        && !(is_symlink == Some(true) && error.kind() == io::ErrorKind::NotFound)
    {
        return Err(io::Error::new(error.kind(), format!("cannot classify directory entry {file_name:?}: {error}")));
    }
    Ok(Some(ReadDirectoryEntry {
        file_name,
        is_directory: metadata.is_some_and(std::fs::Metadata::is_dir),
        is_file: metadata.is_some_and(std::fs::Metadata::is_file),
    }))
}

pub(super) fn directory_entry_metadata(
    entry: &std::fs::DirEntry,
    follow_symlinks: bool,
) -> (Option<bool>, io::Result<std::fs::Metadata>) {
    // Windows DirEntry metadata describes the link itself. Only legacy or
    // explicitly following consumers may query a link's target.
    let is_symlink = entry
        .file_type()
        .ok()
        .map(|file_type| file_type.is_symlink());
    let metadata = match (follow_symlinks, is_symlink) {
        (true, Some(true) | None) => std::fs::metadata(entry.path()),
        _ => entry.metadata(),
    };
    (is_symlink, metadata)
}

pub(super) fn read_directory_sync<T>(
    path: &Path,
    max_entries: Option<usize>,
    cancel: &CancellationToken,
    follow_symlinks: bool,
    mut classify: impl FnMut(
        std::ffi::OsString,
        Option<&std::fs::Metadata>,
        Option<bool>,
        Option<&io::Error>,
    ) -> io::Result<Option<T>>,
) -> io::Result<ReadDirectoryOutcome<T>> {
    check_file_system_cancelled(cancel)?;
    let mut entries = Vec::new();
    let mut entries_examined = 0;
    let mut read_dir = std::fs::read_dir(path)?;
    while max_entries.is_none_or(|limit| entries_examined < limit) {
        check_file_system_cancelled(cancel)?;
        let Some(entry) = read_dir.next() else {
            return Ok(ReadDirectoryOutcome {
                entries,
                entries_examined,
                limit_reached: false,
            });
        };
        let entry = entry?;
        entries_examined += 1;
        let (is_symlink, metadata) = directory_entry_metadata(&entry, follow_symlinks);
        if let Some(entry) = classify(
            entry.file_name(),
            metadata.as_ref().ok(),
            is_symlink,
            metadata.as_ref().err(),
        )? {
            entries.push(entry);
        }
    }
    Ok(ReadDirectoryOutcome {
        entries,
        entries_examined,
        limit_reached: true,
    })
}
