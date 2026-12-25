//! Owns the proof that a rollout file is unchanged from extraction to commit.

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::compression;

pub(crate) async fn rollout_source_version(
    path: &Path,
) -> anyhow::Result<(PathBuf, u64, Option<SystemTime>)> {
    let path = crate::existing_rollout_path(path)
        .await
        .ok_or_else(|| anyhow::anyhow!("rollout is missing"))?;
    let metadata = tokio::fs::metadata(&path).await?;
    Ok((path, metadata.len(), metadata.modified().ok()))
}

/// Prepare the canonical source fence outside SQLite. After writer admission
/// the callback never waits for a rollout lock: writers already holding one
/// can finish, and a busy source is left pending.
pub(super) async fn prepare_reconciliation_source_fence(
    source_version: (PathBuf, u64, Option<SystemTime>),
    stamp: Option<RolloutFileStamp>,
) -> anyhow::Result<impl FnOnce() -> anyhow::Result<(File, File)> + Send> {
    let (physical, length, modified) = source_version;
    let lock_path = physical.clone();
    let (representation, writer) = tokio::task::spawn_blocking(move || {
        compression::prepare_rollout_source_fence(&lock_path)
    })
    .await??;
    Ok(move || {
        representation.try_lock_shared().map_err(std::io::Error::from)?;
        writer.try_lock_shared().map_err(std::io::Error::from)?;
        let active = compression::existing_rollout_path_blocking(&physical);
        anyhow::ensure!(
            active.as_deref() == Some(physical.as_path()),
            "rollout representation changed during metadata extraction; reconciliation remains pending"
        );
        let file = File::open(&physical)?;
        let current = file.metadata()?;
        anyhow::ensure!(
            current.len() == length
                && current.modified().ok().zip(modified).is_some_and(|(a, b)| a == b)
                && stamp.as_ref().is_none_or(|expected| {
                    RolloutFileStamp::from_file(&file, &current).as_ref() == Some(expected)
                }),
            "rollout changed during metadata extraction; reconciliation remains pending"
        );
        Ok((representation, writer))
    })
}

pub(crate) async fn prepare_request_source_fence(
    source_version: (PathBuf, u64, Option<SystemTime>),
) -> anyhow::Result<impl FnOnce() -> anyhow::Result<(File, File)> + Send> {
    prepare_reconciliation_source_fence(source_version, None).await
}

/// A filesystem identity in addition to the timestamps and length: a pathname,
/// mtime, and length can all survive an atomic replacement.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct RolloutFileStamp {
    identity: (u64, u64),
    created: Option<SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
    len: u64,
    modified: SystemTime,
}

impl RolloutFileStamp {
    fn from_file(_file: &File, metadata: &std::fs::Metadata) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(unix)]
        let identity = (metadata.dev(), metadata.ino());
        #[cfg(windows)]
        let identity = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
            use windows_sys::Win32::Storage::FileSystem::GetFileInformationByHandle;
            let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
            // SAFETY: the live file owns the handle; success initializes info.
            if unsafe { GetFileInformationByHandle(_file.as_raw_handle().cast(), info.as_mut_ptr()) }
                == 0
            {
                return None;
            }
            let info = unsafe { info.assume_init() };
            (
                u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            )
        };
        #[cfg(not(any(unix, windows)))]
        let identity = return None;
        Some(Self {
            identity,
            created: metadata.created().ok(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            len: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

/// Preserve the state owner's existing optimistic preflight and additionally
/// require physical identity before reusing a result in this runtime's memo.
#[derive(Debug, Eq, PartialEq)]
pub(super) struct RolloutSourceVersion {
    pub(super) state_version: (PathBuf, u64, Option<SystemTime>),
    pub(super) stamp: Option<RolloutFileStamp>,
}

pub(super) async fn backfill_source_version(path: &Path) -> std::io::Result<RolloutSourceVersion> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let (physical, file) = compression::open_rollout_file_with_retry(&path)?;
        let metadata = file.metadata()?;
        let stamp = RolloutFileStamp::from_file(&file, &metadata);
        let modified = stamp
            .as_ref()
            .map(|stamp| stamp.modified)
            .or_else(|| metadata.modified().ok());
        Ok(RolloutSourceVersion {
            state_version: (physical, metadata.len(), modified),
            stamp,
        })
    })
    .await
    .map_err(std::io::Error::other)?
}
