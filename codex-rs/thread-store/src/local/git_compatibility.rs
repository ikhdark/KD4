pub(super) mod rollout_location;

use std::path::Path;
use std::path::PathBuf;

use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::RolloutLine;
use codex_protocol::protocol::SessionMetaLine;
use codex_rollout::DurableRolloutAppendOutcome;
use codex_rollout::RolloutAppendCheckpoint;
use codex_rollout::StateDbHandle;
use codex_rollout::append_checkpointed_session_meta;
use codex_rollout::replay_checkpointed_session_meta;
use codex_state::ExplicitThreadGitFields;
use codex_state::THREAD_GIT_COMPATIBILITY_RECORD_VERSION;
use codex_state::ThreadGitCompatibilityIntent;
use codex_state::ThreadGitCompatibilityPrepare;
use tracing::warn;

use super::LocalThreadStore;
use crate::local::git_compatibility::rollout_location::resolve_git_compatibility_rollout_path;
use crate::ThreadMetadataPatch;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::types::ThreadGitInfoOrigin;

pub(super) struct GitCompatibilityPreflight {
    pub(super) session_meta: SessionMetaLine,
    pub(super) rollout_path: PathBuf,
}

pub(super) fn git_preflight_error(error: std::io::Error) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("failed to set thread git metadata: {error}"),
    }
}

pub(super) fn explicit_git_fields(patch: &ThreadMetadataPatch) -> Option<ExplicitThreadGitFields> {
    let git = patch.git_info.as_ref()?;
    let origins = patch.git_info_origin;
    let fields = ExplicitThreadGitFields {
        sha: git.sha.is_some() && origins.sha == ThreadGitInfoOrigin::Explicit,
        branch: git.branch.is_some() && origins.branch == ThreadGitInfoOrigin::Explicit,
        origin_url: git.origin_url.is_some() && origins.origin_url == ThreadGitInfoOrigin::Explicit,
    };
    let empty_git_request = git.sha.is_none() && git.branch.is_none() && git.origin_url.is_none();
    (fields.sha || fields.branch || fields.origin_url || empty_git_request).then_some(fields)
}

pub(super) fn apply_git_field(
    current: &mut Option<String>,
    value: Option<Option<String>>,
    origin: ThreadGitInfoOrigin,
) {
    // Decide against the transaction's row, never a previously read snapshot.
    // State's explicit-clear mask separately fences historical/live refill.
    if let Some(value) = value
        && (origin != ThreadGitInfoOrigin::HistoricalFill || current.is_none())
    {
        *current = value;
    }
}

const GIT_COMPATIBILITY_IDLE_BATCH: usize = 32;
const GIT_COMPATIBILITY_THREAD_BATCH: usize = 8;

pub(super) async fn recover_idle_git_compatibility(
    store: &LocalThreadStore,
    state_db: &StateDbHandle,
) {
    let threads = match state_db
        .list_pending_thread_git_compatibility_threads(GIT_COMPATIBILITY_IDLE_BATCH)
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            warn!(
                target: "codex_thread_store::local::update_thread_metadata",
                %error, "could not inspect pending Git compatibility at startup"
            );
            return;
        }
    };
    for thread_id in threads {
        // No live recorder is paused or borrowed by opportunistic startup work.
        // The exact idle writer lease is held until publication/ack settles.
        let Ok(_lease) = store.acquire_writer_lease(thread_id, false).await else {
            continue;
        };
        if let Err(error) = drain_git_compatibility(store, state_db, thread_id, None, None).await {
            warn!(
                target: "codex_thread_store::local::update_thread_metadata",
                %thread_id, ?error, "startup left Git compatibility pending"
            );
        }
    }
}

/// Under the caller's exact idle/live writer lease and, for an existing live
/// recorder, its local publication order. Never reenter LocalThreadStore::state_db.
pub(super) async fn recover_git_compatibility_before_write(
    store: &LocalThreadStore,
    state_db: &StateDbHandle,
    thread_id: ThreadId,
    rollout_path: &Path,
) -> ThreadStoreResult<()> {
    drain_git_compatibility(store, state_db, thread_id, Some(rollout_path), None)
        .await
        .map_err(|failure| ThreadStoreError::Conflict {
            message: format!(
                "thread {thread_id} cannot append while Git compatibility is pending: {}",
                failure.error
            ),
        })?;
    store.mark_git_compatibility_check(thread_id, false).await;
    Ok(())
}

#[derive(Debug)]
pub(super) struct GitCompatibilityDrainFailure {
    pub(super) sequence: Option<i64>,
    pub(super) unknown: bool,
    pub(super) confirmed: bool,
    error: std::io::Error,
}

pub(super) async fn drain_git_compatibility(
    store: &LocalThreadStore,
    state_db: &StateDbHandle,
    thread_id: ThreadId,
    live_path: Option<&Path>,
    through_sequence: Option<i64>,
) -> Result<(), GitCompatibilityDrainFailure> {
    for index in 0..=GIT_COMPATIBILITY_THREAD_BATCH {
        let intent = state_db
            .next_thread_git_compatibility_intent(thread_id)
            .await
            .map_err(|err| GitCompatibilityDrainFailure {
                sequence: None,
                unknown: false,
                confirmed: false,
                error: std::io::Error::other(err),
            })?;
        let Some(intent) = intent else {
            return if through_sequence.is_none() {
                Ok(())
            } else {
                Err(GitCompatibilityDrainFailure {
                    sequence: through_sequence,
                    unknown: true,
                    confirmed: false,
                    error: std::io::Error::other("submitted Git intent disappeared before settlement"),
                })
            };
        };
        let sequence = intent.sequence;
        if index == GIT_COMPATIBILITY_THREAD_BATCH
            || through_sequence.is_some_and(|target| sequence > target)
        {
            return Err(GitCompatibilityDrainFailure {
                sequence: None,
                unknown: false,
                confirmed: false,
                error: std::io::Error::other("Git compatibility drain did not reach the requested boundary"),
            });
        }
        let checkpointed = intent.publication_checkpoint.is_some();
        let fail = |error, unknown, confirmed| GitCompatibilityDrainFailure {
            sequence: Some(sequence),
            unknown,
            confirmed,
            error,
        };
        // Record and checkpoint validation depend only on the intent bytes.
        let (session_meta, checkpoint) = validate_git_compatibility_record(&intent)
            .map_err(|error| fail(error, checkpointed, false))?;
        // One owner fences archive and staged deletion from target selection
        // through exact publication and acknowledgement. No SQLite patch
        // transaction is held while waiting for the physical append owner.
        let moves = if live_path.is_none() && through_sequence.is_none() {
            // Idle startup recovery must not preempt the retention pass it
            // starts alongside. Explicit updates and writes take precedence.
            codex_rollout::try_lock_rollout_moves(&store.config.codex_home)
                .await
                .and_then(|owner| owner.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::WouldBlock)))
        } else {
            codex_rollout::lock_rollout_moves(&store.config.codex_home).await
        };
        let _moves = moves.map_err(|error| fail(error, checkpointed, false))?;
        match publish_git_compatibility(
            store, state_db, intent, session_meta, checkpoint, live_path,
        )
        .await
        .map_err(|error| fail(error, checkpointed, false))?
        {
            DurableRolloutAppendOutcome::Appended | DurableRolloutAppendOutcome::AlreadyPresent => {
                match state_db.acknowledge_thread_git_compatibility_intent(thread_id, sequence).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(fail(std::io::Error::other("Git intent is not the prepared head"), false, true));
                    }
                    Err(error) => return Err(fail(std::io::Error::other(error), false, true)),
                }
            }
            DurableRolloutAppendOutcome::Retryable(error) | DurableRolloutAppendOutcome::Rejected(error) => {
                return Err(fail(error, false, false));
            }
            DurableRolloutAppendOutcome::Unknown(error) => return Err(fail(error, true, false)),
        }
        if through_sequence == Some(sequence) {
            return Ok(());
        }
    }
    unreachable!("bounded drain returns on its final iteration")
}

fn validate_git_compatibility_record(
    intent: &ThreadGitCompatibilityIntent,
) -> std::io::Result<(SessionMetaLine, Option<RolloutAppendCheckpoint>)> {
    use std::io::Error;

    if intent.record_version != THREAD_GIT_COMPATIBILITY_RECORD_VERSION {
        return Err(Error::other("unsupported Git compatibility record version"));
    }
    let line: RolloutLine = serde_json::from_slice(&intent.record)?;
    let RolloutItem::SessionMeta(session_meta) = line.item else {
        return Err(Error::other("Git compatibility record is not SessionMeta"));
    };
    if session_meta.meta.id != intent.thread_id || session_meta.meta.session_id != intent.session_id {
        return Err(Error::other("Git compatibility record has unexpected rollout provenance"));
    }

    let checkpoint = intent
        .publication_checkpoint
        .as_deref()
        .map(serde_json::from_slice)
        .transpose()?;
    Ok((session_meta, checkpoint))
}

async fn publish_git_compatibility(
    store: &LocalThreadStore,
    state_db: &StateDbHandle,
    intent: ThreadGitCompatibilityIntent,
    session_meta: SessionMetaLine,
    checkpoint: Option<RolloutAppendCheckpoint>,
    live_path: Option<&Path>,
) -> std::io::Result<DurableRolloutAppendOutcome> {
    use std::io::Error;

    let metadata = state_db
        .get_thread(intent.thread_id)
        .await
        .map_err(Error::other)?
        .ok_or_else(|| Error::other("Git compatibility thread no longer exists"))?;
    if metadata.session_id.is_some_and(|id| id != intent.session_id) {
        return Err(Error::other("Git compatibility thread has changed identity"));
    }
    let path = resolve_git_compatibility_rollout_path(
        &store.config.codex_home,
        &intent.rollout_path,
        &metadata.rollout_path,
        live_path,
    )
    .await?;
    if let Some(checkpoint) = checkpoint {
        return Ok(replay_checkpointed_session_meta(&path, session_meta, checkpoint).await);
    }

    let state_db = state_db.clone();
    let thread_id = intent.thread_id;
    let sequence = intent.sequence;
    Ok(append_checkpointed_session_meta(&path, session_meta, move |checkpoint| async move {
        let bytes = serde_json::to_vec(&checkpoint)?;
        match state_db
            .prepare_thread_git_compatibility_intent(thread_id, sequence, &bytes)
            .await
            .map_err(Error::other)?
        {
            ThreadGitCompatibilityPrepare::Prepared | ThreadGitCompatibilityPrepare::AlreadyPrepared => {
                Ok(())
            }
            ThreadGitCompatibilityPrepare::Conflict | ThreadGitCompatibilityPrepare::NotPendingHead => {
                Err(Error::other("Git intent is not the current exact append owner"))
            }
        }
    }).await)
}
