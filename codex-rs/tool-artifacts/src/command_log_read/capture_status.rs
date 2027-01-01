//! Owns the terminal status a finished command capture recorded beside its log.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::SystemTime;

use crate::ReadToolOutputError;

const PIPE_CAPTURE_MISMATCH: &str = "Cannot select a pipe without matching terminal command-log metadata.";

/// A log that stopped at its ceiling ends mid-stream; every read says so.
pub(super) struct CaptureCeiling {
    pub(super) omitted: u64,
    /// False when other loss was recorded too, so `omitted` is a lower bound.
    pub(super) omitted_is_exact: bool,
    pub(super) note: String,
    pub(super) limit: Option<u64>,
}

pub(super) struct CaptureStatus {
    pub(super) retained_bytes: u64,
    pub(super) pipe: Option<crate::command_log::PipeView>,
    mixed_bytes: u64,
    pub(super) claimed_sha256: Option<String>,
    /// Producer call that wrote the log; diagnostic attribution only.
    pub(super) origin: Option<String>,
    pub(super) complete: bool,
    pub(super) ceiling: Option<CaptureCeiling>,
    shared_read_modified: Option<SystemTime>,
    /// The command still writes. What this read covers is the log up to `retained_bytes`.
    pub(super) live: bool,
}

impl CaptureStatus {
    pub(super) fn write_excluded(&self) -> bool {
        self.shared_read_modified.is_none() && !self.live
    }

    pub(super) fn recheck_shared_read(&self, file: &File) -> Result<(), ReadToolOutputError> {
        if let Some(modified) = self.shared_read_modified {
            let metadata = file.metadata().map_err(ReadToolOutputError::inspect_failed)?;
            if metadata.len() != self.mixed_bytes
                || metadata.modified().map_err(ReadToolOutputError::inspect_failed)? != modified
            {
                return Err(ReadToolOutputError::Io("command log changed during recovery".into()));
            }
        }
        Ok(())
    }
}

fn pin_finished_command_log(path: &Path) -> Result<File, crate::ReadToolOutputError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
    let mut options = std::fs::OpenOptions::new();
    options.read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    crate::configure_no_follow_open(&mut options);
    options.open(path).map_err(|error| {
        if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
            ReadToolOutputError::StillWriting
        } else {
            ReadToolOutputError::Io(error.to_string())
        }
    })
}

/// Return None when there is no command log at `path`.
pub(super) fn read_capture_status(
    path: &Path, thread_id: &str, artifact_id: &str,
    stream: Option<&codex_protocol::protocol::ExecOutputStream>,
    cancellation: Option<&tokio_util::sync::CancellationToken>,
) -> Result<Option<(File, CaptureStatus)>, crate::ReadToolOutputError> {
    use crate::ReadToolOutputError as Error;

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::inspect_failed(error)),
    };
    let require_regular = |metadata: &std::fs::Metadata| {
        if !metadata.is_file() || crate::metadata_is_reparse_point(metadata) {
            return Err(Error::Io("command log is not a regular file".into()));
        }
        Ok(())
    };
    require_regular(&metadata)?;
    let unavailable = |error| match error {
        Error::Expired => Error::Io("command log became unavailable before capture status was read".into()),
        error => error,
    };
    let (file, write_excluded) = match pin_finished_command_log(path) {
        Ok(file) => (file, true),
        Err(Error::StillWriting) => {
            // A producer can retain a writer-capable clone on filesystems
            // without ReOpenFile support. Require its terminal status before
            // reading, and never cache a line index for this fallback.
            let (file, _) = crate::open_regular_artifact(path).map_err(unavailable)?;
            (file, false)
        }
        Err(error) => return Err(unavailable(error)),
    };
    // Derive the length from the very handle that will serve every selection.
    // A sharing conflict without terminal status means capture is still live.
    let metadata = file.metadata().map_err(Error::inspect_failed)?;
    require_regular(&metadata)?;
    let status_path = path.with_extension("status");
    let status_file = crate::open_regular_artifact(&status_path);
    if matches!(status_file, Err(Error::Expired)) && !write_excluded && stream.is_none() {
        return Ok(Some((file, CaptureStatus {
            retained_bytes: metadata.len(),
            pipe: None,
            mixed_bytes: metadata.len(),
            claimed_sha256: None,
            origin: None,
            complete: false,
            ceiling: None,
            shared_read_modified: None,
            live: true,
        })));
    }
    let (status_file, _) = status_file.map_err(|error| match error {
        Error::Expired if !write_excluded => Error::StillWriting,
        Error::Expired => Error::Io("command log is present but terminal capture status is unavailable".into()),
        error => error,
    })?;
    let mut status = Vec::new();
    let limit = crate::capture::COMMAND_STATUS_LIMIT;
    status_file.take(limit as u64 + 1).read_to_end(&mut status)
        .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))?;
    if status.len() > limit {
        return Err(crate::ReadToolOutputError::Io("command status exceeds its byte limit".into()));
    }
    let status: serde_json::Value = serde_json::from_slice(&status)
        .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))?;
    let shared_read_modified = if write_excluded {
        None
    } else {
        // The terminal marker is written after all producer writes. Refuse a
        // conflicting sidecar rather than reading a live or unrelated length.
        if status["bytes"].as_u64() != Some(metadata.len()) {
            return Err(Error::Io("command log length disagrees with its terminal capture status".into()));
        }
        Some(metadata.modified().map_err(Error::inspect_failed)?)
    };
    // This checksum is a producer claim, not verification of selected bytes.
    // Without a well-formed identity or with a recorded gap, completeness
    // cannot be established even when the requested bytes are available.
    let claimed_sha256 = status["sha256"].as_str().filter(|sha256| {
        status["bytes"].as_u64() == Some(metadata.len())
            && sha256.len() == 64
            && sha256.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    });
    let producer = &status["producer"];
    let origin = producer["call_id"].as_str().filter(|call| {
        !call.is_empty() && claimed_sha256.is_some()
            && producer["thread_id"] == thread_id && producer["artifact_id"] == artifact_id
    }).map(str::to_owned);
    let capture_complete = status["complete"] == true
        && claimed_sha256.is_some()
        && status["ceiling"].is_null();
    let pipe = stream.map(|stream| {
        if claimed_sha256.is_none() { return Err(Error::Corrupt(PIPE_CAPTURE_MISMATCH.into())); }
        crate::command_log::PipeView::open(path, &status, stream, cancellation)
    }).transpose()?;
    let retained_bytes = pipe.as_ref().map_or(metadata.len(), crate::command_log::PipeView::bytes);
    let ceiling = status["ceiling"].as_object().map(|gap| {
        let omitted = pipe.as_ref().map_or_else(
            || gap.get("omitted_bytes").and_then(serde_json::Value::as_u64).unwrap_or(0),
            |pipe| pipe.omitted,
        );
        let exact = gap.get("other_loss") == Some(&serde_json::Value::Bool(false));
        CaptureCeiling {
            omitted,
            omitted_is_exact: exact,
            note: format!(
                "capture stopped at the per-command log ceiling; {}{omitted} later producer bytes were not captured",
                if exact { "" } else { "at least " },
            ),
            limit: gap.get("limit_bytes").and_then(serde_json::Value::as_u64)
                .filter(|&limit| limit == metadata.len()).map(|_| retained_bytes),
        }
    });
    Ok(Some((file, CaptureStatus {
        retained_bytes,
        mixed_bytes: metadata.len(),
        claimed_sha256: pipe.as_ref().map(|pipe| pipe.sha256.clone())
            .or_else(|| claimed_sha256.map(str::to_owned)),
        pipe,
        origin,
        complete: capture_complete,
        ceiling,
        shared_read_modified,
        live: false,
    })))
}
