//! Exclusive rewrite and recovery when staged security installation is denied.

use super::FileMutationOutcome;
use super::PinnedMutationTarget;
use super::preimage_matches;
use crate::handle_info::file_information;
use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;
use std::path::Path;
use std::path::PathBuf;
use windows_sys::Win32::Foundation::ERROR_INVALID_OWNER;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Storage::FileSystem::DELETE;

/// The token cannot give a new file the old object's owner or DACL: setting
/// them needs WRITE_OWNER and WRITE_DAC on the staged file, and an owner other
/// than the token's own identities is not assignable without SeRestorePrivilege.
pub(super) fn security_install_denied(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::PermissionDenied
        || error.raw_os_error() == Some(ERROR_INVALID_OWNER as i32)
}

/// Fallback for tokens that cannot install the old object's security on a new
/// file. A write-restricted sandbox token stages a file owned by the sandbox
/// identity, and its writable-root grants carry neither WRITE_OWNER nor
/// WRITE_DAC, so the replaced file's owner and DACL cannot be reproduced.
///
/// The old object itself receives the new bytes instead, so its owner, group,
/// DACL, attributes and streams never change. No other handle with data access
/// can coexist with the exclusive handle, so nobody observes partial bytes. The
/// bytes change only while the object is captured under a recovery name, so the
/// name never shows a torn file and a competing creator is never replaced. A
/// complete preimage copy exists until the object is republished, so a killed
/// writer cannot lose the original bytes. Linked objects keep the fail-closed
/// error: an in-place rewrite would also change their other names.
pub(super) fn rewrite_captured_original(
    parent: &Path,
    target: &PinnedMutationTarget,
    expected: &[u8],
    replacement: &[u8],
    denied: io::Error,
) -> io::Result<FileMutationOutcome> {
    let file = match target.open(GENERIC_READ | GENERIC_WRITE | DELETE, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(FileMutationOutcome::Conflict);
        }
        // Another open handle: keep the fail-closed result instead of waiting.
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
            return Err(io::Error::new(
                denied.kind(),
                format!("{denied}; in-place rewrite needs exclusive access: {error}"),
            ));
        }
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("opening original for in-place rewrite: {error}"),
            ));
        }
    };
    // The pin closed before this exclusive open: compare again under this handle.
    if !preimage_matches(&file, expected)? {
        return Ok(FileMutationOutcome::Conflict);
    }
    if file_information(&file)?.nNumberOfLinks != 1 {
        return Err(denied);
    }
    let mut preimage = crate::file_security::create_preimage_with_source_dacl(&file, parent)
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("creating source-DACL preimage: {error}"),
            )
        })?;
    preimage.write_all(expected).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("writing source-DACL preimage: {error}"),
        )
    })?;
    // Capture: the name stays absent until this same object is published back.
    let retained = target.capture(&file, parent)?;
    let failure = match overwrite(&file, replacement) {
        Ok(()) => match target.publish(&file) {
            Ok(()) => return Ok(FileMutationOutcome::Committed),
            Err(error) => error,
        },
        Err(error) => error,
    };
    restore_captured_original(&file, target, retained, expected, preimage, failure)
}

/// After a failure inside the capture interval, puts the original bytes back
/// into the actual object and republishes it. Whenever the name is not restored,
/// that actual object is the recovery object; the complete preimage copy is kept
/// beside it only when the object itself could not be restored.
fn restore_captured_original(
    file: &File,
    target: &PinnedMutationTarget,
    retained: PathBuf,
    expected: &[u8],
    preimage: crate::file_security::SourceDaclPreimage,
    failure: io::Error,
) -> io::Result<FileMutationOutcome> {
    if let Err(restore) = overwrite(file, expected) {
        let copy = keep_preimage_copy(preimage);
        return Ok(FileMutationOutcome::RecoveryRequired {
            retained_path: retained,
            message: format!(
                "{failure}; restoring the original bytes failed ({restore}); the retained file may hold replacement bytes; the complete original bytes are at {}",
                copy.display()
            ),
        });
    }
    match target.publish(file) {
        // Fully rolled back: the same object holds the same bytes at its name.
        Ok(()) => Err(failure),
        Err(publish) => Ok(FileMutationOutcome::RecoveryRequired {
            retained_path: retained,
            message: format!("{failure}; republishing the restored original failed: {publish}"),
        }),
    }
}

/// Keeps the complete preimage copy even if clearing its temporary attribute fails.
fn keep_preimage_copy(copy: crate::file_security::SourceDaclPreimage) -> PathBuf {
    match copy.into_temp_path().keep() {
        Ok(path) => path,
        Err(error) => {
            let mut path = error.path;
            path.disable_cleanup(true);
            path.to_path_buf()
        }
    }
}

/// Writes `bytes` over the whole object through `file`. Growing first allocates
/// the space, so a full volume normally fails before any existing byte changes.
fn overwrite(file: &File, bytes: &[u8]) -> io::Result<()> {
    let length = bytes.len() as u64;
    if file.metadata()?.len() < length {
        file.set_len(length)?;
    }
    let mut written = 0;
    while written < bytes.len() {
        match file.seek_write(&bytes[written..], written as u64) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => written += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    file.set_len(length)
}
