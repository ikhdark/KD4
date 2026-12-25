//! Owns the identity of a retained preimage until it is restored or discarded.

use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;

use crate::directory_guard::normalize_guarded_path;
use crate::directory_guard::open_pinned_existing;
use crate::handle_info::file_information;
use crate::handle_info::native_file_identity;
use super::FileMutationOutcome;
use super::PinnedMutationTarget;
use super::mutation_file_name;
use super::native_handle::delete_handle;
use super::preimage_matches;
use super::retry_transient_denial;

/// Identity of an actual deleted object, not a byte-copy rollback preimage.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetainedFile {
    pub path: PathBuf,
    pub(super) identity: RetainedFileIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "format", rename_all = "camelCase")]
pub(super) enum RetainedFileIdentity {
    FileIdInfoV2 { volume: u64, id: [u8; 16] },
    FatIndexV2 { volume: u32, index: u64 },
}

pub(super) fn unidentified_capture(retained_path: PathBuf, error: io::Error) -> FileMutationOutcome {
    FileMutationOutcome::RecoveryRequired {
        retained_path,
        message: format!("could not identify the captured file after rename: {error}"),
    }
}

pub(super) fn retained_identity(file: &File) -> io::Result<RetainedFileIdentity> {
    if let Ok(info) = native_file_identity(file)
        && info.file_id != [0; 16]
    {
        return Ok(RetainedFileIdentity::FileIdInfoV2 {
            volume: info.volume_serial_number,
            id: info.file_id,
        });
    }

    let handle = file.as_raw_handle() as HANDLE;
    // Only fall back where the legacy index identifies the file on this volume.
    // In particular, ReFS cannot safely use the legacy 64-bit field.
    let mut filesystem = [0u16; 32];
    // SAFETY: The filesystem-name output is writable; all other outputs are optional.
    if unsafe {
        GetVolumeInformationByHandleW(
            handle,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let end = filesystem.iter().position(|unit| *unit == 0).unwrap_or(filesystem.len());
    if !matches!(String::from_utf16_lossy(&filesystem[..end]).as_str(), "FAT" | "FAT32" | "exFAT") {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "filesystem did not provide a full file ID"));
    }

    let info = file_information(file)?;
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if index == 0 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "filesystem did not provide a file index"));
    }
    Ok(RetainedFileIdentity::FatIndexV2 { volume: info.dwVolumeSerialNumber, index })
}

pub(super) fn settle_retained(
    path: &Path,
    target: &mut PinnedMutationTarget,
    retained: &RetainedFile,
    bytes: &[u8],
    restore: bool,
    expected: Option<&[u8]>,
) -> io::Result<FileMutationOutcome> {
    let mut displaced_effect = false;
    let result = (|| {
        let parent = path
            .parent()
            .ok_or_else(|| io::Error::other("missing original parent"))?;
        if retained.path.parent() != Some(parent)
            || !retained
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with(".codex-patch-recovery-"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "retained object is outside its original recovery namespace",
            ));
        }
        let retained_name = normalize_guarded_path(&retained.path)?;
        let retained_name = mutation_file_name(&retained_name)?;
        let file = retry_transient_denial(|| {
            open_pinned_existing(
                &target.directory,
                retained_name,
                GENERIC_READ | DELETE,
                FILE_SHARE_READ,
                false,
            )
        })?;
        if retained_identity(&file)? != retained.identity
            || !preimage_matches(&file, bytes)?
        {
            return Err(io::Error::other(
                "retained object identity or bytes changed; refusing settlement",
            ));
        }
        if restore {
            let displaced = if let Some(expected) = expected {
                let current = target.open(GENERIC_READ | DELETE, FILE_SHARE_READ)?;
                if !preimage_matches(&current, expected)? {
                    return Ok(FileMutationOutcome::Conflict);
                }
                if !target.bind_leaf(Some(&current))? {
                    return Ok(FileMutationOutcome::Conflict);
                }
                let captured = target.capture(&current, parent)?;
                displaced_effect = true;
                Some((current, captured))
            } else {
                None
            };
            // NO replace-existing, including a nonparticipating creator after deletion.
            if let Err(error) = retry_transient_denial(|| target.publish(&file)) {
                return Err(io::Error::other(format!(
                    "{error}; displaced replacement retained at {:?}",
                    displaced.as_ref().map(|(_, path)| path)
                )));
            }
            if let Some((current, captured)) = displaced
                && let Err(error) = retry_transient_denial(|| delete_handle(&current))
            {
                return Ok(FileMutationOutcome::CommittedCleanupRequired {
                    retained_path: captured,
                    message: format!("original restored but replacement cleanup failed: {error}"),
                });
            }
        } else {
            retry_transient_denial(|| delete_handle(&file))?;
        }
        Ok(FileMutationOutcome::Committed)
    })();
    match result {
        Ok(outcome) => Ok(outcome),
        Err(error) if !displaced_effect && target.endpoint.is_some()
            && crate::is_guarded_path_mismatch(&error) => Ok(FileMutationOutcome::Conflict),
        Err(error) if !displaced_effect => Err(error),
        Err(error) => Ok(FileMutationOutcome::RecoveryRequired {
            retained_path: retained.path.clone(),
            message: error.to_string(),
        }),
    }
}
