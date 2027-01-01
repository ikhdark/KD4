//! Prepare model-visible context and commit it with its realization receipts.

use super::*;
use super::step_context::StepContextTimer;
use codex_protocol::protocol::AcceptedAttemptProvenance;
use codex_protocol::protocol::TurnContextProvenance;
use super::context_contributors::collection::CONTRIBUTION_KEY_PREFIX;
use super::conversation_history::HISTORY_GATE_CLOSED;

const UNCONDITIONAL_COMMIT_STALE: &str = "unconditional context commit was stale";

/// One immutable context projection prepared for both pre-turn accounting and the eventual
/// history commit. The planning generation is validated while this value is committed, so a
/// stale projection can never advance history or a realized context baseline.
pub(crate) struct PreparedContextUpdate {
    turn_context: Arc<TurnContext>,
    world_state: Arc<WorldState>,
    history: ContextManager,
    context_items: Vec<ResponseItem>,
    baseline: ContextBaselineCandidate,
}

impl PreparedContextUpdate {
    pub(crate) fn history(&self) -> &ContextManager {
        &self.history
    }

    // Keep the unfiltered candidate for the locked publication check. In
    // particular, an unconditional commit may observe a newer slot value.
    pub(crate) fn context_items(&self) -> Vec<ResponseItem> {
        crate::stable_context::filter_unchanged_stable_context_items(
            self.history.raw_items(),
            self.context_items.clone(),
        )
    }
}

fn context_snapshot_matches(
    realized: Option<&TurnContextItem>,
    candidate: &TurnContextItem,
) -> bool {
    let Some(realized) = realized else {
        return false;
    };
    let mut realized = realized.clone();
    realized.context_provenance = None;
    &realized == candidate
}

impl Session {
    // Staged receipts are already in local history. Their TurnContextItem has
    // no accepted-attempt provenance yet; use its companion digests directly.
    pub(super) async fn current_fragment_digests(&self) -> Option<Vec<ContextFragmentDigest>> {
        let state = self.state.lock().await;
        state
            .pending_context_baseline_ref()
            .map(|candidate| candidate.fragment_digests.clone())
            .or_else(|| {
                state
                    .reference_context_item()
                    .and_then(|item| item.context_provenance)
                    .map(|provenance| provenance.fragment_digests)
            })
    }

    // Diff against the same local baseline for both a step-only update and a
    // prepared context. Only the caller knows whether an empty diff will commit.
    fn project_world_state_delta(
        mut history: ContextManager,
        world_state: &WorldState,
        staged: Option<&WorldStateSnapshot>,
    ) -> (
        Vec<ResponseItem>,
        Option<WorldStateItem>,
        WorldStateSnapshot,
    ) {
        if let Some(snapshot) = staged {
            history.set_world_state_baseline(snapshot.clone());
        }
        let (fragments, rollout_item) = history.update_world_state(world_state);
        (
            crate::context_manager::updates::merge_contextual_fragments(fragments),
            rollout_item,
            history.world_state_baseline().unwrap_or_default(),
        )
    }

    async fn build_settings_update_items(
        &self,
        reference_context_item: Option<&TurnContextItem>,
        current_context: &TurnContext,
        rendered_settings_already_represented: bool,
    ) -> Vec<ResponseItem> {
        // TODO: Make context updates a pure diff of persisted previous/current TurnContextItem
        // state so replay/backtracking is deterministic. Runtime inputs that affect model-visible
        // context (exec policy, feature gates, previous-turn bridge) should be persisted
        // state or explicit non-state replay events.
        let previous_turn_settings = {
            let state = self.state.lock().await;
            state.previous_turn_settings()
        };
        let exec_policy = self.services.exec_policy.current();
        crate::context_manager::updates::build_settings_update_items(
            reference_context_item,
            previous_turn_settings.as_ref(),
            current_context,
            exec_policy.as_ref(),
            self.features.enabled(Feature::Personality),
            rendered_settings_already_represented,
            rendered_settings_already_represented,
        )
    }

    pub(crate) async fn record_step_world_state_if_changed(
        self: &Arc<Self>,
        step_context: &step_context::StepContext,
    ) -> std::io::Result<Arc<WorldState>> {
        let _timer = StepContextTimer::start("record_step_world_state_if_changed");
        let turn_context = step_context.turn.as_ref();
        // Render model-visible state from the same step used to build and run tools.
        let world_state = Arc::new(self.build_world_state_for_step(step_context).await);
        // Desired-state equality is not delivery equality: a previous optional update may
        // have been omitted, or only its compact invalidation may have been admitted.
        // Reconcile captured state against history without rediscovering any sources.
        // Diff against the realized state without advancing it until the next
        // exact physical attempt accepts this update. A staged candidate is not
        // provider-realized yet, but its context is already in history: diff against
        // it, as context preparation does, so the first step after a context commit or
        // compaction does not resend every retained section as unknown.
        let (history, staged_world_state) = {
            let state = self.state.lock().await;
            (
                state.clone_history(),
                state.pending_context_baseline_ref()
                    .map(|candidate| candidate.world_state_snapshot.clone()),
            )
        };
        let (items, world_state_item, world_state_snapshot) = Self::project_world_state_delta(
            history.clone(),
            &world_state,
            staged_world_state.as_ref(),
        );
        if world_state_item.is_some() || !items.is_empty() {
            // A world-state-only update must preserve the fragment receipts that were actually
            // accepted by the previous request. Rebuilding every contributor here both repeats
            // expensive context discovery and can falsely mark newly discovered fragments as
            // realized even though only the world-state delta is being recorded.
            let fragment_digests = match self.current_fragment_digests().await {
                Some(fragment_digests) => fragment_digests,
                None => {
                    self.build_initial_context_with_world_state_and_mcp(
                        turn_context,
                        world_state.as_ref(),
                    )
                    .await
                    .fragment_digests
                }
            };
            let turn_context_item = step_context.turn.to_turn_context_item_async().await;
            self.commit_prepared_context_update(
                PreparedContextUpdate {
                    turn_context: Arc::clone(&step_context.turn),
                    world_state: Arc::clone(&world_state),
                    history,
                    context_items: Self::prepare_owned_conversation_items_for_history(
                        &turn_context.sub_id,
                        items,
                    ),
                    baseline: ContextBaselineCandidate::delta(
                        turn_context_item,
                        world_state_snapshot,
                        world_state_item,
                        staged_world_state.as_ref(),
                        fragment_digests,
                    ),
                },
                None,
                false,
            )
            .await?;
        }
        Ok(world_state)
    }

    pub(crate) async fn build_initial_context_with_world_state_and_provenance(
        &self,
        turn_context: &TurnContext,
        world_state: &WorldState,
    ) -> (
        Vec<ResponseItem>,
        WorldStateSnapshot,
        Vec<ContextFragmentDigest>,
    ) {
        let built = self
            .build_initial_context_with_world_state_and_mcp(turn_context, world_state)
            .await;
        (
            built.items,
            built.world_state_snapshot,
            built.fragment_digests,
        )
    }

    async fn build_initial_context_with_world_state_and_mcp(
        &self,
        turn_context: &TurnContext,
        world_state: &WorldState,
    ) -> InitialContextBuild {
        self.build_context_candidate(turn_context, world_state, None, None, None)
            .await
    }

    pub(crate) async fn bind_context_baseline_candidate(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
    ) -> (bool, bool) {
        let mut state = self.state.lock().await;
        let Some(candidate) = state.pending_context_baseline_mut() else {
            // An unchanged prompt reuses the accepted baseline; it does not
            // introduce an unresolved candidate that should clear it on replay.
            return (false, !state.has_reference_context_item());
        };
        candidate.bind(sampling_request_id, physical_attempt_id);
        (true, true)
    }

    pub(crate) async fn commit_context_baseline_candidate(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
    ) -> std::io::Result<bool> {
        let (mut authoritative, world_state_snapshot, world_state_item, fragment_digests) = {
            let state = self.state.lock().await;
            let Some(candidate) = state.pending_context_baseline_ref() else {
                return Ok(false);
            };
            if !candidate.is_bound_to(sampling_request_id, physical_attempt_id) {
                return Ok(false);
            }
            (
                candidate.turn_context_item.clone(),
                candidate.world_state_snapshot.clone(),
                candidate.world_state_item.clone(),
                candidate.fragment_digests.clone(),
            )
        };

        authoritative.context_provenance = Some(TurnContextProvenance {
            accepted_attempt: AcceptedAttemptProvenance {
                sampling_request_id: sampling_request_id.to_string(),
                physical_attempt_id: physical_attempt_id.to_string(),
                prepared_attempt_id: None,
            },
            fragment_digests,
        });
        let mut rollout_items = Vec::with_capacity(2);
        if let Some(world_state_item) = world_state_item {
            rollout_items.push(RolloutItem::WorldState(world_state_item));
        }
        rollout_items.push(RolloutItem::TurnContext(authoritative.clone()));
        // The accepted context must be ordered before any later response item, but it does not
        // need its own durability barrier. Terminal finalization flushes the complete ordered
        // turn prefix before delivery, avoiding one fsync-style stall on the first response event
        // of every model generation.
        self.persist_rollout_items_ordered(&rollout_items).await?;

        let mut state = self.state.lock().await;
        state.history.set_world_state_baseline(world_state_snapshot);
        state.set_reference_context_item(Some(authoritative));
        if state
            .pending_context_baseline_ref()
            .is_some_and(|candidate| candidate.is_bound_to(sampling_request_id, physical_attempt_id))
        {
            state.clear_pending_context_baseline();
        }
        Ok(true)
    }

    pub(crate) async fn mark_context_baseline_unknown(&self) {
        let mut state = self.state.lock().await;
        state.history.mark_realized_context_unknown();
        state.clear_pending_context_baseline();
    }

    pub(crate) async fn reference_context_item(&self) -> Option<TurnContextItem> {
        let state = self.state.lock().await;
        state.reference_context_item()
    }

    pub(crate) async fn has_reference_context_item(&self) -> bool {
        let state = self.state.lock().await;
        state.has_reference_context_item()
    }

    /// Builds the immutable model-visible context candidate used by both planning and commit.
    pub(crate) async fn prepare_context_update(
        &self,
        step_context: &StepContext,
    ) -> PreparedContextUpdate {
        let turn_context = Arc::clone(&step_context.turn);
        let (history, reference_context_item, pending_context_baseline) = {
            let state = self.state.lock().await;
            (
                state.clone_history(),
                state.reference_context_item(),
                state.pending_context_baseline(),
            )
        };
        // A staged baseline is not provider-realized yet, but its context is already present in
        // history. Use it for local diffing so the first post-compaction plan does not append a
        // second full startup block. Provider inheritance continues to use only the realized
        // reference item.
        let represented_context_item = pending_context_baseline
            .as_ref()
            .map(|candidate| &candidate.turn_context_item)
            .or(reference_context_item.as_ref());
        let turn_context_item = turn_context.to_turn_context_item_async().await;
        let turn_context_changed =
            !context_snapshot_matches(represented_context_item, &turn_context_item);
        let world_state = Arc::new(self.build_world_state_for_step(step_context).await);
        let represented_fragment_digests = pending_context_baseline
            .as_ref()
            .map(|candidate| candidate.fragment_digests.as_slice())
            .or_else(|| {
                reference_context_item
                    .as_ref()
                    .and_then(|item| item.context_provenance.as_ref())
                    .map(|provenance| provenance.fragment_digests.as_slice())
            });

        let staged_world_state = pending_context_baseline
            .as_ref()
            .map(|candidate| &candidate.world_state_snapshot);
        let complete_context = self
            .build_context_candidate(
                turn_context.as_ref(),
                world_state.as_ref(),
                represented_context_item,
                represented_fragment_digests,
                staged_world_state,
            )
            .await;
        let InitialContextBuild {
            full_context_required: should_inject_full_context,
            items: complete_items,
            turn_context_items,
            world_state_snapshot: complete_world_state_snapshot,
            fragment_digests,
        } = complete_context;

        let turn_contributions_changed = represented_fragment_digests.is_some_and(|represented| {
            !represented
                .iter()
                .filter(|digest| digest.key.starts_with(CONTRIBUTION_KEY_PREFIX))
                .eq(fragment_digests
                    .iter()
                    .filter(|digest| digest.key.starts_with(CONTRIBUTION_KEY_PREFIX)))
        });
        let (mut context_items, baseline) = if should_inject_full_context {
            let baseline = ContextBaselineCandidate::full(
                turn_context_item,
                complete_world_state_snapshot,
                fragment_digests,
            );
            (complete_items, baseline)
        } else {
            // With a fragment receipt, this branch already proved the
            // rendered settings identical. Without one the typed settings decide.
            let mut context_items = self
                .build_settings_update_items(
                    represented_context_item,
                    turn_context.as_ref(),
                    represented_fragment_digests.is_some(),
                )
                .await;
            let (world_state_items, world_state_item, world_state_snapshot) =
                Self::project_world_state_delta(history.clone(), &world_state, staged_world_state);
            context_items.extend(world_state_items);
            let baseline = ContextBaselineCandidate::delta(
                turn_context_item,
                world_state_snapshot,
                world_state_item,
                staged_world_state,
                fragment_digests,
            );
            (context_items, baseline)
        };
        if !should_inject_full_context && (turn_context_changed || turn_contributions_changed) {
            // These are the exact turn-contributor fragments captured while building the full
            // candidate above. Reusing them avoids a second contributor poll in the diff path.
            context_items.extend(turn_context_items);
        }
        // Explicit tombstones replace contributions that disappeared, even when
        // another stable change also selects the full startup context.
        let removed_indices = represented_fragment_digests
            .into_iter()
            .flatten()
            .filter(|digest| {
                digest.key.starts_with(CONTRIBUTION_KEY_PREFIX)
                    && !baseline.fragment_digests
                        .iter()
                        .any(|current| current.key == digest.key)
            })
            .filter_map(|digest| digest.key.rsplit(':').next()?.parse::<usize>().ok());
        if let Some(removals) = crate::context_manager::updates::build_developer_update_item(
            removed_indices
                .map(crate::stable_context::turn_contribution_removal)
                .collect(),
        ) {
            context_items.push(removals);
        }
        self.services.session_telemetry.counter(
            "codex.context_update",
            1,
            &[
                (
                    "result",
                    if context_items.is_empty() {
                        "empty"
                    } else {
                        "emitted"
                    },
                ),
                (
                    "projection",
                    if should_inject_full_context {
                        "full"
                    } else {
                        "delta"
                    },
                ),
            ],
        );
        PreparedContextUpdate {
            context_items: Self::prepare_owned_conversation_items_for_history(
                &turn_context.sub_id,
                context_items,
            ),
            history,
            turn_context,
            world_state,
            baseline,
        }
    }

    /// Persist the latest turn context snapshot for the first real user turn and for
    /// steady-state turns that emit model-visible context updates.
    ///
    /// When the reference snapshot is missing, this injects full initial context. Otherwise, it
    /// emits only context diffs.
    ///
    /// If full context is injected and a model switch occurred, this prepends the compact
    /// `<model_switch>` compatibility note while preserving the session base instructions.
    ///
    /// This is the normal runtime path that establishes a new `reference_context_item`.
    /// Mid-turn compaction is the other path that can re-establish that reference when it
    /// reinjects full initial context into replacement history. Live world-state changes may
    /// independently advance their in-memory baseline within a turn.
    #[instrument(target = "codex_core::session", level = "trace", skip_all)]
    pub(crate) async fn record_context_updates_and_set_reference_context_item(
        self: &Arc<Self>,
        step_context: &StepContext,
    ) -> std::io::Result<Arc<WorldState>> {
        let prepared = self.prepare_context_update(step_context).await;
        self.commit_prepared_context_update(prepared, None, false)
            .await?
            .ok_or_else(|| std::io::Error::other(UNCONDITIONAL_COMMIT_STALE))
    }

    /// History-only injection establishes initial context only while no turn
    /// owns it. Under the state lock, an accepted reference skips the update,
    /// and a staged candidate is kept: a running turn may have bound it to a
    /// provider attempt, and replacing it would make that attempt's acceptance
    /// fail.
    pub(crate) async fn record_initial_context_unless_owned(
        self: &Arc<Self>,
        step_context: &StepContext,
    ) -> std::io::Result<()> {
        let prepared = self.prepare_context_update(step_context).await;
        self.commit_prepared_context_update(prepared, None, true)
            .await?
            .ok_or_else(|| std::io::Error::other(UNCONDITIONAL_COMMIT_STALE))
            .map(|_| ())
    }

    /// Compares a pending plan's generation and begins its persistence while
    /// holding the session-state owner. A stale plan leaves history, the
    /// pending context baseline, and rollout storage untouched.
    pub(crate) async fn compare_and_record_context_updates(
        self: &Arc<Self>,
        prepared: PreparedContextUpdate,
        expected_planning_generation: u64,
    ) -> std::io::Result<Option<Arc<WorldState>>> {
        self.commit_prepared_context_update(prepared, Some(expected_planning_generation), false)
            .await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Keep planning generation validation atomic with durable context publication"
    )]
    async fn commit_prepared_context_update(
        self: &Arc<Self>,
        prepared: PreparedContextUpdate,
        expected_planning_generation: Option<u64>,
        initial_unless_owned: bool,
    ) -> std::io::Result<Option<Arc<WorldState>>> {
        let session = Arc::clone(self);
        let in_flight = self.retain_tool_dispatch_commit();
        let commit = tokio::spawn(async move {
            let _in_flight = in_flight;
            let _permit = session
                .durable_history_commit_gate
                .acquire()
                .await
                .map_err(|_| std::io::Error::other(HISTORY_GATE_CLOSED))?;
            let PreparedContextUpdate {
                turn_context,
                world_state,
                history,
                context_items,
                baseline,
            } = prepared;
            let persistence_timing_guard = turn_context
                .turn_timing_state
                .begin_local_phase(TurnLocalPhase::Persistence);
            // Invalidation also owns this lock. Keep its generation check and
            // append acceptance indivisible with respect to publication.
            let mut state = session.state.lock().await;
            // Ordinary appends need not invalidate the router generation.
            // Do not publish a plan priced against a different history.
            if expected_planning_generation.is_some_and(|expected| {
                session.services.planning_generation() != expected
                    || !state.history.matches_retirement_source(&history)
                    || state.reference_context_item() != history.reference_context_item()
            }) {
                return Ok(None);
            }
            drop(history);
            if initial_unless_owned && state.has_reference_context_item() {
                return Ok(Some(world_state));
            }
            let keep_staged_baseline =
                initial_unless_owned && state.pending_context_baseline_ref().is_some();
            // One changed fragment selects the full startup context. Append only
            // sections whose latest value in history differs, as turn injections do.
            let context_items = crate::stable_context::filter_unchanged_stable_context_items(
                state.history.raw_items(),
                context_items,
            );
            let rollout_items = context_items
                .iter()
                .cloned()
                .map(RolloutItem::ResponseItem)
                .collect::<Vec<_>>();
            session
                .persist_rollout_items_ordered(&rollout_items)
                .await?;
            state.record_items(
                context_items.iter(),
                turn_context.model_info.truncation_policy.into(),
            );
            if !keep_staged_baseline {
                state.stage_context_baseline(baseline);
            }
            drop(state);
            drop(_permit);
            drop(persistence_timing_guard);
            session
                .send_raw_response_items(&turn_context, &context_items)
                .await;
            Ok(Some(world_state))
        });
        commit.await.map_err(|error| {
            std::io::Error::other(format!("prepared context commit task failed: {error}"))
        })?
    }
}
