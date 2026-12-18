//! Optional checkpoint append on one exclusively writable Windows file object.
//!
//! The caller holds the recorder sidecars and validates the raw history using
//! this handle. A path identity probe never reads, writes, or truncates data.

use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::path::Prefix;
use std::ptr::null_mut;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DEVICE;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_OFFLINE;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_ID_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::FILE_STANDARD_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_TYPE_DISK;
use windows_sys::Win32::Storage::FileSystem::FileIdInfo;
use windows_sys::Win32::Storage::FileSystem::FileStandardInfo;
use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
use windows_sys::Win32::Storage::FileSystem::GetFileType;
use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationByHandleW;
use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows_sys::Win32::Storage::FileSystem::VOLUME_NAME_GUID;

const VOLUME_PREFIX: &str = r"\\?\Volume{";
const VOLUME_GUID_LEN: usize = 36;
// GetDriveTypeW's DRIVE_FIXED value.
const DRIVE_FIXED: u32 = 3;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct WindowsAppendFileIdentity {
    volume_guid: [u16; VOLUME_GUID_LEN],
    volume_serial: u64,
    file_id: [u8; 16],
}

#[derive(Debug)]
pub(crate) enum WindowsAppendError {
    /// No data write was attempted. Any other route must acquire its own proof.
    Unavailable(io::Error),
    /// Write failed or the path changed; the pinned file has its old end.
    RolledBack(io::Error),
    /// The pinned file could not be recovered. Retrying the append is unsafe.
    Unrecoverable {
        append_error: io::Error,
        recovery_error: io::Error,
    },
}

pub(crate) enum WindowsAppendCommit {
    Written,
    Recovered,
}

pub(crate) struct WindowsAppendFile {
    path: PathBuf,
    file: File,
    identity: WindowsAppendFileIdentity,
}

impl WindowsAppendFile {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        check_path_syntax(path)?;
        // CreateFileW rejects conflicting existing write/delete access and
        // existing writable mappings when only FILE_SHARE_READ is supplied.
        // Compatible readers can still open the file. No create or truncate.
        let file = open_options()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ)
            .open(path)?;
        let identity = identify(&file, /* require_fixed_ntfs */ true)?;
        Ok(Self {
            path: path.to_owned(),
            file,
            identity,
        })
    }

    /// Borrow only to inspect the history; do not duplicate or write the handle.
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    pub(crate) fn identity(&self) -> WindowsAppendFileIdentity {
        self.identity
    }

    /// Append only after the caller has validated the exact history ending at
    /// start, using file() while retaining the recorder's existing locks.
    pub(crate) fn append(
        &mut self,
        start: u64,
        bytes: &[u8],
    ) -> Result<WindowsAppendCommit, WindowsAppendError> {
        let end = u64::try_from(bytes.len())
            .ok()
            .and_then(|len| start.checked_add(len))
            .filter(|end| i64::try_from(*end).is_ok())
            .ok_or_else(|| io::Error::other("rollout append offset overflow"))
            .map_err(WindowsAppendError::Unavailable)?;
        self.check_end(start)
            .and_then(|()| self.file.seek(SeekFrom::Start(start)).map(|_| ()))
            .and_then(|()| self.check_path_owner())
            .map_err(WindowsAppendError::Unavailable)?;

        let result = self.file.write_all(bytes).and_then(|()| self.file.flush());
        let (append_error, allow_full_recovery) = match result {
            Ok(()) => match self.check_end(end).and_then(|()| self.check_path_owner()) {
                Ok(()) => return Ok(WindowsAppendCommit::Written),
                Err(error) => (error, false),
            },
            Err(error) => (error, true),
        };

        match self.recover(start, end, bytes, allow_full_recovery) {
            Ok(true) => Ok(WindowsAppendCommit::Recovered),
            Ok(false) => Err(WindowsAppendError::RolledBack(append_error)),
            Err(recovery_error) => Err(WindowsAppendError::Unrecoverable {
                append_error,
                recovery_error,
            }),
        }
    }

    fn check_end(&self, expected: u64) -> io::Result<()> {
        if self.file.metadata()?.len() == expected {
            Ok(())
        } else {
            Err(io::Error::other("rollout append file has unexpected length"))
        }
    }

    fn check_path_owner(&self) -> io::Result<()> {
        // Guard the requested name separately. In particular, POSIX rename
        // replacement can leave a live handle to the displaced object, and
        // an ancestor redirection can change what this name opens. A matching
        // post-write probe is the name's commit observation, not a guarantee
        // that the namespace cannot change.
        let named = open_options()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&self.path)?;
        if identify(&named, /* require_fixed_ntfs */ false)? == self.identity {
            Ok(())
        } else {
            Err(io::Error::other("rollout append path changed physical owner"))
        }
    }

    /// Return true only for a complete, verified write. Roll back only an
    /// exact prefix of this append, and only through the original handle.
    fn recover(
        &mut self,
        start: u64,
        end: u64,
        bytes: &[u8],
        allow_full_recovery: bool,
    ) -> io::Result<bool> {
        let actual = self.file.metadata()?.len();
        if !(start..=end).contains(&actual) {
            return Err(io::Error::other(
                "rollout length escaped failed append bounds",
            ));
        }
        if actual == start {
            return Ok(false);
        }
        let written = usize::try_from(actual - start)
            .map_err(|_| io::Error::other("rollout append length exceeds usize"))?;
        self.file.seek(SeekFrom::Start(start))?;
        let mut buffer = [0_u8; 8192];
        for expected in bytes[..written].chunks(buffer.len()) {
            let observed = &mut buffer[..expected.len()];
            self.file.read_exact(observed)?;
            if observed != expected {
                return Err(io::Error::other("unexpected bytes in failed rollout append"));
            }
        }
        if actual == end && allow_full_recovery && self.check_path_owner().is_ok() {
            return Ok(true);
        }
        self.file.set_len(start)?;
        self.check_end(start)?;
        Ok(false)
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "checkpoint append needs an ordinary unnamed stream on a fixed local NTFS volume",
    )
}

fn check_path_syntax(path: &Path) -> io::Result<()> {
    let mut components = path.components();
    if !matches!(
        components.next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    ) || components.next() != Some(Component::RootDir)
    {
        return Err(unsupported());
    }
    for component in components {
        let Component::Normal(name) = component else {
            return Err(unsupported());
        };
        if name.encode_wide().any(|unit| unit == u16::from(b':')) {
            return Err(unsupported());
        }
    }
    Ok(())
}

fn open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .security_qos_flags(SECURITY_IDENTIFICATION);
    options
}

fn identify(file: &File, require_fixed_ntfs: bool) -> io::Result<WindowsAppendFileIdentity> {
    let handle = file.as_raw_handle();
    // SAFETY: The borrowed File owns this live handle.
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return Err(unsupported());
    }
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.file_attributes()
            & (FILE_ATTRIBUTE_DEVICE | FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_REPARSE_POINT)
            != 0
    {
        return Err(unsupported());
    }
    let mut standard = FILE_STANDARD_INFO::default();
    // SAFETY: This class expects a writable FILE_STANDARD_INFO and its exact size.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            (&raw mut standard).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // Aliases can bypass the recorder's path-based byte lock. Keep their
    // existing behavior rather than excluding an alias writer unexpectedly.
    if standard.NumberOfLinks != 1 || standard.DeletePending != 0 {
        return Err(unsupported());
    }
    let mut id = FILE_ID_INFO::default();
    // SAFETY: This class expects a writable FILE_ID_INFO and its exact size.
    if unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if id.FileId.Identifier == [0; 16] {
        return Err(unsupported());
    }

    // A GUID path is not available for network shares. Bound this optional
    // route to a caller-independent path buffer; long names use normal replay.
    let mut path = [0_u16; 1024];
    // SAFETY: The buffer has the supplied capacity and the handle is live.
    let len = unsafe {
        GetFinalPathNameByHandleW(
            handle,
            path.as_mut_ptr(),
            path.len() as u32,
            VOLUME_NAME_GUID,
        )
    };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = len as usize;
    let guid_end = VOLUME_PREFIX.len() + VOLUME_GUID_LEN;
    let root_end = guid_end + 2;
    if !(root_end + 1..path.len()).contains(&len)
        || !path[..VOLUME_PREFIX.len()]
            .iter()
            .copied()
            .eq(VOLUME_PREFIX.encode_utf16())
        || path[guid_end..root_end] != [u16::from(b'}'), u16::from(b'\\')]
        || path[root_end..len].contains(&u16::from(b':'))
    {
        return Err(unsupported());
    }
    let mut volume_guid = [0_u16; VOLUME_GUID_LEN];
    volume_guid.copy_from_slice(&path[VOLUME_PREFIX.len()..guid_end]);

    if require_fixed_ntfs {
        path[root_end] = 0;
        // SAFETY: The GUID root ends in a backslash followed by a NUL.
        if unsafe { GetDriveTypeW(path.as_ptr()) } != DRIVE_FIXED {
            return Err(unsupported());
        }
        let mut fs_name = [0_u16; 16];
        // SAFETY: Only the file-system name is requested, with its full buffer.
        if unsafe {
            GetVolumeInformationByHandleW(
                handle,
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                null_mut(),
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        if !fs_name[..5].iter().copied().eq("NTFS\0".encode_utf16()) {
            return Err(unsupported());
        }
    }

    Ok(WindowsAppendFileIdentity {
        volume_guid,
        volume_serial: id.VolumeSerialNumber,
        file_id: id.FileId.Identifier,
    })
}
