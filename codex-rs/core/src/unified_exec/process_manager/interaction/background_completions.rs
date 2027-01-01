//! Owns collecting background commands that exited between model requests.

use std::sync::atomic::Ordering;

use codex_verification::background::Priority as BackgroundPriority;

use crate::tools::context::ExecCommandToolOutput;
use crate::unified_exec::MIN_YIELD_TIME_MS;
use crate::unified_exec::ProcessEntry;
use crate::unified_exec::ProcessStore;
use crate::unified_exec::UnifiedExecError;
use crate::unified_exec::UnifiedExecProcessManager;
use crate::unified_exec::WriteStdinObservation;
use crate::unified_exec::process_manager::interaction::WriteStdinRequest;

fn priority(entry: &ProcessEntry) -> BackgroundPriority {
    let state = entry.process.observed_state();
    BackgroundPriority::classify(
        entry.process.is_check(),
        state.failure_message.is_some() || state.shutdown.is_some(),
        state.exit_code,
        entry.search_exit_one_is_no_match || entry.search_scope.is_some(),
    )
}

impl UnifiedExecProcessManager {
    pub(in crate::unified_exec::process_manager::interaction) fn background_completion_ready(entry: &ProcessEntry) -> bool {
        !entry.tty
            && !entry.initial_exec_command_active.load(Ordering::Acquire)
            && entry.process.terminal_output_is_ready()
            && entry.session.upgrade().is_some_and(|session| {
                !session.command_completion_requires_hook()
                    && entry.parent_call_id.as_deref().is_none_or(|parent| {
                        !session.services.code_mode_service
                            .reserves_command_collection(&entry.launch_turn_id, parent)
                    })
            })
    }

    /// Terminal results of yielded background commands that exited before the
    /// next model-visible boundary (event-driven completion delivery).
    ///
    /// Only noninteractive processes whose launching call already returned a
    /// live handle, whose output is closed and whose terminal completion is
    /// ready qualify. Each result comes from the ordinary empty-input poll, so
    /// the process retires exactly as if the model had polled it and a later
    /// poll receives the same retained finished result. Running, interactive,
    /// mid-launch, shutting-down and currently interacting processes are left
    /// untouched for the model's own poll. The ordered commit owner supplies
    /// the batch so cancelling this future saves the already collected prefix.
    pub(crate) async fn collect_exited_background_results(
        &self,
        truncation_policy: codex_utils_output_truncation::TruncationPolicy,
        max_output_tokens: usize,
        limit: usize,
        process_ids: Option<&[u32]>,
        results: &mut Vec<(u32, ExecCommandToolOutput)>,
    ) {
        let mut candidates = {
            let store = self.process_store.lock().await;
            // A live drain can evict a settled receipt from the bounded
            // replay cache. Secure already tracked results before that write.
            if let Some(ids) = process_ids {
                Self::recover_finished_background(&store, ids, limit, results);
                if results.len() >= limit {
                    return;
                }
            }
            store
                .processes
                .values()
                .filter(|entry| {
                    process_ids.is_none_or(|ids| ids.contains(&entry.process_id))
                        && Self::background_completion_ready(entry)
                        && entry.process.interaction_lock().try_lock().is_ok()
                })
                .map(|entry| (priority(entry), entry.last_used, entry.process_id))
                .collect::<Vec<_>>()
        };
        candidates.sort_unstable();
        // A continuous stream of newer failures must not starve the oldest
        // ready owner. A busy candidate that loses the race uses no slot.
        let slots = limit.saturating_sub(results.len());
        if slots > 1 && candidates.len() > slots
            && let Some((oldest, _)) = candidates.iter().enumerate()
                .min_by_key(|(_, (_, time, id))| (*time, *id))
            && oldest >= slots
        {
            candidates[slots - 1..=oldest].rotate_right(1);
        }
        for (_, _, process_id) in candidates {
            if results.len() >= limit {
                break;
            }
            let request = WriteStdinRequest {
                process_id,
                input: "",
                close_stdin: false,
                acknowledge_only: false,
                until_exit: false,
                yield_time_ms: MIN_YIELD_TIME_MS,
                max_output_tokens: Some(max_output_tokens),
                truncation_policy,
                nested_deadline: None,
                turn_handoff: None,
            };
            // Any chunk this poll consumed must reach the model, including a
            // partial drain that still names its session for the remainder.
            match self
                .write_stdin_with_observation_mode(
                    request,
                    WriteStdinObservation::BackgroundCompletion,
                    None,
                )
                .await
            {
                // A contended, unadmitted observation owns no delta or
                // verdict. Keep the handle for a later ready-only sweep.
                Ok(output) if output.process_id.is_some()
                    && output.raw_output.is_empty()
                    && output.output_ranges.is_none()
                    && output.stream_ranges.is_none()
                    && output.error.is_none() => continue,
                Ok(output) => results.push((process_id, output)),
                Err(UnifiedExecError::ProcessFailedWithOutput { output, .. }) => {
                    results.push((process_id, *output));
                }
                Err(UnifiedExecError::ToolHistoryPersistence { output: Some(output), .. }) => {
                    results.push((process_id, *output));
                }
                Err(error) => {
                    tracing::debug!(target: "codex_core::unified_exec::process_manager", process_id, %error, "background completion receipt unavailable");
                }
            }
        }

        // A competing poll may have retired a candidate since the scan.
        if let Some(ids) = process_ids.filter(|_| results.len() < limit) {
            let store = self.process_store.lock().await;
            Self::recover_finished_background(&store, ids, limit, results);
        }
    }

    // Only the targeted pre-capture sweep may recover a poll that settled
    // after its request's signals. IDs are never reissued and the finished
    // cache retains terminal facts, not consumed output.
    fn recover_finished_background(
        store: &ProcessStore,
        ids: &[u32],
        limit: usize,
        results: &mut Vec<(u32, ExecCommandToolOutput)>,
    ) {
        for finished in &store.finished {
            let (id, output) = (&finished.id, &finished.response);
            if results.len() >= limit {
                break;
            }
            if ids.contains(id)
                && !results.iter().any(|(collected, _)| collected == id)
                && store.issued_process_incarnation(*id).is_some()
                && output.process_output.as_ref().is_some_and(|snapshot| snapshot.output_closed)
                && output.collected_command_passed().is_some()
            {
                results.push((*id, output.clone()));
            }
        }
    }
}
