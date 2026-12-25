use codex_utils_path_uri::PathUri;
use std::path::Path;
use tokio::io;
use tokio_util::sync::CancellationToken;

use super::DirectFileSystem;
use super::check_file_system_cancelled;
use super::run_cancellable_file_system_task;
use crate::CopyOptions;
use crate::CreateDirectoryOptions;
use crate::FileSystemResult;
use crate::FileSystemSandboxContext;
use crate::RemoveOptions;
use std::path::PathBuf;

impl DirectFileSystem {
    pub(super) async fn write_file(
        &self,
        path: &PathUri,
        contents: Vec<u8>,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        tokio::task::spawn_blocking(move || {
            let paths = codex_file_system::resolve_symlink_write_paths(path.as_path())?;
            codex_file_system::write_bytes_atomically_without_sync(&paths.write_path, &contents)
        })
        .await
        .map_err(io::Error::other)?
    }

    pub(super) async fn create_directory(
        &self,
        path: &PathUri,
        options: CreateDirectoryOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        if options.recursive {
            tokio::fs::create_dir_all(path.as_path()).await?;
        } else {
            tokio::fs::create_dir(path.as_path()).await?;
        }
        Ok(())
    }

    pub(super) async fn remove(
        &self,
        path: &PathUri,
        options: RemoveOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        let path = path.to_abs_path()?;
        // Metadata and deletion share one worker handoff. Check cancellation
        // again before the destructive step, as the old await boundary allowed.
        run_cancellable_file_system_task(move |cancel| {
            remove_sync(path.as_path(), options, || {
                check_file_system_cancelled(&cancel)
            })
        })
        .await
    }

    pub(super) async fn copy(
        &self,
        source_path: &PathUri,
        destination_path: &PathUri,
        options: CopyOptions,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> FileSystemResult<()> {
        let _ = sandbox;
        let source_path = source_path.to_abs_path()?.into_path_buf();
        let destination_path = destination_path.to_abs_path()?.into_path_buf();
        run_cancellable_file_system_task(move |cancel| {
            let metadata = std::fs::symlink_metadata(source_path.as_path())?;
            let file_type = metadata.file_type();

            if file_type.is_dir() {
                if !options.recursive {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "fs/copy requires recursive: true when sourcePath is a directory",
                    ));
                }
                let source_root = std::fs::canonicalize(&source_path)?;
                copy_dir_recursive(&source_path, &destination_path, &source_root, &cancel)?;
                return Ok(());
            }

            if file_type.is_symlink() {
                check_file_system_cancelled(&cancel)?;
                copy_symlink(source_path.as_path(), destination_path.as_path())?;
                return Ok(());
            }

            if file_type.is_file() {
                check_file_system_cancelled(&cancel)?;
                std::fs::copy(source_path.as_path(), destination_path.as_path())?;
                return Ok(());
            }

            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "fs/copy only supports regular files, directories, and symlinks",
            ))
        })
        .await
    }
}

fn remove_sync(
    path: &Path,
    options: RemoveOptions,
    before_remove: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    use std::os::windows::fs::FileTypeExt;

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if options.force && error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    before_remove()?;
    let file_type = metadata.file_type();
    let result = if file_type.is_symlink_dir() {
        std::fs::remove_dir(path)
    } else if file_type.is_dir() {
        if options.recursive {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_dir(path)
        }
    } else {
        std::fs::remove_file(path)
    };
    finish_remove(path, options.force, result)
}

fn finish_remove(path: &Path, force: bool, result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if force && error.kind() == io::ErrorKind::NotFound => {
            // Recursive deletion can report a missing child while the root
            // remains. Check only this failure path, without retrying deletion
            // against a potentially recreated object.
            match std::fs::symlink_metadata(path) {
                Err(absence) if absence.kind() == io::ErrorKind::NotFound => Ok(()),
                _ => Err(error),
            }
        }
        result => result,
    }
}

fn copy_dir_recursive(
    source: &Path,
    target: &Path,
    source_root: &Path,
    cancel: &CancellationToken,
) -> io::Result<()> {
    // An invalid destination is a request error that precedes every
    // destination effect, so it carries no partial-copy recovery context.
    reject_destination_in_source(target, source_root)?;
    let mut progress = codex_file_system::CopyFailure {
        completed_entries: 0,
        target_may_have_changed: false,
        destination: target.display().to_string(),
        cause: String::new(),
    };
    copy_dir_recursive_with_progress(source, target, source_root, cancel, &mut progress).map_err(
        |error| {
            progress.cause = error.to_string();
            io::Error::new(error.kind(), progress)
        },
    )
}

fn copy_dir_recursive_with_progress(
    source: &Path,
    target: &Path,
    source_root: &Path,
    cancel: &CancellationToken,
    progress: &mut codex_file_system::CopyFailure,
) -> io::Result<()> {
    progress.target_may_have_changed = false;
    check_file_system_cancelled(cancel)?;
    reject_destination_in_source(target, source_root)?;
    check_file_system_cancelled(cancel)?;
    let existed = target.try_exists()?;
    progress.target_may_have_changed = !existed;
    std::fs::create_dir_all(target)?;
    progress.completed_entries += u64::from(!existed);
    progress.target_may_have_changed = false;
    for entry in std::fs::read_dir(source)? {
        check_file_system_cancelled(cancel)?;
        let entry = entry?;
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            copy_dir_recursive_with_progress(
                &source_path,
                &target_path,
                source_root,
                cancel,
                progress,
            )?;
        } else if file_type.is_file() {
            reject_destination_in_source(&target_path, source_root)?;
            check_file_system_cancelled(cancel)?;
            progress.target_may_have_changed = true;
            std::fs::copy(&source_path, &target_path)?;
            progress.completed_entries += 1;
            progress.target_may_have_changed = false;
        } else if file_type.is_symlink() {
            check_file_system_cancelled(cancel)?;
            progress.target_may_have_changed = true;
            copy_symlink(&source_path, &target_path)?;
            progress.completed_entries += 1;
            progress.target_may_have_changed = false;
        }
    }
    check_file_system_cancelled(cancel)
}

fn reject_destination_in_source(destination: &Path, source_root: &Path) -> io::Result<()> {
    let destination = resolve_existing_path(destination)?;
    if destination.starts_with(source_root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "fs/copy cannot copy a directory to itself or one of its descendants",
        ));
    }
    Ok(())
}

fn copy_symlink(source: &Path, target: &Path) -> io::Result<()> {
    let link_target = std::fs::read_link(source)?;

    {
        if symlink_points_to_directory(source)? {
            std::os::windows::fs::symlink_dir(&link_target, target)
        } else {
            std::os::windows::fs::symlink_file(&link_target, target)
        }
    }
}

fn symlink_points_to_directory(source: &Path) -> io::Result<bool> {
    use std::os::windows::fs::FileTypeExt;

    Ok(std::fs::symlink_metadata(source)?
        .file_type()
        .is_symlink_dir())
}

pub(crate) fn resolve_existing_path(path: &Path) -> io::Result<PathBuf> {
    let mut unresolved_suffix = Vec::new();
    let mut existing_path = path;
    loop {
        match std::fs::symlink_metadata(existing_path) {
            Ok(_) => break, // Even a dangling link is an existing directory entry.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let Some(file_name) = existing_path.file_name() else {
            break;
        };
        unresolved_suffix.push(file_name.to_os_string());
        let Some(parent) = existing_path.parent() else {
            break;
        };
        existing_path = parent;
    }

    let mut resolved = std::fs::canonicalize(existing_path)?;
    for file_name in unresolved_suffix.iter().rev() {
        resolved.push(file_name);
    }
    Ok(resolved)
}
