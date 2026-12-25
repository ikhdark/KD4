//! Moves a rollout between the active and archived collections under the moves lock.

use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use super::open_lock_file;
use super::open_rollout_lock_file;
use super::path;
use super::plain_rollout_path;
use crate::compression::representation_identity::rollout_files_same_identity;
use crate::compression::representation_identity::open_rollout_duplicate;
pub(super) use crate::compression::representation_identity::readers_have_identical_bytes;
use crate::compression::representation_identity::remove_owned_rollout_file;
use crate::compression::representation_identity::rollout_handles_same_identity;
use crate::compression::representation_identity::rollouts_have_identical_bytes;

/// Owns archive/unarchive decisions across both physical collections. Keep this
/// guard through lookups and movement (or an artifact reclamation decision).
pub async fn lock_rollout_moves(codex_home: &Path) -> io::Result<File> {
    let home = codex_home.to_path_buf();
    tokio::task::spawn_blocking(move || foreground_moves(&home))
        .await
        .map_err(io::Error::other)?
}

fn foreground_moves(home: &Path) -> io::Result<File> {
    try_moves(home)?.ok_or_else(|| {
        crate::payload_artifact::request_collection_yield(
            &home.join(crate::payload_artifact::PAYLOAD_DIRECTORY),
        );
        io::Error::new(
            io::ErrorKind::WouldBlock,
            "rollout movement is busy; retry after the current operation",
        )
    })
}

/// Reclamation is optional: skip it when another owner can change locations.
pub async fn try_lock_rollout_moves(codex_home: &Path) -> io::Result<Option<File>> {
    let home = codex_home.to_path_buf();
    tokio::task::spawn_blocking(move || try_moves(&home))
        .await
        .map_err(io::Error::other)?
}

fn try_moves(home: &Path) -> io::Result<Option<File>> {
    let file = open_lock_file(&home.join("rollout-moves.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Moves the current physical rollout representation while excluding compression.
/// Both locations are exclusively owned; callers must first close live writers.
pub async fn move_rollout_to_directory(path: &Path, directory: &Path) -> io::Result<PathBuf> {
    move_rollout_to_directory_with_owner(path, directory, None).await
}

pub async fn move_rollout_to_directory_with_owner(
    path: &Path,
    directory: &Path,
    owner: Option<File>,
) -> io::Result<PathBuf> {
    let path = path.to_path_buf();
    let directory = directory.to_path_buf();
    // Observe settlement in the blocking owner, not in the cancellable waiter.
    let observed_source = codex_protocol::timing::observations::prepare_runtime_async_lane()
        .then(|| crate::diagnostic_revision::store_id(&path));
    let move_rollout = move || {
        let home = path
            .ancestors()
            .find(|ancestor| {
                ancestor.file_name().is_some_and(|name| {
                    name == crate::SESSIONS_SUBDIR || name == crate::ARCHIVED_SESSIONS_SUBDIR
                })
            })
            .and_then(Path::parent)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "rollout move source is outside session storage",
                )
            })?;
        // Owned by the blocking mover even when its async caller is cancelled.
        let _move_owner = match owner {
            Some(owner) => owner,
            None => foreground_moves(home)?,
        };
        let plain_path = plain_rollout_path(&path);
        let parent = plain_path.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "rollout path has no parent")
        })?;
        let plain_path =
            std::fs::canonicalize(parent)?.join(plain_path.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "rollout path has no file name")
            })?);
        std::fs::create_dir_all(&directory)?;
        let lock_directory = std::fs::canonicalize(&directory)?;
        let plain_destination = lock_directory.join(plain_path.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "rollout path has no file name")
        })?);
        if plain_path == plain_destination {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rollout move has identical endpoints",
            ));
        }
        // Stable ordering prevents inverse relocations from deadlocking.
        let mut lock_paths = [&plain_path, &plain_destination];
        lock_paths.sort();
        let first_lock = open_rollout_lock_file(lock_paths[0])?;
        first_lock.try_lock().map_err(io::Error::from)?;
        let second_lock = open_rollout_lock_file(lock_paths[1])?;
        second_lock.try_lock().map_err(io::Error::from)?;
        let compressed_source = path::compressed_rollout_path(&plain_path);
        let current_source = if plain_path.try_exists()? {
            &plain_path
        } else {
            &compressed_source
        };
        let mut duplicate = None;
        // The pathname checks only select files. Equality is established on
        // descriptors that stay open, so the removal below can be bound to the
        // very objects that were compared.
        let mut source_handle: Option<File> = None;
        let mut duplicate_handles: Vec<(PathBuf, File)> = Vec::new();
        for destination in [
            &plain_destination,
            &path::compressed_rollout_path(&plain_destination),
        ] {
            if destination.try_exists()? {
                let source_file = match source_handle.take() {
                    Some(file) => file,
                    None => open_rollout_duplicate(current_source)?,
                };
                std::io::Seek::rewind(&mut &source_file)?;
                let destination_file = open_rollout_duplicate(destination)?;
                if !rollouts_have_identical_bytes(
                    (current_source, &source_file),
                    (destination, &destination_file),
                )? {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("conflicting rollout destination: {}", destination.display()),
                    ));
                }
                source_handle = Some(source_file);
                duplicate_handles.push((destination.clone(), destination_file));
                duplicate = Some(destination.clone());
            }
        }
        // An interrupted materialization can leave identical copies, but a
        // conflicting sibling is not ours to discard on archive or restore.
        if current_source == &plain_path {
            super::reconcile_append_representations(&plain_path, &compressed_source)?;
        }
        let source = current_source;
        if let Some(destination) = duplicate {
            let source_handle = source_handle.ok_or_else(|| {
                io::Error::other("rollout duplicate comparison retained no source descriptor")
            })?;
            // Never discard the only other copy: each destination must still
            // name the object it was compared against.
            for (compared_path, compared) in &duplicate_handles {
                if !rollout_handles_same_identity(&open_rollout_duplicate(compared_path)?, compared)? {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "rollout duplicate destination was replaced; source retained: {}",
                            compared_path.display()
                        ),
                    ));
                }
            }
            // Remove only the file that was compared, not a name substituted since.
            remove_owned_rollout_file(source, &source_handle)?;
            drop(source_handle);
            drop(duplicate_handles);
            return Ok(destination);
        }
        let file_name = source.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "rollout path has no file name")
        })?;
        std::fs::create_dir_all(&directory)?;
        let destination = directory.join(file_name);
        // Publish without clobbering a non-cooperating destination creation.
        // Archive and active collections live on the same filesystem.
        move_rollout_no_replace(source, &destination)?;
        Ok(destination)
    };
    tokio::task::spawn_blocking(move || {
        let result = move_rollout();
        if let Some(source) = observed_source {
            let _ = codex_protocol::timing::observations::enqueue_runtime(
                "rollout_move_settled", "", "", &source,
                serde_json::json!({
                    "source_store_id": source,
                    "destination_store_id": result.as_deref().ok().map(crate::diagnostic_revision::store_id),
                    "outcome": if result.is_ok() { "moved" } else { "error" },
                    "error_kind": result.as_ref().err().map(|e| format!("{:?}", e.kind())),
                    "scope": "physical_rollout_only_not_index_settlement",
                }),
            );
        }
        result
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(windows)]
fn move_rollout_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let source: Vec<u16> = source.as_os_str().encode_wide().chain(Some(0)).collect();
    let destination: Vec<u16> = destination
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();
    // No REPLACE_EXISTING or COPY_ALLOWED: an existing target or a sharing
    // violation leaves both directory entries unchanged. A hard-link/unlink
    // move would publish a duplicate before discovering a source delete denial.
    let moved = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            0,
        )
    };
    if moved == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn move_rollout_no_replace(source: &Path, destination: &Path) -> io::Result<()> {
    std::fs::hard_link(source, destination)?;
    std::fs::remove_file(source)
}

/// Restore a validated stage without clobbering another copy. An interrupted
/// older hard-link restore may leave both names bound to the same file.
pub fn restore_staged_rollout_no_replace(stage: &Path, original: &Path) -> io::Result<()> {
    if !rollout_files_same_identity(stage, stage)? {
        return Err(io::Error::other("staged rollout identity changed; evidence retained"));
    }
    #[cfg(windows)]
    let result = move_rollout_no_replace(stage, original);
    #[cfg(not(windows))]
    let result = std::fs::hard_link(stage, original);
    match result {
        #[cfg(windows)]
        Ok(()) => return Ok(()),
        #[cfg(not(windows))]
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    if !rollout_files_same_identity(stage, original)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "rollout restore conflict; both files retained",
        ));
    }
    std::fs::remove_file(stage)
}
