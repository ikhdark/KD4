//! Owns admitting a rollout path into an archive, restore or delete.

use std::ffi::OsStr;
use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(in crate::local) async fn scoped_rollout_path_async(
    root: PathBuf,
    rollout_path: PathBuf,
    root_name: &'static str,
) -> ThreadStoreResult<PathBuf> {
    let original_path = rollout_path.clone();
    let retry_root = root.clone();
    let result = tokio::task::spawn_blocking(move || scoped_rollout_path(root, &rollout_path, root_name))
        .await
        .map_err(|err| ThreadStoreError::Internal {
            message: format!("rollout path validation worker failed: {err}"),
        })?;
    match result {
        Ok(path) => Ok(path),
        Err(error) => {
            // Compression can replace the discovered spelling before canonicalization.
            // Retry only a changed representation, with the same directory scope check.
            let Some(current) = codex_rollout::existing_rollout_path(&original_path).await else {
                return Err(error);
            };
            if current == original_path {
                return Err(error);
            }
            tokio::task::spawn_blocking(move || scoped_rollout_path(retry_root, &current, root_name))
            .await
            .map_err(|err| ThreadStoreError::Internal {
                message: format!("rollout path validation worker failed: {err}"),
            })?
        }
    }
}

pub(in crate::local) fn scoped_rollout_path(
    root: PathBuf,
    rollout_path: &Path,
    root_name: &str,
) -> ThreadStoreResult<PathBuf> {
    let canonical_root =
        std::fs::canonicalize(&root).map_err(|err| ThreadStoreError::Internal {
            message: format!(
                "failed to resolve {root_name} directory `{}`: {err}",
                root.display()
            ),
        })?;
    let canonical_rollout_path =
        std::fs::canonicalize(rollout_path).map_err(|_| ThreadStoreError::InvalidRequest {
            message: format!(
                "rollout path `{}` must be in {root_name} directory",
                rollout_path.display()
            ),
        })?;
    if canonical_rollout_path.starts_with(&canonical_root) {
        Ok(canonical_rollout_path)
    } else {
        Err(ThreadStoreError::InvalidRequest {
            message: format!(
                "rollout path `{}` must be in {root_name} directory",
                rollout_path.display()
            ),
        })
    }
}

pub(in crate::local) fn matching_rollout_file_name(
    rollout_path: &Path,
    thread_id: ThreadId,
    display_path: &Path,
) -> ThreadStoreResult<std::ffi::OsString> {
    let Some(file_name) = rollout_path.file_name().map(OsStr::to_owned) else {
        return Err(ThreadStoreError::InvalidRequest {
            message: format!(
                "rollout path `{}` missing file name",
                display_path.display()
            ),
        });
    };
    let required_plain_suffix = format!("{thread_id}.jsonl");
    let required_compressed_suffix = format!("{required_plain_suffix}.zst");
    let file_name_str = file_name.to_string_lossy();
    if file_name_str.ends_with(required_plain_suffix.as_str())
        || file_name_str.ends_with(required_compressed_suffix.as_str())
    {
        Ok(file_name)
    } else {
        Err(ThreadStoreError::InvalidRequest {
            message: format!(
                "rollout path `{}` does not match thread id {thread_id}",
                display_path.display()
            ),
        })
    }
}
