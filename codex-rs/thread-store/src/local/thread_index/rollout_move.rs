//! Owns recording a rollout move in the index around the filesystem rename.

use std::path::Path;

use chrono::Utc;
use codex_protocol::ThreadId;
use codex_rollout::StateDbHandle;

use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(in crate::local) enum MoveDirection {
    Archive,
    Unarchive,
}

/// The caller holds the thread writer lease from before begin through settlement.
/// A failed move or settlement leaves the witness for lease-protected recovery.
#[must_use]
pub(in crate::local) struct IndexedRolloutMove {
    index: Option<StateDbHandle>,
    thread_id: ThreadId,
    direction: MoveDirection,
}

impl IndexedRolloutMove {
    pub(in crate::local) async fn begin(
        index: Option<StateDbHandle>,
        thread_id: ThreadId,
        source: &Path,
        destination_dir: &Path,
        direction: MoveDirection,
    ) -> ThreadStoreResult<Self> {
        if let Some(ctx) = &index {
            let logical_source = codex_rollout::plain_rollout_path(source);
            let file_name = logical_source.file_name().ok_or_else(|| ThreadStoreError::Internal {
                message: "rollout move source has no name".to_string(),
            })?;
            ctx.begin_indexed_rollout_move(
                thread_id,
                &logical_source,
                &destination_dir.join(file_name),
                matches!(direction, MoveDirection::Archive),
            )
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("cannot record rollout move in the thread index: {error}"),
            })?;
        }
        Ok(Self {
            index,
            thread_id,
            direction,
        })
    }

    pub(in crate::local) async fn settle(self, path: &Path) -> ThreadStoreResult<()> {
        let Some(ctx) = self.index else {
            return Ok(());
        };
        let thread_id = self.thread_id;
        let settlement = async {
            match self.direction {
                MoveDirection::Archive => ctx.mark_archived(thread_id, path, Utc::now()).await?,
                MoveDirection::Unarchive => ctx.mark_unarchived(thread_id, path).await?,
            }
            ctx.finish_indexed_rollout_move(thread_id).await
        }
        .await;
        settlement.map_err(|err| ThreadStoreError::Internal {
            message: format!(
                "thread {thread_id} moved on disk, but SQLite index settlement failed; \
                 reconciliation is required: {err}"
            ),
        })
    }
}
