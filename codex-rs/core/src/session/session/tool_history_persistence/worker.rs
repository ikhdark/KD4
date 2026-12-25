//! Drain the bounded queue in journal order and checkpoint its private mirror.

use super::*;
use crate::session::tool_history_evidence::HISTORY_METADATA;

const TOOL_HISTORY_JOURNAL_COMPACTION_RECORDS: u64 = 128;
const TOOL_HISTORY_JOURNAL_COMPACTION_BYTES: u64 = 1024 * 1024;
// Optional compaction may yield to already-queued commands only until the
// journal reaches this multiple of either threshold.
const TOOL_HISTORY_JOURNAL_DEFERRAL_FACTOR: u64 = 4;

impl ToolHistoryPersistenceQueue {
    pub(in crate::session::session) fn new_with_owner(
        io_gate: Arc<Semaphore>,
        codex_home: PathBuf,
        thread_id: ThreadId,
        initial_state: crate::tool_history::ToolHistoryState,
        owner: Option<Arc<SessionStorageOwnership>>,
        read_only: bool,
    ) -> Self {
        let state = Arc::new(tokio::sync::Mutex::new(
            ToolHistoryPersistenceState::default(),
        ));
        let worker_state = Arc::clone(&state);
        let mirror = Arc::new(tokio::sync::Mutex::new(initial_state));
        let worker_mirror = Arc::clone(&mirror);
        let thread_id = thread_id.to_string();
        // Replay deduplicates sequence numbers per writer, so queue restarts must
        // not reuse an identity even when the clock repeats or moves backwards.
        let mut writer_id = uuid::Uuid::new_v4().to_string();
        // This channel only wakes the worker; state.pending owns every command.
        // Multiple enqueues can share a wakeup because the worker drains the batch.
        let (wake_tx, mut wake_rx) = mpsc::channel(/*buffer*/ 1);
        let (progress_tx, progress) = watch::channel(ToolHistoryPersistenceProgress::default());
        let queue_progress_tx = progress_tx.clone();
        let shutdown = tokio_util::sync::CancellationToken::new();
        let worker_shutdown = shutdown.clone();
        let stopped = tokio_util::sync::CancellationToken::new();
        let worker_stopped = stopped.clone();
        let task = tokio::spawn(async move {
            // Declared before the owner so completion is signalled only after
            // the worker has released its storage lease, including on unwind.
            let _stopped = worker_stopped.drop_guard();
            // Includes an in-flight blocking checkpoint after Session/caller
            // cancellation. A successor must not load a stale private mirror.
            let _owner = owner;
            let mut journal_records = 0_u64;
            let mut journal_bytes = 0_u64;
            let mut journal_sequence = 0_u64;
            let journal_writer = Arc::new(std::sync::Mutex::new(
                crate::tool_history::ToolHistoryJournalWriter::default(),
            ));
            let mut checkpoint_required = false;
            // The durable ledger already equals the mirror and no journal
            // append awaits sync. Starts false: the loaded journal may be unsynced.
            let mut mirror_checkpointed = false;
            let mut cleanup_required = false;
            let mut rollout_barrier: Option<LiveThread> = None;
            let mut progress = ToolHistoryPersistenceProgress::default();
            loop {
                tokio::select! {
                    biased;
                    _ = worker_shutdown.cancelled() => return,
                    wake = wake_rx.recv() => if wake.is_none() { return; },
                }
                loop {
                    let requests = {
                        let mut state = worker_state.lock().await;
                        std::mem::take(&mut state.pending)
                    };
                    let Some(completed) = requests.last().map(|request| request.sequence) else {
                        break;
                    };
                    let request_count = requests.len();
                    let request_bytes = requests.iter().fold(0_usize, |bytes, request| {
                        bytes.saturating_add(request.retained_bytes)
                    });
                    let permit = tokio::select! {
                        biased;
                        _ = worker_shutdown.cancelled() => {
                            progress.failure = Some((completed, ToolHistoryPersistenceError::WorkerClosed));
                            progress_tx.send_replace(progress);
                            return;
                        }
                        permit = Arc::clone(&io_gate).acquire_owned() => match permit {
                            Ok(permit) => permit,
                            Err(_) => {
                                progress.failure = Some((completed, ToolHistoryPersistenceError::WorkerClosed));
                                progress_tx.send_replace(progress);
                                return;
                            }
                        },
                    };
                    let mut mutations = Vec::new();
                    let mut description = HISTORY_METADATA;
                    {
                        let mut mirror = worker_mirror.lock().await;
                        for request in requests {
                            description = request.description;
                            match request.command {
                                ToolHistoryPersistenceCommand::Mutation(mutation) => {
                                    let changed = mutation.apply(&mut mirror);
                                    use crate::tool_history::ToolHistoryMutation;
                                    // The persistence mirror has seen every earlier
                                    // queued mutation, including any awaiting a retry.
                                    // A duplicate registration cannot make it dirty.
                                    if changed || !matches!(
                                        *mutation,
                                        ToolHistoryMutation::RegisterCandidate { .. }
                                            | ToolHistoryMutation::RegisterWorkspaceEvidence { .. }
                                            | ToolHistoryMutation::RegisterNonWorkspaceCodeModeCall { .. }
                                    ) {
                                        mutations.push(*mutation);
                                        mirror_checkpointed = false;
                                    }
                                }
                                ToolHistoryPersistenceCommand::Checkpoint => {
                                    // Every turn terminal checkpoints; rewriting and
                                    // syncing an unchanged ledger would add nothing.
                                    checkpoint_required |= !mirror_checkpointed;
                                }
                                ToolHistoryPersistenceCommand::ReplaceSnapshot {
                                    snapshot,
                                    rollout_barrier: replacement_barrier,
                                } => {
                                    *mirror = *snapshot;
                                    // The latest live-thread barrier covers every accepted
                                    // ordered prefix, including superseded replacements.
                                    rollout_barrier = Some(replacement_barrier);
                                    checkpoint_required = true;
                                    cleanup_required = true;
                                    mirror_checkpointed = false;
                                }
                            }
                        }
                    }
                    // A contracted ledger must not outlive its still-buffered rollout.
                    // Keep the accepted replacement and barrier for explicit retry; the
                    // old durable ledger/protections remain intact on flush failure.
                    let mut failure = None;
                    if let Some(barrier) = rollout_barrier.as_ref() {
                        match barrier.flush_durable().await {
                            Ok(()) => rollout_barrier = None,
                            Err(error) => {
                                failure = Some(ToolHistoryPersistenceError::Persistence(format!(
                                    "failed to flush compacted rollout before tool-history pruning: {error}",
                                )))
                            }
                        }
                    }
                    // Once a full checkpoint has failed, the mirror owns the
                    // unacknowledged mutations. Later deltas cannot bypass them.
                    if failure.is_none() && !checkpoint_required && !mutations.is_empty() {
                        let sequenced_mutations = mutations
                            .into_iter()
                            .enumerate()
                            .map(|(index, mutation)| {
                                (
                                    journal_sequence.saturating_add(
                                        u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1),
                                    ),
                                    mutation,
                                )
                            })
                            .collect::<Vec<_>>();
                        match crate::tool_history::persist_tool_history_mutations_with_writer(
                            &codex_home,
                            &thread_id,
                            &writer_id,
                            &sequenced_mutations,
                            Arc::clone(&journal_writer),
                        )
                        .await
                        {
                            Ok(bytes) => {
                                journal_sequence = sequenced_mutations
                                    .last()
                                    .map(|(sequence, _)| *sequence)
                                    .unwrap_or(journal_sequence);
                                journal_records = journal_records.saturating_add(
                                    u64::try_from(sequenced_mutations.len()).unwrap_or(u64::MAX),
                                );
                                journal_bytes = journal_bytes.saturating_add(bytes);
                            }
                            Err(err) => {
                                tracing::warn!(target: "codex_core::session::session", "failed to persist {description}: {err}");
                                // An append error may leave a committed prefix. The
                                // checkpoint publishes the full mirror and the old
                                // writer's durable boundary, which may be ahead of
                                // our acknowledgement. Resume with a fresh identity
                                // only after that checkpoint barrier succeeds.
                                writer_id = uuid::Uuid::new_v4().to_string();
                                journal_sequence = 0;
                                checkpoint_required = true;
                            }
                        }
                    }
                    let compaction_due = journal_records >= TOOL_HISTORY_JOURNAL_COMPACTION_RECORDS
                        || journal_bytes >= TOOL_HISTORY_JOURNAL_COMPACTION_BYTES;
                    // Optional compaction yields to commands already queued behind
                    // this batch: a queued checkpoint supersedes it and a queued
                    // append is not stalled by it. The next batch re-evaluates, so
                    // the worker never idles on a deferred compaction; the ceiling
                    // bounds journal growth under sustained load. Probe without
                    // waiting: the I/O permit is held, and a contended queue (a
                    // writer mid-enqueue) compacts now, as before.
                    let compaction_deferred = !checkpoint_required
                        && compaction_due
                        && journal_records < TOOL_HISTORY_JOURNAL_COMPACTION_RECORDS
                            .saturating_mul(TOOL_HISTORY_JOURNAL_DEFERRAL_FACTOR)
                        && journal_bytes < TOOL_HISTORY_JOURNAL_COMPACTION_BYTES
                            .saturating_mul(TOOL_HISTORY_JOURNAL_DEFERRAL_FACTOR)
                        && worker_state.try_lock().is_ok_and(|state| !state.pending.is_empty());
                    if failure.is_none()
                        && (checkpoint_required || (compaction_due && !compaction_deferred))
                    {
                        let mirror = Arc::new(worker_mirror.lock().await.clone());
                        match crate::tool_history::persist_tool_history_state_with_writer(
                            &codex_home,
                            &thread_id,
                            Arc::clone(&mirror),
                            Arc::clone(&journal_writer),
                        )
                        .await
                        {
                            Ok(()) => {
                                checkpoint_required = false;
                                if cleanup_required {
                                    let references = mirror.artifact_references();
                                    match crate::tools::command_output_artifact::prune_active_tool_history_artifact_protection(
                                        &codex_home, &thread_id, &references,
                                    ).await {
                                        Ok(()) => cleanup_required = false,
                                        Err(error) => {
                                            checkpoint_required = true;
                                            failure = Some(ToolHistoryPersistenceError::Persistence(format!(
                                                "failed to finish tool-history artifact cleanup: {error}",
                                            )));
                                        }
                                    }
                                }
                                mirror_checkpointed = !checkpoint_required;
                                journal_records = 0;
                                journal_bytes = 0;
                            }
                            Err(err) if checkpoint_required => {
                                failure = Some(ToolHistoryPersistenceError::Persistence(format!(
                                    "failed to checkpoint {description}: {err}",
                                )));
                            }
                            Err(err) => {
                                // The journal append is complete; optional
                                // compaction failure leaves terminal checkpointing responsible for durability.
                                tracing::warn!(target: "codex_core::session::session",
                                    "failed to compact completed-tool history journal: {err}"
                                );
                            }
                        }
                    }
                    // Never cancel an active persistence future: it may own a
                    // blocking writer. Release serialization only after it ends.
                    drop(permit);
                    {
                        let mut state = worker_state.lock().await;
                        state.resident_commands = state.resident_commands.saturating_sub(request_count);
                        state.resident_bytes = state.resident_bytes.saturating_sub(request_bytes);
                    }
                    if let Some(error) = failure {
                        progress.failure = Some((completed, error));
                    } else {
                        progress.completed_sequence = completed;
                        progress.failure = None;
                    }
                    progress_tx.send_replace(progress.clone());
                    if worker_shutdown.is_cancelled() {
                        return;
                    }
                }
            }
        });
        Self {
            read_only,
            state,
            wake_tx,
            progress,
            progress_tx: queue_progress_tx,
            mirror,
            _worker: Arc::new(ToolHistoryPersistenceWorker {
                shutdown,
                stopped,
                _task: task,
            }),
        }
    }
}
