//! Owns the entries, limits and cursors of a directory listing.

use std::io;

use super::executor::FileSystemResult;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadDirectoryEntry {
    pub file_name: String,
    pub is_directory: bool,
    pub is_file: bool,
}

/// Default entry budget for opt-in directory pages.
pub const DEFAULT_READ_DIRECTORY_PAGE_LIMIT: u32 = 256;

pub const MAX_READ_DIRECTORY_PAGE_CURSOR_BYTES: usize = 6 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadDirectoryPageOptions {
    pub limit: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

impl ReadDirectoryPageOptions {
    pub fn validate(&self) -> FileSystemResult<()> {
        if !(1..=1024).contains(&self.limit) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory page limit must be between 1 and 1024",
            ));
        }
        if self.cursor.as_ref().is_some_and(|cursor| {
            cursor.is_empty() || cursor.len() > MAX_READ_DIRECTORY_PAGE_CURSOR_BYTES
        }) {
            return Err(invalid_directory_page_cursor());
        }
        Ok(())
    }
}

/// Direct children in UTF-8 name order. Pages are live reads, not a snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadDirectoryPage {
    pub entries: Vec<ReadDirectoryEntry>,
    pub next_cursor: Option<String>,
}

/// A producer-bounded directory read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadDirectoryOutcome<T = ReadDirectoryEntry> {
    pub entries: Vec<T>,
    /// Number of raw directory entries consumed from the filesystem.
    pub entries_examined: usize,
    /// Whether the read stopped because it exhausted its entry budget.
    ///
    /// This is conservative: it may be true when the directory contains
    /// exactly `entries_examined` entries.
    pub limit_reached: bool,
}

pub fn invalid_directory_page_cursor() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid directory page cursor")
}
