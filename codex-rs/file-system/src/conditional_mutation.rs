mod rewrite;

use self::rewrite::rewrite_captured_original;
use self::rewrite::security_install_denied;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::io::{self};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::path::PathBuf;
use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
use windows_sys::Win32::Foundation::GENERIC_READ;
use windows_sys::Win32::Foundation::GENERIC_WRITE;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_RENAME_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;

use crate::directory_guard::create_pinned_new;
use crate::directory_guard::lock_normalized_directory_chain;
use crate::directory_guard::missing_guarded_root;
use crate::directory_guard::normalize_guarded_path;
use crate::directory_guard::open_pinned_existing;
use crate::handle_info::native_file_identity;
use crate::handle_info::file_information;

/// Outcome of enforcing a preimage and applying a conditional file mutation.
#[derive(Debug)]
pub enum FileMutationOutcome {
    /// The operation succeeded. For an unretained Windows deletion, existing
    /// handles can keep the name delete-pending after the disposition is set.
    Committed,
    /// Native postimage observed on the publication handle, never by reopening a path.
    CommittedObject {
        endpoint: codex_utils_path_uri::PathUri,
        object: String,
        original: Option<RetainedFile>,
    },
    CommittedRetained {
        file: RetainedFile,
    },
    Unchanged,
    Conflict,
    /// Publication or rollback did not complete. Do not retry or restore over
    /// a competing writer. The retained path is the actual displaced object.
    RecoveryRequired {
        retained_path: PathBuf,
        message: String,
    },
    /// Publication completed, but disposal of the displaced object failed.
    /// The requested change must not be replayed to settle this cleanup.
    CommittedCleanupRequired {
        retained_path: PathBuf,
        message: String,
    },
}

/// Identity of an actual deleted object, not a byte-copy rollback preimage.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RetainedFile {
    pub path: PathBuf,
    identity: RetainedFileIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "format", rename_all = "camelCase")]
enum RetainedFileIdentity {
    FileIdInfoV2 { volume: u64, id: [u8; 16] },
    FatIndexV2 { volume: u32, index: u64 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "file", rename_all = "camelCase")]
pub enum FileMutationRetention {
    #[default]
    None,
    RetainDeleted,
    RetainReplaced,
    /// Ordinary patch publication may follow an existing final link for an
    /// update, but must still open the verified endpoint. A vacant move also
    /// pins its source (requested path, verified endpoint, expected bytes).
    PatchPublish {
        endpoint: codex_utils_path_uri::PathUri,
        copy_source_security: Option<(
            codex_utils_path_uri::PathUri,
            codex_utils_path_uri::PathUri,
            Vec<u8>,
        )>,
    },
    GuardedObject { endpoint: codex_utils_path_uri::PathUri, object: String },
    /// Bind publication and rollback to the exact opened endpoint, not a lexical alias.
    GuardedPublish(codex_utils_path_uri::PathUri),
    GuardedRollback {
        endpoint: codex_utils_path_uri::PathUri,
        object: Option<String>,
        original: Option<RetainedFile>,
    },
    CopySourceSecurity {
        source: codex_utils_path_uri::PathUri,
        expected: Vec<u8>,
    },
    RestoreDeleted(RetainedFile),
    DiscardDeleted(RetainedFile),
}

/// Windows guarantee: deny concurrent write/delete opens on the actual old
/// object, compare under that mandatory share policy, then mutate that handle.
/// Replacement captures the old object and publishes with NO replace-existing
/// flag. There is a brief absent-name interval, never a torn file or overwrite
/// of a competing creator. Failures in that interval retain a recovery object.
/// A token that cannot install the old object's owner and DACL on a new file
/// can rewrite a single-link old object instead, but not when exact retention
/// was requested; see `rewrite_captured_original`.
pub fn mutate_file_if_matches(
    path: &Path,
    expected: Option<&[u8]>,
    replacement: Option<&[u8]>,
) -> io::Result<FileMutationOutcome> {
    mutate_file_if_matches_with_retention(path, expected, replacement, FileMutationRetention::None)
}

pub fn mutate_file_if_matches_with_retention(
    path: &Path,
    expected: Option<&[u8]>,
    replacement: Option<&[u8]>,
    retention: FileMutationRetention,
) -> io::Result<FileMutationOutcome> {
    mutate_file_if_matches_impl(path, expected, replacement, retention, None)
}

/// Observe an access-denied delete disposition on the displaced file after
/// publishing its replacement. The observer runs with the mutation's guards
/// held and must not reenter operations that acquire them.
#[doc(hidden)]
pub fn mutate_file_if_matches_observing_displaced_delete_denial(
    path: &Path,
    expected: Option<&[u8]>,
    replacement: Option<&[u8]>,
    mut on_access_denied: impl FnMut(),
) -> io::Result<FileMutationOutcome> {
    mutate_file_if_matches_impl(
        path,
        expected,
        replacement,
        FileMutationRetention::None,
        Some(&mut on_access_denied),
    )
}

struct PinnedStage {
    file: File,
    path: PathBuf,
    settled: bool,
}

impl Drop for PinnedStage {
    fn drop(&mut self) {
        if !self.settled {
            let _ = retry_transient_denial(|| delete_handle(&self.file));
        }
    }
}

struct PinnedMutationTarget {
    directory: File,
    _ancestors: Vec<File>,
    name: OsString,
    endpoint: Option<codex_utils_path_uri::PathUri>,
    required_object: Option<String>,
}

fn mutation_file_name(path: &Path) -> io::Result<&OsStr> {
    // Path::file_name elides trailing separators and dot components. Do not
    // reinterpret an explicit directory spelling as an ordinary file name.
    let terminal = path
        .as_os_str()
        .as_encoded_bytes()
        .rsplit(|byte| matches!(*byte, b'/' | b'\\'))
        .next();
    if matches!(terminal, Some(b"" | b"." | b"..")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "mutation target must end in a file name",
        ));
    }
    path.file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))
}

impl PinnedMutationTarget {
    fn new(path: &Path) -> io::Result<Self> {
        mutation_file_name(path)?;
        let normalized = normalize_guarded_path(path)?;
        let name = mutation_file_name(&normalized)?.to_os_string();
        let parent = normalized
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
        let mut ancestors = lock_normalized_directory_chain(parent)?;
        let directory = ancestors.pop().ok_or_else(missing_guarded_root)?;
        Ok(Self {
            directory,
            _ancestors: ancestors,
            name,
            endpoint: None,
            required_object: None,
        })
    }

    fn open(&self, access: u32, share: u32) -> io::Result<File> {
        open_pinned_existing(&self.directory, &self.name, access, share, false)
    }

    fn stage(&self, parent: &Path) -> io::Result<PinnedStage> {
        let stage = tempfile::Builder::new()
            .disable_cleanup(true)
            .make_in(parent, |path| {
                create_pinned_new(
                    &self.directory,
                    mutation_file_name(path)?,
                    GENERIC_READ | GENERIC_WRITE | DELETE,
                    FILE_SHARE_READ,
                )
            })?;
        let (file, path) = stage.into_parts();
        Ok(PinnedStage {
            file,
            path: path.to_path_buf(),
            settled: false,
        })
    }

    // Compare the actual pinned object, or the pinned parent and prospective
    // leaf on create. An update must preserve the opened spelling, not rename it.
    fn bind_leaf(&mut self, file: Option<&File>) -> io::Result<bool> {
        if let Some(required) = &self.required_object
            && file.and_then(publication_object).as_ref() != Some(required)
        {
            return Ok(false);
        }
        let opened = match file {
            Some(file) => crate::confined_file::resolved_file_path(file)?,
            None => crate::confined_file::resolved_file_path(&self.directory)?.join(&self.name),
        };
        if let Some(expected) = &self.endpoint
            && codex_utils_path_uri::PathUri::from_host_native_path(&opened)? != *expected
        {
            return Ok(false);
        }
        self.name = mutation_file_name(&opened)?.to_owned();
        Ok(true)
    }

    fn publish(&self, file: &File) -> io::Result<()> {
        rename_handle(file, &self.directory, &self.name)
    }

    fn capture(&self, file: &File, parent: &Path) -> io::Result<PathBuf> {
        // A bound leaf has already been checked against the opened handle.
        // Record its canonical parent for settlement, not the spelling used
        // to reach it (which may differ in case or be a final link's target).
        let endpoint = self.endpoint.as_ref().map(|uri| uri.to_abs_path()).transpose()?;
        let parent = endpoint.as_ref().and_then(|path| path.as_path().parent()).unwrap_or(parent);
        // Use tempfile only for random names and collision retries. The
        // no-replace rename itself reserves the name in the pinned directory.
        let captured = tempfile::Builder::new()
            .prefix(".codex-patch-recovery-")
            .disable_cleanup(true)
            .make_in(parent, |path| {
                rename_handle(file, &self.directory, mutation_file_name(path)?)
            })?;
        Ok(captured.into_temp_path().to_path_buf())
    }

    fn acquire_capture(&self) -> io::Result<File> {
        // Match the advisory reader's canonical-parent bucket using the
        // parent object we will actually mutate, not another traversal of it.
        let parent = crate::confined_file::resolved_file_path(&self.directory)?;
        crate::patch_capture::acquire_for_resolved_parent(&parent)
    }
}

fn mutate_file_if_matches_impl(
    path: &Path,
    expected: Option<&[u8]>,
    replacement: Option<&[u8]>,
    retention: FileMutationRetention,
    mut on_access_denied: Option<&mut dyn FnMut()>,
) -> io::Result<FileMutationOutcome> {
    let (retention, required_object) = match retention {
        FileMutationRetention::GuardedObject { endpoint, object } =>
            (FileMutationRetention::GuardedPublish(endpoint), Some(object)),
        other => (other, None),
    };
    let bound = matches!(retention,
        FileMutationRetention::PatchPublish { .. }
            | FileMutationRetention::GuardedPublish(_)
            | FileMutationRetention::GuardedRollback { .. });
    // Only translate proven conflicts before any capture, write or rename.
    macro_rules! preimage {
        ($result:expr) => {
            match $result {
                Err(error) if bound && crate::is_guarded_path_mismatch(&error) =>
                    return Ok(FileMutationOutcome::Conflict),
                result => result?,
            }
        };
    }
    let mut target = match PinnedMutationTarget::new(path) {
        Err(error) if bound && (crate::is_guarded_path_mismatch(&error)
            || (expected.is_some() && error.kind() == io::ErrorKind::NotFound)) =>
            return Ok(FileMutationOutcome::Conflict),
        result => result?,
    };
    target.required_object = required_object;
    let _capture = target.acquire_capture()?;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent"))?;
    let mut source_endpoint = None;
    let retention = match retention {
        FileMutationRetention::PatchPublish {
            endpoint,
            copy_source_security: Some((source, verified, expected)),
        } => {
            target.endpoint = Some(endpoint);
            source_endpoint = Some(verified);
            FileMutationRetention::CopySourceSecurity { source, expected }
        }
        FileMutationRetention::PatchPublish { endpoint, copy_source_security: None }
        | FileMutationRetention::GuardedPublish(endpoint) => {
            target.endpoint = Some(endpoint);
            match (expected, replacement) {
                (Some(_), Some(_)) => FileMutationRetention::RetainReplaced,
                (Some(_), None) => FileMutationRetention::RetainDeleted,
                (None, Some(_)) => FileMutationRetention::None,
                (None, None) => return Err(io::Error::other("missing workspace mutation")),
            }
        }
        FileMutationRetention::GuardedRollback { endpoint, object, original } => {
            if expected.is_some() != object.is_some() {
                return Ok(FileMutationOutcome::Conflict);
            }
            target.required_object = object;
            target.endpoint = Some(endpoint);
            match original {
                Some(file) => FileMutationRetention::RestoreDeleted(file),
                None if expected.is_some() && replacement.is_none() => FileMutationRetention::None,
                None => return Err(io::Error::other("missing workspace rollback preimage")),
            }
        }
        other => other,
    };
    if target.endpoint.is_some() && expected.is_none() && !target.bind_leaf(None)? {
        return Ok(FileMutationOutcome::Conflict);
    }
    match &retention {
        FileMutationRetention::RestoreDeleted(file) => {
            if replacement.is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "restore requires original bytes",
                ));
            }
            return settle_retained(
                path,
                &mut target,
                file,
                replacement.unwrap_or_default(),
                true,
                expected,
            );
        }
        FileMutationRetention::DiscardDeleted(file) => {
            if expected.is_none() || replacement.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "discard requires original bytes and no replacement",
                ));
            }
            return settle_retained(
                path,
                &mut target,
                file,
                expected.unwrap_or_default(),
                false,
                None,
            );
        }
        FileMutationRetention::RetainDeleted if expected.is_none() || replacement.is_some() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "retention requires deletion of an existing file",
            ));
        }
        FileMutationRetention::RetainReplaced if expected.is_none() || replacement.is_none() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "replacement retention requires an existing file and replacement bytes",
            ));
        }
        _ => {}
    }
    // An absent move destination inherits source security, not the parent's
    // broader defaults. Pin the compared source and its directory chain through
    // publication; inability to reproduce security fails before new bytes exist.
    let security_source = if let FileMutationRetention::CopySourceSecurity {
        source,
        expected: source_bytes,
    } = &retention
    {
        if expected.is_some() || replacement.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "source-security copy requires an absent destination and replacement bytes",
            ));
        }
        let source = source.to_abs_path()?;
        let mut pinned_source = preimage!(PinnedMutationTarget::new(source.as_path()));
        pinned_source.endpoint = source_endpoint;
        let file = preimage!(pinned_source.open(GENERIC_READ, FILE_SHARE_READ));
        if !preimage!(preimage_matches(&file, source_bytes))
            || (pinned_source.endpoint.is_some() && !pinned_source.bind_leaf(Some(&file))?)
        {
            return Ok(FileMutationOutcome::Conflict);
        }
        Some((source, file, pinned_source))
    } else {
        None
    };
    let mut old = match target.open(GENERIC_READ | DELETE, FILE_SHARE_READ) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) if bound && crate::is_guarded_path_mismatch(&error) =>
            return Ok(FileMutationOutcome::Conflict),
        Err(error) => return Err(error),
    };
    let preimage = match (&old, expected) {
        (Some(file), Some(expected)) => {
            if !preimage!(preimage_matches(file, expected)) {
                return Ok(FileMutationOutcome::Conflict);
            }
            Some(expected)
        }
        (None, None) => None,
        _ => return Ok(FileMutationOutcome::Conflict),
    };
    // Compare only after validating the opened preimage. Do not stage, rename,
    // rewrite or touch timestamps for an identical replacement (or absent delete).
    if let Some(file) = &old
        && (target.endpoint.is_some() || (preimage != replacement && retention == FileMutationRetention::RetainReplaced))
        && !target.bind_leaf(Some(file))?
    {
        return Ok(FileMutationOutcome::Conflict);
    }
    if preimage == replacement {
        return Ok(FileMutationOutcome::Unchanged);
    }
    let Some(replacement) = replacement else {
        if let Some(file) = &old {
            if retention == FileMutationRetention::RetainDeleted {
                let retained_path = target.capture(file, parent)?;
                return Ok(match retained_identity(file) {
                    Ok(identity) => FileMutationOutcome::CommittedRetained {
                        file: RetainedFile { path: retained_path, identity },
                    },
                    Err(error) => unidentified_capture(retained_path, error),
                });
            }
            delete_handle(file)?;
        }
        return Ok(FileMutationOutcome::Committed);
    };
    // Create relative to the pinned parent before any further pathname
    // operations. The held, no-delete-sharing child keeps the parent nonempty
    // while preserving security and while staging fallback recovery bytes.
    let mut staged = target.stage(parent)?;
    // Handle every pre-publication exit while the stage is still pinned.
    let publication = (|| -> io::Result<Result<_, FileMutationOutcome>> {
        if let Some((source, _, _)) = &security_source {
            crate::file_security::copy_file_security(source.as_path(), &staged.path)?;
        }
        // Preserve Windows security before the replacement bytes exist.
        if let Some(expected) = preimage
            && let Err(denied) = crate::file_security::copy_file_security(path, &staged.path)
        {
            // The in-place rewrite republishes the original object with new
            // bytes. It cannot return that same object as an exact preimage.
            if retention == FileMutationRetention::RetainReplaced || !security_install_denied(&denied) {
                return Err(denied);
            }
            // Retain the stage while the fallback creates and settles its preimage.
            // The original's pin must close before the exclusive rewrite open.
            drop(old.take());
            return rewrite_captured_original(parent, &target, expected, replacement, denied).map(Err);
        }
        staged.file.write_all(replacement)?;
        staged.file.flush()?;
        if let Some(file) = &old {
            staged.file.set_permissions(file.metadata()?.permissions())?;
        }
        let retained_path = old.as_ref().map(|file| target.capture(file, parent)).transpose()?;
        let retained_identity = if retention == FileMutationRetention::RetainReplaced
            && let (Some(file), Some(path)) = (&old, &retained_path)
        {
            match retained_identity(file) {
                Ok(identity) => Some(identity),
                Err(error) => return Ok(Err(unidentified_capture(path.clone(), error))),
            }
        } else {
            None
        };
        let published = retry_transient_denial(|| target.publish(&staged.file));
        staged.settled = published.is_ok();
        if let Err(error) = published {
            return match retained_path {
                Some(retained_path) => Ok(Err(FileMutationOutcome::RecoveryRequired {
                    retained_path,
                    message: error.to_string(),
                })),
                None if bound && expected.is_none() && error.kind() == io::ErrorKind::AlreadyExists =>
                    Ok(Err(FileMutationOutcome::Conflict)),
                None => Err(error),
            };
        }
        Ok(Ok((retained_path, retained_identity)))
    })();
    let (retained_path, retained_identity) = match publication {
        Ok(Ok(published)) => published,
        failure => {
            // The explicit disposal owns its result. Do not retry a reported
            // failure in Drop after recording the recovery locator.
            staged.settled = true;
            if let Err(error) = retry_transient_denial(|| delete_handle(&staged.file)) {
                return Ok(FileMutationOutcome::RecoveryRequired {
                    retained_path: staged.path.clone(),
                    message: format!("unpublished stage cleanup failed: {error}; mutation: {failure:?}"),
                });
            }
            return match failure {
                Ok(Err(outcome)) => Ok(outcome),
                Err(error) => Err(error),
                Ok(Ok(_)) => unreachable!("published stage already handled"),
            };
        }
    };
    let publication = target.endpoint.as_ref().and_then(|endpoint| {
        publication_object(&staged.file).map(|object| (endpoint.clone(), object))
    });
    // Do not hold write/delete access on the published name during cleanup.
    drop(staged);
    if let (Some(identity), Some(path)) = (retained_identity, &retained_path) {
        let file = RetainedFile { path: path.clone(), identity };
        return Ok(match publication {
            Some((endpoint, object)) => FileMutationOutcome::CommittedObject {
                endpoint, object, original: Some(file),
            },
            None => FileMutationOutcome::CommittedRetained { file },
        });
    }
    if let (Some(file), Some(retained_path)) = (&old, retained_path)
        && let Err(error) = retry_transient_denial(|| {
            let result = delete_handle(file);
            if let Some(observer) = on_access_denied.as_deref_mut()
                && result.as_ref().is_err_and(|error| {
                    error.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32)
                })
            {
                observer();
            }
            result
        })
    {
        return Ok(FileMutationOutcome::CommittedCleanupRequired {
            retained_path,
            message: error.to_string(),
        });
    }
    Ok(match publication {
        Some((endpoint, object)) => FileMutationOutcome::CommittedObject {
            endpoint, object, original: None,
        },
        None => FileMutationOutcome::Committed,
    })
}

fn publication_object(file: &File) -> Option<String> {
    let info = file_information(file).ok()?;
    let birth = info.ftCreationTime;
    let key = match retained_identity(file).ok()? {
        RetainedFileIdentity::FileIdInfoV2 { volume, id } =>
            format!("{volume:016x}{:032x}", u128::from_le_bytes(id)),
        RetainedFileIdentity::FatIndexV2 { volume, index } =>
            format!("{volume:08x}{index:016x}"),
    };
    Some(format!("{key}{:08x}{:08x}", birth.dwHighDateTime, birth.dwLowDateTime))
}

fn unidentified_capture(retained_path: PathBuf, error: io::Error) -> FileMutationOutcome {
    FileMutationOutcome::RecoveryRequired {
        retained_path,
        message: format!("could not identify the captured file after rename: {error}"),
    }
}

fn retained_identity(file: &File) -> io::Result<RetainedFileIdentity> {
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

fn settle_retained(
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

/// Compare through the pinned handle using fixed scratch storage. Drain the
/// same bounded read after a mismatch so a later I/O failure still takes priority.
fn preimage_matches(file: &File, expected: &[u8]) -> io::Result<bool> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(crate::directory_guard::path_mismatch(
            io::ErrorKind::Unsupported,
            "conditional mutation requires an ordinary file",
        ));
    }
    crate::file_security::writable_permissions(&metadata)?;
    if metadata.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut reader = file.take(expected.len() as u64 + 1);
    let mut scratch = [0u8; 64 * 1024];
    let mut offset = 0usize;
    let mut matches = true;
    loop {
        let length = match reader.read(&mut scratch) {
            Ok(0) => break,
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        matches &= expected
            .get(offset..)
            .is_some_and(|remaining| remaining.starts_with(&scratch[..length]));
        offset = offset.saturating_add(length);
    }
    Ok(matches && offset == expected.len())
}

/// Scanners and other short-lived holders of a mapped section or handle deny
/// publication and cleanup briefly after a write. Retry only those denials,
/// within a bound, before reporting the retained recovery object.
fn retry_transient_denial<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for delay_ms in [10, 40, 100, 250] {
        match operation() {
            Err(error)
                if error.raw_os_error().is_some_and(|code| {
                    code == ERROR_ACCESS_DENIED as i32 || code == ERROR_SHARING_VIOLATION as i32
                }) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    operation()
}

fn delete_handle(file: &File) -> io::Result<()> {
    let mut info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: the owned handle has DELETE access and info has the exact native layout.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfo,
            (&mut info as *mut FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

// ABI of the WDK IO_STATUS_BLOCK: a status/pointer union followed by ULONG_PTR.
#[repr(C)]
struct RenameIoStatusBlock {
    status_or_pointer: usize,
    information: usize,
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtSetInformationFile(
        file_handle: HANDLE,
        io_status_block: *mut RenameIoStatusBlock,
        file_information: *const std::ffi::c_void,
        length: u32,
        information_class: i32,
    ) -> NTSTATUS;
}

const NATIVE_FILE_RENAME_INFORMATION: i32 = 10;

fn rename_handle(file: &File, directory: &File, destination: &OsStr) -> io::Result<()> {
    let name: Vec<u16> = destination.encode_wide().collect();
    if name.is_empty()
        || matches!(name.as_slice(), [0x2e] | [0x2e, 0x2e])
        || name.iter().any(|unit| matches!(*unit, 0 | 0x2f | 0x5c))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded rename requires one native child name",
        ));
    }
    // The native FILE_RENAME_INFORMATION has the same layout as
    // FILE_RENAME_INFO, but accepts an open root handle with a counted name.
    let bytes = std::mem::offset_of!(FILE_RENAME_INFO, FileName) + (name.len() + 1) * 2;
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    let mut status_block = RenameIoStatusBlock {
        status_or_pointer: 0,
        information: 0,
    };
    // SAFETY: pointer-aligned storage includes the counted filename. Zero
    // initialization sets ReplaceIfExists=false. Both synchronous handles and
    // the writable status block remain live throughout the call.
    let status = unsafe {
        (*info).RootDirectory = directory.as_raw_handle();
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (*info).FileName.as_mut_ptr(), name.len());
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut status_block,
            info.cast(),
            bytes as u32,
            NATIVE_FILE_RENAME_INFORMATION,
        )
    };
    if status < 0 {
        // SAFETY: the conversion accepts any NTSTATUS and uses no pointers.
        return Err(io::Error::from_raw_os_error(unsafe {
            RtlNtStatusToDosError(status) as i32
        }));
    }
    Ok(())
}
