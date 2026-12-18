use codex_file_system::WalkDirectoryEntry;
use codex_file_system::WalkEntryMetadata;
use codex_utils_path_uri::PathUri;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io;
use tokio_util::sync::CancellationToken;

use super::check_file_system_cancelled;
use super::native_file_identity;
use super::read_directory_sync;
use super::run_cancellable_file_system_task;
use super::system_time_to_unix_ms;
use crate::ExecutorFileSystemFuture;
use crate::FileSystemSandboxContext;
use crate::ReadDirectoryOutcome;

pub(super) fn read_directory_for_walk<'a>(
    path: &'a PathUri,
    max_entries: usize,
    include_metadata: bool,
    sandbox: Option<&'a FileSystemSandboxContext>,
    no_follow: bool,
) -> ExecutorFileSystemFuture<'a, ReadDirectoryOutcome<WalkDirectoryEntry>> {
    Box::pin(async move {
        let _ = sandbox;
        if max_entries == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bounded directory read limit must be greater than zero",
            ));
        }
        // An opaque parent can contain Unicode children too. Their labels
        // cannot always be joined, so retain native child locators. The
        // reserved prefix check adds no parse/allocation for ordinary roots.
        let native_children = path.encoded_path().starts_with("/%00/bad/path/");
        let path = path.to_abs_path()?;
        run_cancellable_file_system_task(move |cancel| {
            if no_follow {
                check_file_system_cancelled(&cancel)?;
                let (pinned, below) = match pinned_walk_root_for(path.as_path()) {
                    // The walk holds the root chain (rename/delete denied), so
                    // re-check it through those handles and pin only the
                    // components below the root, with the same checks.
                    Some(pinned) => codex_file_system::validate_pinned_directories(&pinned.handles)
                        .and_then(|()| {
                            let base = pinned.handles.last().ok_or_else(|| {
                                io::Error::new(io::ErrorKind::InvalidInput, "walk has no pinned root")
                            })?;
                            codex_file_system::lock_directory_components_below(
                                &pinned.root,
                                base,
                                path.as_path(),
                            )
                        })
                        .map(|below| (Some(pinned), below))
                        .map_err(|error| refused_walk_directory_error(path.as_path(), error))?,
                    None => (
                        None,
                        codex_file_system::lock_directory_chain(path.as_path())
                            .map_err(|error| refused_walk_directory_error(path.as_path(), error))?,
                    ),
                };
                let ancestors = pinned
                    .as_ref()
                    .map_or(&[][..], |pinned| pinned.handles.as_slice());
                let mut chain = below.iter().rev().chain(ancestors.iter().rev());
                let leaf = chain
                    .next()
                    .ok_or_else(|| io::Error::other("walk directory was not pinned"))?;
                let parent = chain.next();
                // ReOpenFile requires a CreateFile-origin handle; directory
                // chain members opened relative to their parent use NtCreateFile.
                let directory =
                    codex_file_system::open_pinned_directory_for_listing(path.as_path(), parent)?;
                if parent.is_none()
                    && native_file_identity(leaf)? != native_file_identity(&directory)?
                {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "walk root changed while opening its directory listing",
                    ));
                }
                return read_pinned_walk_directory(
                    &directory,
                    path.as_path(),
                    native_children,
                    max_entries,
                    include_metadata,
                    &cancel,
                );
            }
            read_directory_sync(
                path.as_path(),
                Some(max_entries),
                &cancel,
                true,
                |name, metadata, is_symlink, error| {
                    use std::os::windows::fs::FileTypeExt;
                    // A followed link whose target is absent is neither a file
                    // nor a directory, so the walker skips it as it always has;
                    // other failures keep their exact path.
                    let absent_target = is_symlink == Some(true)
                        && error.is_some_and(|error| error.kind() == io::ErrorKind::NotFound);
                    let snapshot = match metadata {
                        Some(metadata) => {
                            let is_symlink = is_symlink.unwrap_or_else(|| metadata.is_symlink());
                            WalkEntryMetadata {
                                is_directory: metadata.is_dir()
                                    || metadata.file_type().is_symlink_dir(),
                                is_file: metadata.is_file()
                                    || metadata.file_type().is_symlink_file(),
                                is_symlink,
                                details: include_metadata.then(|| {
                                    Box::new(codex_file_system::WalkFileMetadata {
                                        size: metadata.len(),
                                        created_at_ms: metadata
                                            .created()
                                            .ok()
                                            .map(system_time_to_unix_ms),
                                        modified_at_ms: metadata
                                            .modified()
                                            .ok()
                                            .map(system_time_to_unix_ms),
                                        readonly: Some(metadata.permissions().readonly()),
                                        is_symlink,
                                    })
                                }),
                            }
                        }
                        None if absent_target => WalkEntryMetadata {
                            is_directory: false,
                            is_file: false,
                            is_symlink: true,
                            details: None,
                        },
                        None => {
                            return Ok(Some(WalkDirectoryEntry::Error {
                                path: PathUri::from_host_native_path(path.as_path().join(&name))?,
                                message: error.map_or_else(
                                    || "entry metadata unavailable".into(),
                                    ToString::to_string,
                                ),
                            }));
                        }
                    };
                    walk_directory_entry(path.as_path(), name, native_children, snapshot).map(Some)
                },
            )
        })
        .await
    })
}

fn walk_directory_entry(
    path: &Path,
    name: std::ffi::OsString,
    native_children: bool,
    metadata: WalkEntryMetadata,
) -> io::Result<WalkDirectoryEntry> {
    let file_name = name.to_str();
    let Some(unicode_name) = file_name.filter(|_| !native_children) else {
        let entry = codex_file_system::NativeWalkDirectoryEntry {
            path: PathUri::from_host_native_path(path.join(&name))?,
            file_name: name.to_string_lossy().into_owned(),
            name_is_lossless: file_name.is_some(),
            metadata: Some(metadata),
        };
        return Ok(WalkDirectoryEntry::NativeEntry(Box::new(entry)));
    };
    Ok(WalkDirectoryEntry::Entry {
        file_name: unicode_name.to_owned(),
        metadata: Some(metadata),
    })
}

fn read_pinned_walk_directory(
    directory: &std::fs::File,
    path: &Path,
    native_children: bool,
    max_entries: usize,
    include_metadata: bool,
    cancel: &CancellationToken,
) -> io::Result<ReadDirectoryOutcome<WalkDirectoryEntry>> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
    use windows_sys::Win32::Storage::FileSystem as win32;

    check_file_system_cancelled(cancel)?;

    const NAME_OFFSET: usize = std::mem::offset_of!(win32::FILE_FULL_DIR_INFO, FileName);
    let invalid_record =
        || io::Error::new(io::ErrorKind::InvalidData, "invalid directory enumeration record");
    // FILE_FULL_DIR_INFO records require 8-byte alignment and hold native UTF-16.
    let mut buffer = [0u64; 2048];
    let mut entries = Vec::new();
    let mut kind = win32::FileFullDirectoryRestartInfo;
    loop {
        check_file_system_cancelled(cancel)?;
        // SAFETY: the buffer is aligned, initialized and writable for its
        // entire length; the synchronous call does not retain its pointer.
        let ok = unsafe {
            win32::GetFileInformationByHandleEx(
                directory.as_raw_handle(),
                kind,
                buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&buffer) as u32,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            // An empty volume root can report FILE_NOT_FOUND on its first query.
            if error.raw_os_error().is_some_and(|code| {
                matches!(code as u32, ERROR_FILE_NOT_FOUND | ERROR_NO_MORE_FILES)
            }) {
                return Ok(ReadDirectoryOutcome {
                    entries_examined: entries.len(),
                    entries,
                    limit_reached: false,
                });
            }
            return Err(error);
        }
        kind = win32::FileFullDirectoryInfo;
        // SAFETY: u8 can read the initialized buffer's entire byte representation.
        let bytes = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), std::mem::size_of_val(&buffer))
        };
        let mut offset = 0;
        loop {
            check_file_system_cancelled(cancel)?;
            let remaining = bytes
                .get(offset..)
                .filter(|bytes| bytes.len() >= std::mem::size_of::<win32::FILE_FULL_DIR_INFO>())
                .ok_or_else(invalid_record)?;
            // SAFETY: enough initialized bytes are present for the integer-only
            // structure, including its one-unit trailing member.
            let info = unsafe {
                remaining
                    .as_ptr()
                    .cast::<win32::FILE_FULL_DIR_INFO>()
                    .read_unaligned()
            };
            let next = info.NextEntryOffset as usize;
            let end = if next == 0 { remaining.len() } else { next };
            let name_bytes = info.FileNameLength as usize;
            if !next.is_multiple_of(8)
                || end > remaining.len()
                || name_bytes == 0
                || !name_bytes.is_multiple_of(2)
                || name_bytes > end.saturating_sub(NAME_OFFSET)
            {
                return Err(invalid_record());
            }
            // SAFETY: bounds are checked above, and both the record and the
            // UTF-16 member offset are aligned for u16.
            let name = unsafe {
                std::slice::from_raw_parts(
                    remaining.as_ptr().add(NAME_OFFSET).cast::<u16>(),
                    name_bytes / 2,
                )
            };
            // Skip Win32's virtual current and parent entries as std::fs does.
            if !matches!(name, [46] | [46, 46]) {
                let attributes = info.FileAttributes;
                let is_directory = attributes & win32::FILE_ATTRIBUTE_DIRECTORY != 0;
                // MS-FSA FileFullDirectoryInformation returns a reparse tag in
                // EaSize for reparse records. Match std's name-surrogate test.
                let is_symlink = attributes & win32::FILE_ATTRIBUTE_REPARSE_POINT != 0
                    && info.EaSize & 0x2000_0000 != 0;
                let snapshot = WalkEntryMetadata {
                    is_directory,
                    is_file: !is_directory,
                    is_symlink,
                    details: include_metadata.then(|| {
                        Box::new(codex_file_system::WalkFileMetadata {
                            size: info.EndOfFile as u64,
                            created_at_ms: Some(filetime_to_unix_ms(info.CreationTime)),
                            modified_at_ms: Some(filetime_to_unix_ms(info.LastWriteTime)),
                            readonly: Some(attributes & win32::FILE_ATTRIBUTE_READONLY != 0),
                            is_symlink,
                        })
                    }),
                };
                entries.push(walk_directory_entry(
                    path,
                    std::ffi::OsString::from_wide(name),
                    native_children,
                    snapshot,
                )?);
                if entries.len() == max_entries {
                    return Ok(ReadDirectoryOutcome {
                        entries,
                        entries_examined: max_entries,
                        limit_reached: true,
                    });
                }
            }
            if next == 0 {
                break;
            }
            offset += next;
        }
    }
}

fn filetime_to_unix_ms(ticks: i64) -> i64 {
    // FILETIME counts signed 100 ns intervals from the Windows epoch. Use
    // truncation toward zero, as for the std metadata path before 1970.
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
    ((i128::from(ticks) - UNIX_EPOCH_TICKS) / 10_000) as i64
}

/// Root chain pinned by one no-follow walk for its whole duration.
pub(super) struct PinnedWalkRoot {
    root: PathBuf,
    handles: Vec<std::fs::File>,
}

/// Walks currently holding a pinned root. Entries are weak: a walk that ends
/// or is cancelled releases its handles, and later reads no longer find it.
static PINNED_WALK_ROOTS: std::sync::Mutex<Vec<std::sync::Weak<PinnedWalkRoot>>> =
    std::sync::Mutex::new(Vec::new());

pub(super) async fn pin_walk_root(path: &PathUri) -> Option<Arc<PinnedWalkRoot>> {
    let root = path.to_abs_path().ok()?.as_path().to_path_buf();
    let pinned_root = root.clone();
    let handles = tokio::task::spawn_blocking(move || {
        codex_file_system::lock_directory_chain(&pinned_root)
    })
    .await
    .ok()?
    .ok()?;
    let pinned = Arc::new(PinnedWalkRoot { root, handles });
    let mut roots = PINNED_WALK_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    roots.retain(|root| root.strong_count() > 0);
    roots.push(Arc::downgrade(&pinned));
    Some(pinned)
}

/// The deepest live pinned walk root containing `path`, if any.
fn pinned_walk_root_for(path: &Path) -> Option<Arc<PinnedWalkRoot>> {
    PINNED_WALK_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(std::sync::Weak::upgrade)
        .filter(|pinned| path.starts_with(&pinned.root))
        .max_by_key(|pinned| pinned.root.components().count())
}

/// The no-follow guard refuses links and non-directories as PermissionDenied,
/// which reads like a sandbox denial. Classify a refused directory itself with
/// a query that does not follow it; ancestor and access failures are unchanged.
fn refused_walk_directory_error(path: &Path, error: io::Error) -> io::Error {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    if error.kind() != io::ErrorKind::PermissionDenied {
        return error;
    }
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 => {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "path is a symlink or reparse point; links are not followed or listed",
            )
        }
        Ok(metadata) if !metadata.is_dir() => {
            io::Error::new(io::ErrorKind::NotADirectory, "path is not a directory")
        }
        _ => error,
    }
}
