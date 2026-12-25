//! Owns the terminal status a finished command capture recorded beside its log.

use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;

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
    pub(super) claimed_sha256: Option<String>,
    /// Producer call that wrote the log; diagnostic attribution only.
    pub(super) origin: Option<String>,
    pub(super) complete: bool,
    pub(super) ceiling: Option<CaptureCeiling>,
}

#[cfg(windows)]
fn pin_finished_command_log(path: &Path) -> Result<File, crate::ReadToolOutputError> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
    OpenOptions::new().read(true).share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE).open(path)
        .map_err(|error| {
            if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) {
                crate::ReadToolOutputError::StillWriting
            } else {
                crate::ReadToolOutputError::Io(error.to_string())
            }
        })
}

#[cfg(not(windows))]
fn pin_finished_command_log(path: &Path) -> Result<File, crate::ReadToolOutputError> {
    let (file, _) = crate::open_regular_artifact(path)?;
    file.try_lock_shared().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => crate::ReadToolOutputError::StillWriting,
        std::fs::TryLockError::Error(error) => crate::ReadToolOutputError::Io(error.to_string()),
    })?;
    Ok(file)
}

/// Return None when there is no command log at `path`.
pub(super) fn read_capture_status(
    path: &Path, thread_id: &str, artifact_id: &str,
) -> Result<Option<CaptureStatus>, crate::ReadToolOutputError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(crate::ReadToolOutputError::Io(error.to_string())),
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(crate::ReadToolOutputError::Io("command log is not a regular file".into()));
    }
    let status_path = path.with_extension("status");
    let (status_file, _) = match crate::open_regular_artifact(&status_path) {
        Ok(status) => status,
        Err(crate::ReadToolOutputError::Expired) => {
            let _pin = pin_finished_command_log(path)?;
            // The writer may have completed between the first read and
            // the pin. Do not pronounce status missing without a reread.
            crate::open_regular_artifact(&status_path).map_err(|error| {
                if matches!(error, crate::ReadToolOutputError::Expired) {
                    crate::ReadToolOutputError::Io(
                        "command log is present but terminal capture status is unavailable"
                            .into(),
                    )
                } else { error }
            })?
        }
        Err(error) => return Err(error),
    };
    let mut status = Vec::new();
    let limit = crate::capture::COMMAND_STATUS_LIMIT;
    status_file.take(limit as u64 + 1).read_to_end(&mut status)
        .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))?;
    if status.len() > limit {
        return Err(crate::ReadToolOutputError::Io("command status exceeds its byte limit".into()));
    }
    let status: serde_json::Value = serde_json::from_slice(&status)
        .map_err(|error| crate::ReadToolOutputError::Io(error.to_string()))?;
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
    let ceiling = status["ceiling"].as_object().map(|gap| {
        let omitted = gap.get("omitted_bytes").and_then(serde_json::Value::as_u64).unwrap_or(0);
        let exact = gap.get("other_loss") == Some(&serde_json::Value::Bool(false));
        CaptureCeiling {
            omitted,
            omitted_is_exact: exact,
            note: format!(
                "capture stopped at the per-command log ceiling; {}{omitted} later producer bytes were not captured",
                if exact { "" } else { "at least " },
            ),
            limit: gap.get("limit_bytes").and_then(serde_json::Value::as_u64),
        }
    });
    Ok(Some(CaptureStatus {
        retained_bytes: metadata.len(),
        claimed_sha256: claimed_sha256.map(str::to_owned),
        origin,
        complete: capture_complete,
        ceiling,
    }))
}
