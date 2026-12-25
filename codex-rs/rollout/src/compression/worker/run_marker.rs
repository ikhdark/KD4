//! Owns the cross-process claim with cooldown for a compression pass.

use std::fs::File;
use std::io::Write;
use std::io;
use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

pub(super) const RUN_MARKER_STALE_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

const RUN_MARKER_FILE_NAME: &str = "rollout-compression.lock";

// Keep the inode stable: ownership is the OS lock, and nonempty contents
// record the cooldown after a completed run.
pub(in crate::compression) struct CompressionRunMarker {
    file: File,
    clear_on_drop: bool,
}

impl CompressionRunMarker {
    pub(in crate::compression) fn try_claim(codex_home: &Path) -> io::Result<Option<Self>> {
        let marker_dir = codex_home.join(".tmp");
        std::fs::create_dir_all(&marker_dir)?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(marker_dir.join(RUN_MARKER_FILE_NAME))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(err) => return Err(err.into()),
        }
        let metadata = file.metadata()?;
        let stale = metadata
            .modified()
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age >= RUN_MARKER_STALE_AFTER);
        if metadata.len() > 0 && !stale {
            return Ok(None);
        }
        let mut marker = Self { file, clear_on_drop: true };
        marker.file.set_len(0)?;
        writeln!(
            marker.file,
            "pid={} started_at={:?}",
            std::process::id(),
            SystemTime::now()
        )?;
        Ok(Some(marker))
    }

    pub(in crate::compression) fn persist(mut self) {
        self.clear_on_drop = false;
    }
}

impl Drop for CompressionRunMarker {
    fn drop(&mut self) {
        if self.clear_on_drop {
            let _ = self.file.set_len(0);
        }
    }
}
