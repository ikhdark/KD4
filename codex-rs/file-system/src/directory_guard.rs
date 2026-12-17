use std::ffi::OsStr;
use std::ffi::c_void;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::io::FromRawHandle;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::ptr;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Foundation::ERROR_DIR_NOT_EMPTY;
use windows_sys::Win32::Foundation::NTSTATUS;
use windows_sys::Win32::Foundation::OBJ_CASE_INSENSITIVE;
use windows_sys::Win32::Foundation::OBJ_DONT_REPARSE;
use windows_sys::Win32::Foundation::RtlNtStatusToDosError;
use windows_sys::Win32::Foundation::STATUS_REPARSE_POINT_ENCOUNTERED;
use windows_sys::Win32::Foundation::UNICODE_STRING;
use windows_sys::Win32::Security::SECURITY_QUALITY_OF_SERVICE;
use windows_sys::Win32::Security::SecurityIdentification;
use windows_sys::Win32::Storage::FileSystem::DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_DISPOSITION_INFO;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows_sys::Win32::Storage::FileSystem::FILE_LIST_DIRECTORY;
use windows_sys::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows_sys::Win32::Storage::FileSystem::FILE_TRAVERSE;
use windows_sys::Win32::Storage::FileSystem::FileDispositionInfo;
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::Storage::FileSystem::SetFileInformationByHandle;

/// Open creation handles stay live until settlement: a reused numeric ID
/// after removal cannot be confused with one of this patch's objects.
pub struct CreatedPatchParents(Vec<(PathBuf, File)>);

impl CreatedPatchParents {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Remove children before parents. A concurrently populated directory
    /// remains intact; no attribute check is used as a substitute for rmdir.
    pub fn rollback(self) -> io::Result<()> {
        let mut failures = Vec::new();
        for (path, created) in self.0.into_iter().rev() {
            if let Err(error) = remove_created_empty_directory(&path, &created) {
                failures.push(format!("{}: {error}", path.display()));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(io::Error::other(failures.join("; ")))
        }
    }
}

/// Ensure the directory tree exists, recording only FILE_CREATE outcomes.
/// Walk from an owned root instead of reopening mutable parent spellings.
pub fn create_patch_parent_directories(path: &Path) -> io::Result<CreatedPatchParents> {
    let path = normalize_guarded_path(path)?;
    let mut created = CreatedPatchParents(Vec::new());
    if let Err(error) = ensure_patch_parents(&path, &mut created) {
        // Creation may have failed after some parents had already been made.
        return match created.rollback() {
            Ok(()) => Err(error),
            Err(rollback) => Err(io::Error::new(
                error.kind(),
                format!("{error}; parent directory rollback incomplete: {rollback}"),
            )),
        };
    }
    Ok(created)
}

fn ensure_patch_parents(path: &Path, created: &mut CreatedPatchParents) -> io::Result<()> {
    let mut current = PathBuf::new();
    let mut chain = Vec::new();
    for component in path.components() {
        current.push(component);
        match component {
            Component::Prefix(_) | Component::CurDir => {}
            Component::RootDir => chain.push(pin_directory_by_path(&current)?),
            Component::Normal(name) => {
                let parent = chain.last().ok_or_else(missing_guarded_root)?;
                let open = || {
                    open_pinned_existing(parent, name, FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
                        FILE_SHARE_READ | FILE_SHARE_WRITE, true)
                };
                let pinned = match open() {
                    Ok(pinned) => pinned,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        match create_pinned_directory(parent, name) {
                            Ok(handle) => {
                                let index = created.0.len();
                                created.0.push((current.clone(), handle));
                                let pinned = open()?;
                                let original = &created.0[index].1;
                                if crate::file_identity(original)? != crate::file_identity(&pinned)? {
                                    return Err(io::Error::other("created patch parent was replaced"));
                                }
                                pinned
                            }
                            // Another writer already made this directory. It
                            // must not be enrolled in this patch's rollback.
                            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open()?,
                            Err(error) => return Err(directory_pin_error(&current, error)),
                        }
                    }
                    Err(error) => return Err(directory_pin_error(&current, error)),
                };
                check_pinned_directory(&pinned)?;
                chain.push(pinned);
            }
            Component::ParentDir => return Err(missing_guarded_root()),
        }
    }
    Ok(())
}

fn remove_created_empty_directory(path: &Path, original: &File) -> io::Result<()> {
    let parent_path = path.parent().ok_or_else(missing_guarded_root)?;
    let name = path.file_name().ok_or_else(missing_guarded_root)?;
    let parents = match lock_normalized_directory_chain(parent_path) {
        Ok(parents) => parents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let parent = parents.last().ok_or_else(missing_guarded_root)?;
    let current = match open_pinned_existing(
        parent, name, FILE_READ_ATTRIBUTES | DELETE,
        FILE_SHARE_READ | FILE_SHARE_WRITE, true,
    ) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if crate::file_identity(original)? != crate::file_identity(&current)? {
        return Ok(());
    }
    check_pinned_directory(&current)?;
    // The open denies rename/delete and SetFileInformationByHandle acts on
    // the bound directory. Windows atomically refuses a nonempty directory.
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: current is live with DELETE access and info has the required layout.
    if unsafe {
        SetFileInformationByHandle(
            current.as_raw_handle(), FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_DIR_NOT_EMPTY as i32) {
            return Err(error);
        }
    }
    Ok(())
}

/// Pin every directory in a native absolute spelling against rename/removal.
/// Open each child relative to its pinned parent without following a reparse
/// point. A later absolute pathname operation must not rely on the pins alone:
/// delete sharing does not prevent an in-place change to reparse attributes.
/// Sharing violations fail immediately; this never waits on another writer.
pub fn lock_directory_chain(path: &Path) -> io::Result<Vec<File>> {
    let path = normalize_guarded_path(path)?;
    lock_normalized_directory_chain(&path)
}

pub(crate) fn normalize_guarded_path(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory guard requires an absolute path",
        ));
    }
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "parent traversal is not allowed in a guarded path",
        ));
    }
    // Win32 spelling normalization is lexical; it doesn't resolve links.
    // Verbatim paths (including lossless native names) remain unchanged.
    let normalized = std::path::absolute(path)?;
    if normalized.components().next() != path.components().next() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded path normalization changes the path namespace",
        ));
    }
    Ok(normalized)
}

pub(crate) fn lock_normalized_directory_chain(path: &Path) -> io::Result<Vec<File>> {
    let mut current = PathBuf::new();
    let mut handles = Vec::new();
    for component in path.components() {
        let file = match component {
            Component::Prefix(_) => {
                current.push(component);
                continue;
            }
            Component::CurDir => continue,
            Component::RootDir => {
                current.push(component);
                pin_directory_by_path(&current)?
            }
            Component::Normal(name) => {
                current.push(component);
                let parent = handles.last().ok_or_else(missing_guarded_root)?;
                let handle = open_pinned_existing(
                    parent,
                    name,
                    FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    true,
                )
                .map_err(|error| directory_pin_error(&current, error))?;
                check_pinned_directory(&handle)?;
                handle
            }
            Component::ParentDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "parent traversal is not allowed in a guarded path",
                ));
            }
        };
        handles.push(file);
    }
    Ok(handles)
}

pub(crate) fn missing_guarded_root() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "guarded path requires a pinned root",
    )
}

/// Re-check directories already pinned by [`lock_directory_chain`] through
/// their retained handles: each must still be a directory, not a reparse point.
/// The retained handles deny rename and delete, but this check is not atomic
/// with a later absolute pathname lookup.
pub fn validate_pinned_directories(handles: &[File]) -> io::Result<()> {
    handles.iter().try_for_each(check_pinned_directory)
}

/// Pin descendants relative to a retained base directory without reopening
/// the base's pathname. The caller retains the base chain for the operation.
pub fn lock_directory_components_below(
    base: &Path,
    pinned_base: &File,
    path: &Path,
) -> io::Result<Vec<File>> {
    let rest = path.strip_prefix(base).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded path is outside its pinned base",
        )
    })?;
    let mut current = base.to_path_buf();
    let mut handles = Vec::new();
    for component in rest.components() {
        let name = match component {
            Component::Normal(name) => name,
            Component::CurDir => continue,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "parent traversal is not allowed in a guarded path",
                ));
            }
        };
        current.push(name);
        let parent = handles.last().unwrap_or(pinned_base);
        let handle = open_pinned_existing(
            parent,
            name,
            FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            true,
        )
        .map_err(|error| directory_pin_error(&current, error))?;
        check_pinned_directory(&handle)?;
        handles.push(handle);
    }
    Ok(handles)
}

/// Open an independent enumeration cursor for a directory whose chain is
/// still pinned. For a non-root, open only its native basename relative to
/// the pinned parent. Without a parent, only an absolute filesystem root
/// may be opened; the caller must check its identity against the root pin.
pub fn open_pinned_directory_for_listing(path: &Path, parent: Option<&File>) -> io::Result<File> {
    let access = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES;
    if let Some(parent) = parent {
        let name = path.file_name().ok_or_else(missing_guarded_root)?;
        let handle = open_pinned_existing(
            parent,
            name,
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            true,
        )?;
        check_pinned_directory(&handle)?;
        Ok(handle)
    } else if path.is_absolute() && path.parent().is_none() {
        pin_directory_by_path_with_access(path, access)
    } else {
        Err(missing_guarded_root())
    }
}

fn pin_directory_by_path(current: &Path) -> io::Result<File> {
    // Attribute-only handles do not participate in Windows sharing checks.
    // Traverse access pins without requiring permission to list ancestors.
    pin_directory_by_path_with_access(current, FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
}

fn pin_directory_by_path_with_access(current: &Path, access: u32) -> io::Result<File> {
    let handle = OpenOptions::new()
        .read(true)
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(current)
        .map_err(|error| directory_pin_error(current, error))?;
    check_pinned_directory(&handle)?;
    Ok(handle)
}

fn directory_pin_error(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "cannot pin directory {} without following links: {error}",
            path.display()
        ),
    )
}

fn check_pinned_directory(handle: &File) -> io::Result<()> {
    let metadata = handle.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "guarded directory traversal refuses a reparse point or non-directory",
        ));
    }
    Ok(())
}

// Match the WDK ABI without enabling its kernel-mode bindings for this crate.
#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *const UNICODE_STRING,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const SECURITY_QUALITY_OF_SERVICE,
}

#[repr(C)]
union IoStatus {
    status: NTSTATUS,
    pointer: *mut c_void,
}

#[repr(C)]
struct IoStatusBlock {
    status: IoStatus,
    information: usize,
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn NtCreateFile(
        file_handle: *mut HANDLE,
        desired_access: u32,
        object_attributes: *const ObjectAttributes,
        io_status_block: *mut IoStatusBlock,
        allocation_size: *const i64,
        file_attributes: u32,
        share_access: u32,
        create_disposition: u32,
        create_options: u32,
        ea_buffer: *const c_void,
        ea_length: u32,
    ) -> NTSTATUS;
}

const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_DIRECTORY_FILE: u32 = 1;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x0020;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0040;
const FILE_OPEN_FOR_BACKUP_INTENT: u32 = 0x4000;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// Open one existing object relative to an already-open directory. The
/// caller still checks the returned object's type and reparse attributes.
pub(crate) fn open_pinned_existing(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
    backup_semantics: bool,
) -> io::Result<File> {
    let type_options = if backup_semantics {
        FILE_OPEN_FOR_BACKUP_INTENT
    } else {
        FILE_NON_DIRECTORY_FILE
    };
    open_pinned(parent, name, desired_access, share_mode,
        FILE_OPEN_REPARSE_POINT | type_options, FILE_OPEN)
}

/// Create one new regular file without reopening any pathname component.
pub(crate) fn create_pinned_new(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
) -> io::Result<File> {
    open_pinned(parent, name, desired_access, share_mode,
        FILE_OPEN_REPARSE_POINT | FILE_NON_DIRECTORY_FILE, FILE_CREATE)
}

fn create_pinned_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    open_pinned(parent, name, FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
        FILE_DIRECTORY_FILE, FILE_CREATE)
}

fn open_pinned(
    parent: &File,
    name: &OsStr,
    desired_access: u32,
    share_mode: u32,
    options: u32,
    disposition: u32,
) -> io::Result<File> {
    let mut wide = name.encode_wide().collect::<Vec<_>>();
    let invalid_component = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "guarded open requires one native child name",
        )
    };
    if wide.is_empty()
        || matches!(wide.as_slice(), [0x2e] | [0x2e, 0x2e])
        || wide.iter().any(|unit| matches!(*unit, 0 | 0x2f | 0x5c))
    {
        return Err(invalid_component());
    }
    let length = wide
        .len()
        .checked_mul(size_of::<u16>())
        .and_then(|bytes| u16::try_from(bytes).ok())
        .ok_or_else(invalid_component)?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: wide.as_mut_ptr(),
    };
    let qos = SECURITY_QUALITY_OF_SERVICE {
        Length: size_of::<SECURITY_QUALITY_OF_SERVICE>() as u32,
        ImpersonationLevel: SecurityIdentification,
        ContextTrackingMode: 0, // Static tracking, as in SECURITY_IDENTIFICATION.
        EffectiveOnly: false,
    };
    let attributes = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: parent.as_raw_handle(),
        object_name: &name,
        // Start at the parent object rather than looking up its name again.
        // Refuse any reparse that the filesystem or a filter still reports.
        attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        security_descriptor: ptr::null(),
        security_quality_of_service: &qos,
    };
    let mut status_block = IoStatusBlock {
        status: IoStatus {
            pointer: ptr::null_mut(),
        },
        information: 0,
    };
    let mut handle = ptr::null_mut();
    // SAFETY: parent keeps the root handle alive, the counted UTF-16 name and
    // attributes live throughout the synchronous call, and both outputs are
    // valid writable storage.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            desired_access | SYNCHRONIZE,
            &attributes,
            &mut status_block,
            ptr::null(),
            0,
            share_mode,
            disposition,
            FILE_SYNCHRONOUS_IO_NONALERT | options,
            ptr::null(),
            0,
        )
    };
    if status == STATUS_REPARSE_POINT_ENCOUNTERED {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "guarded open refuses a reparse point",
        ));
    }
    if status < 0 {
        // SAFETY: the conversion accepts any NTSTATUS value and uses no pointers.
        return Err(io::Error::from_raw_os_error(unsafe {
            RtlNtStatusToDosError(status) as i32
        }));
    }
    // SAFETY: NtCreateFile succeeded and transferred ownership of this handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}
