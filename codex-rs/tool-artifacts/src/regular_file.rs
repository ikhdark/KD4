//! Owns opening an artifact file without following a link.

use std::fs::File;
use std::path::Path;

use super::read_error::ReadToolOutputError;

pub(super) fn open_regular_artifact(path: &Path) -> Result<(File, u64), ReadToolOutputError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    configure_no_follow_open(&mut options);
    let file = options.open(path).map_err(map_artifact_open_error)?;
    let metadata = file.metadata().map_err(ReadToolOutputError::inspect_failed)?;
    if !metadata.is_file() || metadata_is_reparse_point(&metadata) {
        return Err(ReadToolOutputError::Expired);
    }
    Ok((file, metadata.len()))
}

fn map_artifact_open_error(error: std::io::Error) -> ReadToolOutputError {
    if error.kind() == std::io::ErrorKind::NotFound
        || error.raw_os_error().is_some_and(is_no_follow_error)
    {
        ReadToolOutputError::Expired
    } else {
        ReadToolOutputError::Io(format!("failed to open artifact: {error}"))
    }
}

#[cfg(windows)]
pub(super) fn configure_no_follow_open(options: &mut std::fs::OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;

    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
}

#[cfg(unix)]
pub(super) fn configure_no_follow_open(options: &mut std::fs::OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;

    options.custom_flags(libc::O_NOFOLLOW);
}

#[cfg(not(any(unix, windows)))]
pub(super) fn configure_no_follow_open(_options: &mut std::fs::OpenOptions) {}

#[cfg(windows)]
fn is_no_follow_error(_raw_os_error: i32) -> bool {
    false
}

#[cfg(unix)]
fn is_no_follow_error(raw_os_error: i32) -> bool {
    raw_os_error == libc::ELOOP
}

#[cfg(not(any(unix, windows)))]
fn is_no_follow_error(_raw_os_error: i32) -> bool {
    false
}

#[cfg(windows)]
pub(super) fn metadata_is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
pub(super) fn metadata_is_reparse_point(_metadata: &std::fs::Metadata) -> bool {
    false
}
