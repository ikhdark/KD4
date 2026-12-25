//! The append transaction on an open file, its rollback and its data sync frontier.

mod namespace_sync;
pub(super) mod opening;

use std::io::Error as IoError;
use std::io::SeekFrom;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::io::AsyncReadExt;
use tokio::io::AsyncSeekExt;
use tokio::io::AsyncWriteExt;

use crate::compression;

use super::CapturedRolloutItem;
pub(super) use namespace_sync::sync_rollout_namespace;
pub(super) use opening::ensure_rollout_is_newline_terminated;
pub(super) use opening::open_log_file;
pub(super) use opening::open_log_file_with_options;
pub(super) use opening::open_rollout_for_append;
pub(super) use opening::open_rollout_for_append_with_replay;
pub(super) use opening::open_rollout_for_append_with_replay_inner;

#[derive(Debug, Eq, PartialEq)]
enum FailedAppendRecovery {
    Committed,
    RolledBack,
}

impl JsonlWriter {
    pub(super) async fn write_rollout_items_locked(
        &mut self,
        rollout_items: &[&CapturedRolloutItem],
        _write_lock: &compression::RolloutWriteLock,
        append_start: u64,
    ) -> std::io::Result<u64> {
        if rollout_items.is_empty() {
            return Ok(append_start);
        }
        let revision = if !codex_protocol::timing::observations::runtime_async_enabled() {
            None
        } else if append_start == 0 {
            Some(Default::default())
        } else {
            self.index_checkpoint.take()
                .filter(|(end, _)| *end == append_start)
                .map(|(_, revision)| revision)
        };
        let (bytes, revision) = self.encode_with_revision(rollout_items, revision).await?;
        let end = self.write_transaction(&bytes, append_start).await?;
        self.index_checkpoint = revision.map(|revision| (end, revision));
        Ok(end)
    }

    pub(super) async fn write_transaction(&mut self, bytes: &[u8], append_start: u64) -> std::io::Result<u64> {
        // Every append attempt voids the sync frontier, including one that
        // fails, is cancelled, or is only established by recovery.
        self.settled_end = None;
        self.synced_end = None;
        self.index_checkpoint = None;
        let committed_end = append_start.checked_add(bytes.len() as u64)
            .ok_or_else(|| IoError::other("rollout append offset overflow"))?;
        let write_result = self.write_line_bytes(bytes).await;
        let Err(append_error) = write_result else {
            self.settled_end = Some(committed_end);
            return Ok(committed_end);
        };

        match self.recover_failed_append(append_start, bytes).await {
            Ok(FailedAppendRecovery::Committed) => Ok(committed_end),
            Ok(FailedAppendRecovery::RolledBack) => Err(append_error),
            Err(recovery_error) => Err(IoError::other(RolloutAppendRecoveryError {
                path: self.path.clone(),
                append_error,
                recovery_error,
            })),
        }
    }

    /// Durable barrier for this data handle. `sync_data` is skipped only when
    /// the file is exactly as long as the settled end the last successful sync
    /// covered and nothing was appended through this handle since. Any other
    /// owner's append changes the length, and no rollback reaches below a
    /// settled end, so equal length means the synced bytes are the whole file.
    /// A new handle starts without a frontier.
    /// Returns the observed pre-sync length and whether a prior sync covered it.
    pub(super) async fn sync_data_unless_covered(&mut self) -> std::io::Result<(Option<u64>, bool)> {
        // An unreadable length proves nothing; sync as before.
        let len = self.file.metadata().await.ok().map(|metadata| metadata.len());
        if len.is_some() && self.synced_end == len {
            return Ok((len, true));
        }
        // A failed or cancelled sync must leave no frontier behind.
        self.synced_end = None;
        self.file.sync_data().await?;
        // Only a file that ended exactly at the settled end earns a frontier.
        // A shorter file was cut by something outside the append protocol. A
        // longer one holds another owner's bytes; if that append is rolled
        // back to this end, the next barrier must still sync the truncation.
        self.synced_end = self
            .settled_end
            .filter(|settled_end| len == Some(*settled_end));
        Ok((len, false))
    }

    async fn write_line_bytes(&mut self, line: &[u8]) -> std::io::Result<()> {

        self.file.write_all(line).await?;
        self.file.flush().await
    }

    async fn recover_failed_append(
        &self,
        append_start: u64,
        expected_line: &[u8],
    ) -> std::io::Result<FailedAppendRecovery> {
        let mut file = tokio::fs::File::open(&self.path).await?;
        let file_len = file.metadata().await?.len();
        if file_len == append_start {
            return Ok(FailedAppendRecovery::RolledBack);
        }
        if file_len < append_start {
            return Err(IoError::other(format!(
                "rollout shrank from byte {append_start} to {file_len} during append"
            )));
        }

        let expected_len = u64::try_from(expected_line.len())
            .map_err(|_| IoError::other("rollout line length exceeds u64"))?;
        let observed_len = usize::try_from((file_len - append_start).min(expected_len))
            .map_err(|_| IoError::other("rollout append length exceeds usize"))?;
        file.seek(SeekFrom::Start(append_start)).await?;
        let mut observed = vec![0; observed_len];
        file.read_exact(&mut observed).await?;

        if observed == expected_line[..observed_len] {
            if observed_len == expected_line.len() {
                return Ok(FailedAppendRecovery::Committed);
            }

            let rollback_file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&self.path)
                .await?;
            rollback_file.set_len(append_start).await?;
            return Ok(FailedAppendRecovery::RolledBack);
        }

        Err(IoError::other(format!(
            "rollout contains unexpected bytes after failed append at byte {append_start}"
        )))
    }
}

pub(super) struct JsonlWriter {
    pub(super) path: PathBuf,
    pub(super) file: tokio::fs::File,
    /// End of this handle's last successful append. It was established under
    /// the rollout write lock, so no other append was in flight and no rollback
    /// can cut below it. Every append attempt clears it first.
    pub(super) settled_end: Option<u64>,
    /// `settled_end` as covered by the last successful `sync_data` on this
    /// handle, with no append attempted through it since.
    pub(super) synced_end: Option<u64>,
    /// Normalized index stream observed under the append protocol, paired
    /// with its physical frontier. Never a proof of payload or SQLite state.
    pub(super) index_checkpoint: Option<(u64, crate::diagnostic_revision::Revision)>,
    pub(super) _payload_sync_owner: Arc<crate::payload_artifact::PayloadSyncOwner>,
    pub(super) _append_lock: Arc<compression::RolloutAppendLock>,
    pub(super) _payload_retention: Arc<std::fs::File>,
}

#[derive(Debug)]
pub(super) struct RolloutAppendRecoveryError {
    path: PathBuf,
    append_error: IoError,
    recovery_error: IoError,
}

impl std::fmt::Display for RolloutAppendRecoveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "append to {} failed ({}) and its on-disk state could not be recovered ({}); retry is \
             unsafe",
            self.path.display(),
            self.append_error,
            self.recovery_error
        )
    }
}

impl std::error::Error for RolloutAppendRecoveryError {}

pub(super) fn is_unrecoverable_rollout_append_error(err: &IoError) -> bool {
    err.get_ref()
        .and_then(|source| source.downcast_ref::<RolloutAppendRecoveryError>())
        .is_some()
}
