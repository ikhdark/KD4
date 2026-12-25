//! Owns the location chosen for a new rollout file.

use std::io::Error as IoError;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use time::OffsetDateTime;
use time::format_description::FormatItem;
use time::macros::format_description;

use crate::config::RolloutConfigView;
use super::super::SESSIONS_SUBDIR;

pub(super) struct LogFileInfo {
    /// Full path to the rollout file.
    pub(super) path: PathBuf,

    /// Session ID (also embedded in filename).
    pub(super) conversation_id: ThreadId,

    /// Timestamp for the start of the session.
    pub(super) timestamp: OffsetDateTime,
}

pub(super) fn precompute_log_file_info(
    config: &impl RolloutConfigView,
    conversation_id: ThreadId,
) -> std::io::Result<LogFileInfo> {
    // Use the same UTC instant for the directory, filename, and SessionMeta.
    // A local wall clock can repeat (or move backwards) without leaving
    // enough information in a legacy filename to recover the true instant.
    let timestamp = OffsetDateTime::now_utc();
    let mut dir = config.codex_home().to_path_buf();
    dir.push(SESSIONS_SUBDIR);
    dir.push(timestamp.year().to_string());
    dir.push(format!("{:02}", u8::from(timestamp.month())));
    dir.push(format!("{:02}", timestamp.day()));

    // Custom format for YYYY-MM-DDThh-mm-ss. Use `-` instead of `:` for
    // compatibility with filesystems that do not allow colons in filenames.
    let format: &[FormatItem] =
        format_description!("[year]-[month]-[day]T[hour]-[minute]-[second]");
    let date_str = timestamp
        .format(format)
        .map_err(|e| IoError::other(format!("failed to format timestamp: {e}")))?;

    let filename = format!("rollout-{date_str}-{conversation_id}.jsonl");

    let path = dir.join(filename);

    Ok(LogFileInfo {
        path,
        conversation_id,
        timestamp,
    })
}
