//! Owns opening the durable record of the thread a session starts on.

use std::sync::Arc;

use codex_protocol::SessionId;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::RolloutItem;
use codex_thread_store::CreateThreadParams;
use codex_thread_store::LiveThread;
use codex_thread_store::LiveThreadInitGuard;
use codex_thread_store::LocalThreadStore;
use codex_thread_store::ResumeThreadParams;
use codex_thread_store::ThreadPersistenceMetadata;

use super::thread_identity::ThreadLineage;
use crate::config::Config;
use crate::session::session::SessionConfiguration;
use crate::state::AutoCompactWindowIds;

/// Creates or resumes the live thread. A resume also returns the history its writer opened.
#[allow(clippy::too_many_arguments)]
pub(super) async fn open_live_thread(
    initial_history: &InitialHistory,
    thread_store: &Arc<LocalThreadStore>,
    config: &Config,
    session_configuration: &SessionConfiguration,
    session_id: SessionId,
    lineage: &ThreadLineage,
    initial_auto_compact_window_ids: &AutoCompactWindowIds,
) -> anyhow::Result<(LiveThreadInitGuard, Option<Arc<Vec<RolloutItem>>>)> {
    let ThreadLineage {
        thread_id,
        forked_from_id,
        parent_thread_id,
        ..
    } = *lineage;
    let (live_thread, resume_snapshot) = match initial_history {
        InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => {
            let params = CreateThreadParams {
                session_id,
                thread_id,
                forked_from_id,
                parent_thread_id,
                source: session_configuration.session_source.clone(),
                thread_source: session_configuration.thread_source.clone(),
                originator: session_configuration.originator.clone(),
                dynamic_tools: session_configuration.dynamic_tools.clone(),
                initial_window_id: initial_auto_compact_window_ids
                    .window_id
                    .to_string(),
                metadata: ThreadPersistenceMetadata {
                    cwd: Some(config.cwd.to_path_buf()),
                },
            };
            (LiveThread::create(Arc::clone(thread_store), params).await?, None)
        }
        InitialHistory::Resumed(resumed_history) => {
            let params = ResumeThreadParams {
                thread_id: resumed_history.conversation_id,
                rollout_path: resumed_history.rollout_path.clone(),
                history: Some(resumed_history.history.clone()),
                metadata: ThreadPersistenceMetadata {
                    cwd: Some(config.cwd.to_path_buf()),
                },
            };
            let (thread, history) = LiveThread::resume_with_history(
                Arc::clone(thread_store),
                params,
            )
            .await?;
            (thread, Some(history))
        }
    };
    // The other joined branches may still be pending when this one
    // completes. Keep persistence guarded while join! owns its result.
    let guarded = LiveThreadInitGuard::new(live_thread);
    Ok((guarded, resume_snapshot))
}

/// Settings, ancestry and response pages come from a history that is no longer the newest one.
/// Whoever prepared them has to read it again.
#[derive(Debug)]
pub(in crate::session) struct ResumedHistoryChanged;

impl std::fmt::Display for ResumedHistoryChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(crate::thread_manager::RESUMED_HISTORY_CHANGED)
    }
}

impl std::error::Error for ResumedHistoryChanged {}

/// Replaces the prepared history with the one the writer opened, if they agree.
pub(super) async fn adopt_opened_history(
    initial_history: &mut InitialHistory,
    resume_snapshot: Option<Arc<Vec<RolloutItem>>>,
) -> anyhow::Result<()> {
    if let (InitialHistory::Resumed(resumed), Some(history)) =
        (initial_history, resume_snapshot)
    {
        // Settings, ancestry and response pages were derived before writer
        // admission. Compare the actual open prefix, not just its first header.
        let prepared = Arc::clone(&resumed.history);
        let history = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            anyhow::ensure!(prepared.len() == history.len(), ResumedHistoryChanged);
            let (mut before_record, mut opened_record) = (Vec::new(), Vec::new());
            for (before, opened) in prepared.iter().zip(history.iter()) {
                // Equal records have equal values. Unequal ones may only order a map
                // differently, so those are compared as values.
                before_record.clear();
                opened_record.clear();
                serde_json::to_writer(&mut before_record, before)?;
                serde_json::to_writer(&mut opened_record, opened)?;
                if before_record == opened_record {
                    continue;
                }
                // Loader-generated gap notices have a fresh ID on every read.
                // Their contents, including payload integrity, still have to match.
                if let (
                    RolloutItem::ResponseItem(left @ ResponseItem::Message { content: a, .. }),
                    RolloutItem::ResponseItem(right @ ResponseItem::Message { content: b, .. }),
                ) = (before, opened)
                    && codex_rollout::is_rollout_reconstruction_notice(left)
                    && codex_rollout::is_rollout_reconstruction_notice(right)
                {
                    anyhow::ensure!(serde_json::to_value(a)? == serde_json::to_value(b)?, ResumedHistoryChanged);
                } else {
                    anyhow::ensure!(serde_json::to_value(before)? == serde_json::to_value(opened)?, ResumedHistoryChanged);
                }
            }
            Ok(history)
        }).await??;
        resumed.history = history;
    }
    Ok(())
}
