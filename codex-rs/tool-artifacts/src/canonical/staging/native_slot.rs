//! Owns the slot files that bound staging across processes.

use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::ToolOutputArtifactId;
use crate::configure_no_follow_open;
use crate::remaining_admission_time;
use crate::sync_parent_directory;
use super::admission::StageAdmission;
use super::cleanup_stage_generation;

// Four stable native lock files bound staging across every process sharing a
// home. Each slot records its generation before writing data; after a crash it
// cannot be reused until that exact generation's pending files are reclaimed.
// This is independent of the retention lock, which never covers staging IO.
#[derive(Serialize, Deserialize)]
struct StageSlotRecord {
    thread: String,
    id: String,
    tag: String,
}

pub(crate) struct NativeStageSlot {
    _lock: File,
    root: PathBuf,
    record_path: PathBuf,
    next_path: PathBuf,
}

impl NativeStageSlot {
    pub(super) fn acquire(home: &Path, deadline: tokio::time::Instant) -> std::io::Result<Self> {
        remaining_admission_time(deadline)?;
        let directory = home.join("tool-output-staging");
        match std::fs::create_dir(&directory) {
            Ok(()) => sync_parent_directory(&directory)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let mut last_error = None;
        for index in 0..4 {
            remaining_admission_time(deadline)?;
            let path = directory.join(format!("slot-{index}.lock"));
            let open = |create| {
                let mut options = File::options();
                options.read(true).write(true).create_new(create);
                configure_no_follow_open(&mut options);
                options.open(&path)
            };
            let file = match open(true) {
                Ok(file) => {
                    file.sync_all()?;
                    sync_parent_directory(&path)?;
                    file
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => open(false)?,
                Err(error) => return Err(error),
            };
            if !file.metadata()?.is_file() {
                return Err(std::io::Error::other("invalid staging slot"));
            }
            remaining_admission_time(deadline)?;
            if let Err(error) = file.try_lock() {
                last_error = Some(std::io::Error::from(error));
                continue;
            }
            remaining_admission_time(deadline)?;
            let mut slot = Self {
                _lock: file,
                root: home.join("tool-output"),
                record_path: path.with_extension("json"),
                next_path: path.with_extension("next"),
            };
            match slot.recover_previous() {
                Ok(()) => {
                    // Finish recovery under the lock, but do not admit an expired slot.
                    remaining_admission_time(deadline)?;
                    return Ok(slot);
                }
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "shared artifact staging capacity exhausted",
            )
        }))
    }

    fn recover_previous(&mut self) -> std::io::Result<()> {
        let mut options = File::options();
        options.read(true);
        configure_no_follow_open(&mut options);
        let file = match options.open(&self.record_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return self.clear(),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() || file.metadata()?.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "invalid or oversized staging slot record",
            ));
        }
        let mut bytes = Vec::new();
        file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "staging slot record grew beyond its limit",
            ));
        }
        if !bytes.is_empty() {
            let record: StageSlotRecord =
                serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
            let thread = Path::new(&record.thread);
            if thread.components().count() != 1
                || !matches!(
                    thread.components().next(),
                    Some(std::path::Component::Normal(_))
                )
            {
                return Err(std::io::Error::other("invalid staging owner namespace"));
            }
            let id = record
                .id
                .parse::<ToolOutputArtifactId>()
                .map_err(std::io::Error::other)?;
            let tag = uuid::Uuid::parse_str(&record.tag).map_err(std::io::Error::other)?;
            cleanup_stage_generation(&self.root.join(thread), id, tag)?;
        }
        self.clear()
    }

    pub(super) fn record(
        &mut self,
        directory: &Path,
        id: ToolOutputArtifactId,
        tag: uuid::Uuid,
    ) -> std::io::Result<()> {
        if directory.parent() != Some(self.root.as_path()) {
            return Err(std::io::Error::other("invalid staging directory"));
        }
        let record = StageSlotRecord {
            thread: directory
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| std::io::Error::other("invalid staging thread"))?
                .to_owned(),
            id: id.to_string(),
            tag: tag.to_string(),
        };
        let bytes = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        if bytes.len() > 64 * 1024 {
            return Err(std::io::Error::other(
                "staging slot record exceeds its limit",
            ));
        }
        // The lock inode never moves. A fixed-size, fixed-name next generation
        // makes short writes/crashes retryable without accumulating temp files.
        let mut options = File::options();
        options.write(true).create(true).truncate(true);
        configure_no_follow_open(&mut options);
        let mut file = options.open(&self.next_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&self.next_path, &self.record_path)?;
        sync_parent_directory(&self.record_path)
    }

    pub(super) fn clear(&mut self) -> std::io::Result<()> {
        let mut changed = false;
        for path in [&self.record_path, &self.next_path] {
            match std::fs::remove_file(path) {
                Ok(()) => changed = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        if changed {
            sync_parent_directory(&self.record_path)
        } else {
            Ok(())
        }
    }
}

pub(crate) async fn reserve_native_stage_slot(
    home: PathBuf,
    admission: StageAdmission,
    deadline: tokio::time::Instant,
) -> Result<(StageAdmission, NativeStageSlot), String> {
    // The worker, not its cancellable observer, owns admission while storage is blocked.
    tokio::task::spawn_blocking(move || {
        acquire_native_stage_slot_blocking(&home, deadline).map(|slot| (admission, slot))
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

pub(crate) fn acquire_native_stage_slot_blocking(
    home: &Path,
    deadline: tokio::time::Instant,
) -> std::io::Result<NativeStageSlot> {
    // Another process can hold every slot. Spend only the time left by
    // in-process admission, including time queued for this worker.
    loop {
        match NativeStageSlot::acquire(home, deadline) {
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(
                    remaining_admission_time(deadline)?.min(std::time::Duration::from_millis(50)),
                );
            }
            result => return result,
        }
    }
}
