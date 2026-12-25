use std::fs::File;
use std::io;
use std::path::Component;
use std::path::Path;

/// Opens a regular file on Windows and verifies its resolved handle path is
/// beneath `root` before returning the opened file.
///
/// Both paths must be canonical absolute paths in the Windows verbatim path
/// representation returned by `std::fs::canonicalize`. Callers should check
/// confinement before calling; this helper checks again using the opened handle.
pub fn open_confined_file_with_metadata(
    root: &Path,
    path: &Path,
) -> io::Result<(File, std::fs::Metadata)> {
    let relative = path.strip_prefix(root).map_err(|_| outside_root_error())?;
    let mut has_components = false;
    for component in relative.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "confined file path must contain only normal relative components",
            ));
        }
        has_components = true;
    }
    if !has_components {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "confined file path must name a file below the root",
        ));
    }

    let _capture = crate::guard_patch_read(path)?;
    open_confined_file_impl(root, path)
}

pub fn outside_root_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "file resolves outside the confined root",
    )
}

/// Queries the opened directory's child-name policy. Unsupported filesystems
/// return unknown rather than inferring insensitivity from the host platform.
pub fn directory_case_sensitive(path: &Path) -> io::Result<Option<bool>> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

    let directory = OpenOptions::new()
        .read(true)
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .security_qos_flags(SECURITY_IDENTIFICATION)
        .open(path)?;
    directory_case_sensitive_by_handle(&directory)
}

pub(crate) fn directory_case_sensitive_by_handle(directory: &File) -> io::Result<Option<bool>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::FILE_CASE_SENSITIVE_INFO;
    use windows_sys::Win32::Storage::FileSystem::FileCaseSensitiveInfo;
    use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandleEx;

    if !directory.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "case policy requires a directory",
        ));
    }
    let mut info = FILE_CASE_SENSITIVE_INFO { Flags: 0 };
    // SAFETY: directory owns the handle and info is writable for the exact
    // size required by FileCaseSensitiveInfo for the duration of the call.
    let success = unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle() as HANDLE,
            FileCaseSensitiveInfo,
            (&mut info as *mut FILE_CASE_SENSITIVE_INFO).cast(),
            std::mem::size_of::<FILE_CASE_SENSITIVE_INFO>() as u32,
        )
    };
    if success == 0 {
        let error = io::Error::last_os_error();
        // INVALID_FUNCTION, NOT_SUPPORTED, INVALID_PARAMETER: older systems
        // and some network filesystems do not implement this information class.
        return match error.raw_os_error() {
            Some(1 | 50 | 87) => Ok(None),
            _ => Err(error),
        };
    }
    // FILE_CS_FLAG_CASE_SENSITIVE_DIR (the only defined flag).
    Ok(Some(info.Flags & 1 != 0))
}

fn ensure_regular_file(file: File, path: &Path) -> io::Result<(File, std::fs::Metadata)> {
    validate_regular_file(file, || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            not_a_regular_file(path),
        )
    })
}

fn validate_regular_file(
    file: File,
    invalid: impl FnOnce() -> io::Error,
) -> io::Result<(File, std::fs::Metadata)> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(invalid());
    }
    Ok((file, metadata))
}

/// Opens a regular file for a synchronous read and returns metadata from that handle.
///
/// This follows symlinks to ordinary files but rejects nondisk handles before reading.
pub fn open_regular_file_for_read(path: &Path) -> io::Result<(File, std::fs::Metadata)> {
    let file = open_disk_file(path, || {
        io::Error::new(io::ErrorKind::InvalidInput, "path is not a disk file")
    })?;
    ensure_regular_file(file, path)
}

/// Executor reads guard the patch capture interval and report either type
/// refusal with the requested pathname. Default sharing remains unchanged.
pub fn open_guarded_regular_file_for_read(path: &Path) -> io::Result<(File, std::fs::Metadata)> {
    let _capture = crate::guard_patch_read(path)?;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path `{}` is not a file", path.display()),
        )
    };
    validate_regular_file(open_disk_file(path, invalid)?, invalid)
}

fn open_disk_file(path: &Path, not_disk: impl FnOnce() -> io::Error) -> io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

        options.security_qos_flags(SECURITY_IDENTIFICATION);
    }
    let file = options.open(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::FILE_TYPE_DISK;
        use windows_sys::Win32::Storage::FileSystem::GetFileType;

        // SAFETY: `file` owns the handle for the duration of the call.
        if unsafe { GetFileType(file.as_raw_handle() as _) } != FILE_TYPE_DISK {
            return Err(not_disk());
        }
    }
    Ok(file)
}

/// Opens a regular file without following a reparse point in any component.
/// Parents remain pinned until the final no-delete-sharing handle opens.
pub fn open_regular_file_no_follow(path: &Path) -> io::Result<File> {
    open_no_follow(path, |_| Ok(())).map(|(file, _)| file)
}

/// Acquire patch admission from the pinned parent, never by resolving
/// an untrusted path before the reparse checks.
pub fn open_guarded_file_no_follow(path: &Path) -> io::Result<(File, std::fs::Metadata)> {
    open_no_follow(path, |directory| {
        crate::patch_capture::guard_read_for_resolved_parent(&resolved_file_path(directory)?)
    })
}

fn open_no_follow<G>(
    path: &Path,
    guard: impl FnOnce(&File) -> io::Result<G>,
) -> io::Result<(File, std::fs::Metadata)> {
    let normalized = crate::directory_guard::normalize_guarded_path(path)?;
    let parent = normalized.parent().ok_or_else(outside_root_error)?;
    let name = normalized.file_name().ok_or_else(outside_root_error)?;
    if normalized.as_os_str().as_encoded_bytes().ends_with(b"\\")
        || normalized.as_os_str().as_encoded_bytes().ends_with(b"/")
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "regular file path must not end in a directory separator",
        ));
    }
    let parents = crate::directory_guard::lock_normalized_directory_chain(parent)?;
    let directory = parents
        .last()
        .ok_or_else(crate::directory_guard::missing_guarded_root)?;
    let _guard = guard(directory).map_err(crate::directory_guard::non_lookup_error)?;
    open_pinned_regular_file(directory, name, path)
}

pub(crate) fn open_pinned_regular_file(
    directory: &File,
    name: &std::ffi::OsStr,
    path: &Path,
) -> io::Result<(File, std::fs::Metadata)> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Foundation::GENERIC_READ;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
    use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;

    let file = crate::directory_guard::open_pinned_existing(
        directory,
        name,
        GENERIC_READ,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        false,
    )?;
    // Windows may classify a symlink as non-regular before the attribute
    // check below. Preserve that first handle's evidence across path swaps.
    let (file, metadata) = validate_regular_file(file, || {
        crate::directory_guard::path_mismatch(
            io::ErrorKind::InvalidInput,
            not_a_regular_file(path),
        )
    }).map_err(crate::directory_guard::non_lookup_error)?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(crate::directory_guard::path_mismatch(
            io::ErrorKind::PermissionDenied,
            "regular file read refuses a reparse point",
        ));
    }
    Ok((file, metadata))
}

fn open_confined_file_impl(
    root: &Path,
    path: &Path,
) -> io::Result<(File, std::fs::Metadata)> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

    let mut options = OpenOptions::new();
    options
        .read(true)
        .security_qos_flags(SECURITY_IDENTIFICATION);
    let (file, metadata) = ensure_regular_file(options.open(path)?, path)?;
    if !resolved_file_path(&file)?.starts_with(root) {
        return Err(outside_root_error());
    }
    Ok((file, metadata))
}

/// Returns the canonical path of the opened object, not a later lexical lookup.
pub fn resolved_file_path(file: &File) -> io::Result<std::path::PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let handle = file.as_raw_handle() as HANDLE;
    let mut capacity = 260u32;
    let resolved = loop {
        let mut buffer = vec![0u16; capacity as usize];
        // SAFETY: `file` owns `handle`, and `buffer` is writable for `capacity`
        // UTF-16 code units for the duration of the call.
        let written =
            unsafe { GetFinalPathNameByHandleW(handle, buffer.as_mut_ptr(), capacity, 0) };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        if written < capacity {
            buffer.truncate(written as usize);
            break std::path::PathBuf::from(OsString::from_wide(&buffer));
        }
        capacity = written.saturating_add(1);
    };
    Ok(resolved)
}

fn not_a_regular_file(path: &Path) -> String {
    format!("path `{}` is not a regular file", path.display())
}
