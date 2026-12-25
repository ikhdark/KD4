//! Owns proof that a provisional assignment's launcher is still alive.

use std::fs::File;
use std::fs::OpenOptions;
use std::fs::TryLockError;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use codex_agent_task_store::StoreError;
use codex_agent_task_store::StoreResult;
use uuid::Uuid;

const TASK_LAUNCH_LEASE_DIR: &str = "agent-task-launch-leases";

/// Custody of one provisional assignment until the launch or rollback settles.
/// A process exit releases the OS lock even if the pathname remains.
pub(crate) struct TaskLaunchLease {
    pub(super) owner: String,
    path: PathBuf,
    file: Option<File>,
}

impl TaskLaunchLease {
    pub(super) async fn acquire(home: &Path) -> StoreResult<Self> {
        let owner = Uuid::new_v4().to_string();
        let directory = home.join(TASK_LAUNCH_LEASE_DIR);
        tokio::task::spawn_blocking(move || -> io::Result<Self> {
            std::fs::create_dir_all(&directory)?;
            let path = directory.join(&owner);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)?;
            let lease = Self {
                owner,
                path,
                file: Some(file),
            };
            if let Some(file) = &lease.file {
                file.try_lock().map_err(io::Error::other)?;
            }
            Ok(lease)
        })
        .await
        .map_err(io::Error::other)?
        .map_err(StoreError::from)
    }

    pub(super) async fn is_live(home: &Path, owner: &str) -> StoreResult<bool> {
        // Only canonical launch IDs may select a pathname.
        let Ok(id) = Uuid::parse_str(owner) else {
            return Ok(false);
        };
        if id.to_string() != owner {
            return Ok(false);
        }
        let path = home.join(TASK_LAUNCH_LEASE_DIR).join(owner);
        let owner = owner.to_owned();
        tokio::task::spawn_blocking(move || -> io::Result<bool> {
            let file = match OpenOptions::new().read(true).write(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
            match file.try_lock() {
                Ok(()) => {
                    // This ID cannot be acquired again: launch uses create_new
                    // on a freshly generated ID. Reclaim the unlocked marker.
                    drop(Self {
                        owner,
                        path,
                        file: Some(file),
                    });
                    Ok(false)
                }
                Err(TryLockError::WouldBlock) => Ok(true),
                Err(TryLockError::Error(error)) => Err(error),
            }
        })
        .await
        .map_err(io::Error::other)?
        .map_err(StoreError::from)
    }
}

impl Drop for TaskLaunchLease {
    fn drop(&mut self) {
        // Close before unlinking so cleanup also works on Windows.
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}
