//! Owns filling discovery facts missing from the index row on resume.

use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::RolloutRecorder;
use tracing::warn;

use crate::ThreadStoreError;
use crate::error::thread_store_io_error;
use super::super::LocalThreadStore;

const IDENTITY_MISMATCH: &str = "resume metadata identity mismatch";

/// Canonical history is the restart receipt for deferred index facts. Repair
/// only missing discovery facts on resume; never overwrite current settings,
/// assignments or an explicitly cleared/custom title with an old observation.
pub(super) async fn repair_resume_discovery_metadata(
    store: &LocalThreadStore,
    id: ThreadId,
    path: &std::path::Path,
    writer_history: Option<&[RolloutItem]>,
) {
    let Some(db) = store.state_db.as_deref() else {
        return;
    };
    let result = async {
        let current = db
            .get_thread(id)
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: error.to_string(),
            })?;
        let Some(current) = current else {
            // A full row rebuild needs file-version reconciliation and rollout
            // timestamps. It also retains the archived state on resume.
            let archived =
                super::super::rollout_path::rollout_path_is_archived(store.config.codex_home.as_path(), path);
            if !codex_rollout::state_integration::reconcile_rollout(db, path, Some(archived)).await {
                return Err(thread_store_io_error(std::io::Error::other(
                    "resume metadata reconciliation remains deferred",
                )));
            }
            return Ok::<_, ThreadStoreError>(());
        };
        if current.first_user_message.is_some()
            && current
                .preview
                .as_ref()
                .is_some_and(|text| !text.is_empty())
        {
            return Ok(());
        }
        // Only the writer opener's verified, lease-held observation can
        // stand in for the canonical read, never the caller's cached history.
        let loaded;
        let history = if let Some(history) = writer_history {
            history
        } else {
            let (items, actual, _) = RolloutRecorder::load_rollout_items(path)
                .await
                .map_err(thread_store_io_error)?;
            if actual != Some(id) {
                return Err(thread_store_io_error(std::io::Error::other(
                    IDENTITY_MISMATCH,
                )));
            }
            loaded = items;
            &loaded
        };
        let Some(builder) = codex_rollout::builder_from_items(history, path) else {
            return Ok(());
        };
        if builder.id != id {
            return Err(thread_store_io_error(std::io::Error::other(
                IDENTITY_MISMATCH,
            )));
        }
        let mut facts = builder.build();
        codex_state::apply_rollout_items(&mut facts, history);
        db.patch_existing_thread_metadata(id, |row| {
            if row.first_user_message.is_none() {
                row.first_user_message = facts.first_user_message;
            }
            if row
                .preview
                .as_ref()
                .is_none_or(std::string::String::is_empty)
            {
                row.preview = facts.preview;
            }
        })
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        warn!(target: super::LOG_TARGET, %id, %error, "resume discovery repair deferred");
    }
}
