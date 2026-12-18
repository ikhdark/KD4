use std::io;
use std::io::Result as IoResult;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_TAG_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FileAttributeTagInfo;
use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_AF_UNIX;

pub(super) struct BoundSocketFile {
    // Drop the metadata handle before the DELETE pin so delete-pending
    // changes settle as the final handle closes.
    generation: std::fs::File,
    pub(super) pin: Option<super::SocketFile>,
}

impl BoundSocketFile {
    pub(super) fn capture(path: &Path) -> IoResult<Self> {
        let generation = std::fs::OpenOptions::new()
            .access_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        if reparse_tag_for_file(&generation)? != Some(IO_REPARSE_TAG_AF_UNIX) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "bound path does not name an AF_UNIX endpoint"));
        }
        Ok(Self { generation, pin: None })
    }

    pub(super) fn pin(&mut self) -> IoResult<&super::SocketFile> {
        use windows_sys::Win32::Storage::FileSystem::{
            DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, ReOpenFile,
        };
        if self.pin.is_none() {
            // SAFETY: the original handle remains live. ReOpenFile opens
            // that filesystem object, not whatever now occupies its name.
            let handle = unsafe {
                ReOpenFile(
                    self.generation.as_raw_handle(),
                    DELETE | FILE_READ_ATTRIBUTES,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: ReOpenFile returned a fresh, owned file handle.
            let file = unsafe { std::fs::File::from_raw_handle(handle) };
            if reparse_tag_for_file(&file)? != Some(IO_REPARSE_TAG_AF_UNIX) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "socket generation is no longer an AF_UNIX endpoint"));
            }
            self.pin = Some(super::SocketFile(file));
        }
        self.pin.as_ref().ok_or_else(|| io::Error::other("socket generation was not pinned"))
    }
}

pub(super) fn check_socket_directory_cleanup(socket_path: &Path) -> IoResult<()> {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_DELETE_ON_CLOSE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_WRITE_DATA,
    };

    static NEXT_PROBE: AtomicU64 = AtomicU64::new(0);
    let parent = socket_path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "socket path has no directory")
    })?;
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    for _ in 0..8 {
        let ordinal = NEXT_PROBE.fetch_add(1, Ordering::Relaxed);
        let probe = parent.join(format!(".codex-uds-{}-{ordinal}.tmp", std::process::id()));
        // The first handle controls cleanup even when a later open cannot
        // obtain DELETE on the inherited ACL; never delete a looked-up path.
        let _cleanup = match std::fs::OpenOptions::new()
            .write(true)
            .access_mode(FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | DELETE)
            .share_mode(share)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .create_new(true)
            .open(&probe)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let _reopened = std::fs::OpenOptions::new()
            .access_mode(DELETE | FILE_READ_ATTRIBUTES)
            .share_mode(share)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&probe)
            .map_err(|error| io::Error::new(error.kind(), format!(
                "socket directory {} does not permit reopening a newly created entry for cleanup: {error}",
                parent.display()
            )))?;
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not reserve a socket cleanup probe"))
}

/// Reads the reparse tag of `path` itself, without following the reparse point.
pub(super) fn reparse_tag(path: &Path) -> IoResult<Option<u32>> {
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    reparse_tag_for_file(&file)
}

pub(super) fn open_socket_file(path: &Path) -> IoResult<std::fs::File> {
    use windows_sys::Win32::Storage::FileSystem::DELETE;
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
    let file = std::fs::OpenOptions::new()
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        // Omitting SHARE_DELETE prevents replacement for the entire probe /
        // deletion transaction, including by noncooperating pathname users.
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    if reparse_tag_for_file(&file)? != Some(IO_REPARSE_TAG_AF_UNIX) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "control socket path is not an AF_UNIX endpoint",
        ));
    }
    Ok(file)
}

pub(super) fn remove_socket_file(file: &std::fs::File) -> IoResult<()> {
    use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
    use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
    use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;
    let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
    // SAFETY: file owns the inspected DELETE-capable handle; the struct is
    // live and sized for FileDispositionInfo. No path is resolved here.
    let result = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            std::ptr::from_ref(&info).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn reparse_tag_for_file(file: &std::fs::File) -> IoResult<Option<u32>> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // SAFETY: `file` owns a live handle for the duration of the call, and `info` is
    // writable storage whose size matches the FileAttributeTagInfo class.
    let succeeded = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if succeeded == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0).then_some(info.ReparseTag))
}
