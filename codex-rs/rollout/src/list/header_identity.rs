//! Owns which thread a rollout file belongs to according to its own records.

use std::io;
use std::path::Path;

use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::SessionMetaLine;

use crate::RolloutRecorder;
use super::super::compression;

/// Read the SessionMetaLine from the head of a rollout file for reuse by
/// callers that need the session metadata (e.g. to derive a cwd for config).
pub async fn read_session_meta_line(path: &Path) -> io::Result<SessionMetaLine> {
    let mut lines = compression::open_rollout_line_reader(path).await?;
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if value.get("type").and_then(serde_json::Value::as_str) == Some("session_meta") {
            return match RolloutLine::from_json_value(value) {
                Ok(RolloutLine {
                    item: RolloutItem::SessionMeta(meta),
                    ..
                }) => Ok(meta),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid canonical session metadata",
                )),
            };
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        format!("rollout at {} has no session metadata", path.display()),
    ))
}

// Damaged payloads remain recoverable through the canonical reader, but a
// filename alone (including an empty file) must never establish ownership.
pub async fn verified_rollout_thread_id(path: &Path) -> io::Result<ThreadId> {
    verified_rollout_identity(path).await.map(|(id, _)| id)
}

pub(super) async fn verified_rollout_identity(path: &Path) -> io::Result<(ThreadId, Option<SessionMetaLine>)> {
    match read_session_meta_line(path).await {
        Ok(meta) => Ok((meta.meta.id, Some(meta))),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData
            ) =>
        {
            let mut has_valid_item = false;
            let (id, integrity) = RolloutRecorder::inspect_records(path, false, |_| {
                has_valid_item = true;
            })
            .await?;
            if has_valid_item
                && integrity.parse_errors > 0
                && let Some(id) = id
            {
                Ok((id, None))
            } else if let Some(gap) = integrity.first_gap {
                Err(io::Error::new(error.kind(), format!("{error}; {gap}")))
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}
