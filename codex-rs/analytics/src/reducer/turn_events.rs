//! Enrich and finalize turns, emitting turn and accepted-line events.

use super::AnalyticsDropSite;
use super::AnalyticsReducer;
use super::CompletedTurnState;
use super::MAX_PENDING_ANALYTICS_ITEMS;
use super::ThreadMetadataState;
use super::TurnState;
use crate::accepted_lines::AcceptedLineFingerprintEventInput;
use crate::accepted_lines::accepted_line_fingerprint_event_request;
use crate::dispatch::DispatchEvents;
use crate::events::CodexAppServerClientMetadata;
use crate::events::CodexRuntimeMetadata;
use crate::events::CodexTurnEventParams;
use crate::events::CodexTurnEventRequest;
use crate::events::TrackEventRequest;
use crate::facts::TurnCodexErrorFact;
use crate::facts::TurnProfileFact;
use crate::facts::TurnResolvedConfigFact;
use crate::facts::TurnTokenUsageFact;
use crate::option_i64_to_u64;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TokenUsageCoverage;
use std::path::Path;
use std::path::PathBuf;
use tokio::time::Instant;

pub(super) fn accepted_line_event_input(
    turn_id: &str,
    turn_state: &TurnState,
) -> Option<(AcceptedLineFingerprintEventInput, PathBuf)> {
    let (source_thread, summary) = turn_state.final_diff_counts.as_ref()?;
    let thread_id = turn_state.thread_id.as_ref()?;
    if source_thread != thread_id {
        return None;
    }
    if summary.accepted_added_lines == 0 && summary.accepted_deleted_lines == 0 {
        return None;
    }

    let resolved_config = turn_state.resolved_config.as_ref()?;

    Some((
        AcceptedLineFingerprintEventInput {
            event_type: "codex.accepted_line_fingerprints",
            turn_id: turn_id.to_string(),
            thread_id: thread_id.clone(),
            product_surface: Some("codex".to_string()),
            model_slug: Some(resolved_config.model.clone()),
            // The receiving field is required; without an authoritative
            // completion timestamp don't substitute the reducer wall clock.
            completed_at: turn_completed_at(turn_state, turn_state.completed.as_ref()?)?,
            repo_hash: None,
            accepted_added_lines: summary.accepted_added_lines,
            accepted_deleted_lines: summary.accepted_deleted_lines,
        },
        resolved_config.permission_profile_cwd.clone(),
    ))
}

fn turn_completed_at(turn_state: &TurnState, completed: &CompletedTurnState) -> Option<u64> {
    completed.completed_at.or_else(|| {
        let ms = turn_state.timing.as_ref()?.completed_at_unix_ms;
        option_i64_to_u64(ms).map(|ms| ms / 1000)
    })
}

pub(super) fn codex_turn_event_params(
    app_server_client: CodexAppServerClientMetadata,
    runtime: CodexRuntimeMetadata,
    turn_id: String,
    turn_state: &TurnState,
    thread_metadata: &ThreadMetadataState,
) -> CodexTurnEventParams {
    let (Some(thread_id), Some(completed)) =
        (turn_state.thread_id.clone(), turn_state.completed.as_ref())
    else {
        unreachable!("turn event params require thread and terminal authority");
    };
    let config = turn_state.resolved_config.as_ref();
    let profile = turn_state.profile.as_ref();
    let token_usage = turn_state.token_usage.as_ref();
    let token_usage_coverage = token_usage.and_then(|usage| usage.coverage);
    let known_empty_ledger = token_usage_coverage.is_some_and(|coverage| {
        coverage.receipts == 0 && coverage.reported_receipts == Some(0)
    }) && token_usage.and_then(TokenUsage::known_input) == Some(0);
    let subtotal = |value: fn(&TokenUsage) -> i64, observed: fn(&TokenUsageCoverage) -> u64| {
        let value = value(token_usage?);
        // Keep observed partial sums and nonzero opaque subtotals. An
        // unreported component's zero placeholder is not an observation.
        let reported = match token_usage_coverage.as_ref() {
            Some(coverage) => observed(coverage) != 0 || known_empty_ledger,
            None => value > 0,
        };
        (reported && value >= 0).then_some(value)
    };
    let codex_error = turn_state.codex_error.as_ref();
    let tool_counts_complete =
        turn_state.start_baseline_seen && !turn_state.tool_counts_incomplete;
    let mut missing_facts = Vec::new();
    if config.is_none() {
        missing_facts.push("resolved_config");
    }
    if profile.is_none() {
        missing_facts.push("turn_profile");
    }
    if token_usage.is_none() {
        missing_facts.push("token_usage");
    }
    CodexTurnEventParams {
        thread_id,
        session_id: thread_metadata.session_id.clone(),
        turn_id,
        app_server_client,
        runtime,
        submission_type: config.and_then(|config| config.submission_type),
        thread_source: thread_metadata.thread_source.clone(),
        initialization_mode: thread_metadata.initialization_mode,
        subagent_source: thread_metadata.subagent_source.clone(),
        parent_thread_id: thread_metadata.parent_thread_id.clone(),
        model: config.map(|config| config.model.clone()),
        model_provider: config.map(|config| config.model_provider.clone()),
        sandbox_policy: config.map(|config| {
            sandbox_policy_mode(&config.permission_profile, config.permission_profile_cwd.as_path())
        }),
        reasoning_effort: config.and_then(|config| config.reasoning_effort.as_ref().map(ToString::to_string)),
        reasoning_summary: config.and_then(|config| reasoning_summary_mode(config.reasoning_summary)),
        service_tier: config.map(|config| {
            config.service_tier.map(|value| value.to_string()).unwrap_or_else(|| "default".to_string())
        }),
        approval_policy: config.map(|config| config.approval_policy.to_string()),
        sandbox_network_access: config.map(|config| config.sandbox_network_access),
        personality: config.and_then(|config| personality_mode(config.personality)),
        workspace_kind: config.and_then(|config| config.workspace_kind.clone()),
        num_input_images: turn_state.num_input_images,
        is_first_turn: config.map(|config| config.is_first_turn),
        status: completed.status,
        turn_error: completed.turn_error.clone(),
        codex_error_kind: codex_error.map(|error| error.kind),
        codex_error_http_status_code: codex_error.and_then(|error| error.http_status_code),
        steer_count: (turn_state.start_baseline_seen && !turn_state.steer_history_incomplete)
            .then_some(turn_state.steer_count),
        total_tool_call_count: tool_counts_complete.then_some(turn_state.tool_counts.total),
        shell_command_count: tool_counts_complete.then_some(turn_state.tool_counts.shell_command),
        file_change_count: tool_counts_complete.then_some(turn_state.tool_counts.file_change),
        mcp_tool_call_count: tool_counts_complete.then_some(turn_state.tool_counts.mcp_tool_call),
        dynamic_tool_call_count: tool_counts_complete.then_some(turn_state.tool_counts.dynamic_tool_call),
        subagent_tool_call_count: tool_counts_complete.then_some(turn_state.tool_counts.subagent_tool_call),
        web_search_count: tool_counts_complete.then_some(turn_state.tool_counts.web_search),
        image_generation_count: tool_counts_complete.then_some(turn_state.tool_counts.image_generation),
        token_usage_scope: "turn",
        token_usage_coverage,
        input_tokens: subtotal(|usage| usage.input_tokens, |coverage| coverage.input_tokens),
        cached_input_tokens: subtotal(
            |usage| usage.cached_input_tokens,
            |coverage| coverage.cached_input_tokens,
        ),
        output_tokens: subtotal(|usage| usage.output_tokens, |coverage| coverage.output_tokens),
        reasoning_output_tokens: subtotal(
            |usage| usage.reasoning_output_tokens,
            |coverage| coverage.reasoning_output_tokens,
        ),
        total_tokens: subtotal(|usage| usage.total_tokens, |coverage| coverage.total_tokens),
        before_first_sampling_ms: profile.map(|profile| profile.before_first_sampling_ms),
        sampling_ms: profile.map(|profile| profile.sampling_ms),
        between_sampling_overhead_ms: profile.map(|profile| profile.between_sampling_overhead_ms),
        tool_blocking_ms: profile.map(|profile| profile.tool_blocking_ms),
        after_last_sampling_ms: profile.map(|profile| profile.after_last_sampling_ms),
        sampling_request_count: profile.map(|profile| profile.sampling_request_count),
        sampling_retry_count: profile.map(|profile| profile.sampling_retry_count),
        compaction: profile.map(|profile| profile.compaction),
        tool_result: profile.map(|profile| profile.tool_result),
        server_end_turn_false: profile.map(|profile| profile.server_end_turn_false),
        pending_input: profile.map(|profile| profile.pending_input),
        stop_hook: profile.map(|profile| profile.stop_hook),
        invalid_image_recovery: profile.map(|profile| profile.invalid_image_recovery),
        timing: turn_state.timing.clone(),
        duration_ms: completed.duration_ms,
        started_at: turn_state.started_at,
        completed_at: turn_completed_at(turn_state, completed),
        missing_facts,
    }
}

fn sandbox_policy_mode(permission_profile: &PermissionProfile, cwd: &Path) -> &'static str {
    match permission_profile {
        PermissionProfile::Disabled => "full_access",
        PermissionProfile::External { .. } => "external_sandbox",
        PermissionProfile::Managed { .. } => {
            let file_system_policy = permission_profile.file_system_sandbox_policy();
            if file_system_policy.has_full_disk_write_access() {
                if permission_profile.network_sandbox_policy().is_enabled() {
                    "full_access"
                } else {
                    "external_sandbox"
                }
            } else if file_system_policy
                .get_writable_roots_with_cwd(cwd)
                .is_empty()
            {
                "read_only"
            } else {
                "workspace_write"
            }
        }
    }
}

fn reasoning_summary_mode(summary: Option<ReasoningSummary>) -> Option<String> {
    match summary {
        Some(ReasoningSummary::None) | None => None,
        Some(summary) => Some(summary.to_string()),
    }
}

fn personality_mode(personality: Option<Personality>) -> Option<String> {
    match personality {
        Some(Personality::None) | None => None,
        Some(personality) => Some(personality.to_string()),
    }
}

impl AnalyticsReducer {
    // Keep recent completed IDs as lightweight markers so late facts cannot
    // recreate their payloads. Retain the same FIFO horizon for all turn IDs.
    pub(super) async fn turn_state(
        &mut self,
        turn_id: &str,
        out: &mut DispatchEvents,
    ) -> Option<&mut TurnState> {
        if !self.turns.contains_key(turn_id) {
            if self.turns.len() >= MAX_PENDING_ANALYTICS_ITEMS
                && let Some(oldest) = self.turn_order.pop_front()
            {
                if self.turns.get(&oldest).is_some_and(|turn| turn.completed.is_some()) {
                    // A terminal fact already accepted by the reducer must
                    // get the drain fallback before its state is retired.
                    // Leave metadata retirement to the normal ingest boundary:
                    // the incoming fact has not attached its thread yet.
                    self.emit_turn_event(&oldest, out, true).await;
                }
                self.turns.remove(&oldest);
                self.pending_completions.remove(&oldest);
                self.clear_turn_items(&oldest);
                self.clear_pending_reviews(&oldest);
                self.retirement_dirty = true;
            }
            self.turn_order.push_back(turn_id.to_string());
            self.turns.insert(
                turn_id.to_string(),
                TurnState {
                    tool_counts_incomplete: self.delivery_gap_active,
                    steer_history_incomplete: self.delivery_gap_active,
                    review_history_incomplete: self.delivery_gap_active,
                    ..TurnState::default()
                },
            );
        }
        self.turns.get_mut(turn_id).filter(|turn| !turn.emitted)
    }

    fn clear_turn_items(&mut self, turn_id: &str) {
        self.tool_items_in_progress.take_turn(turn_id);
        self.item_review_summaries.take_turn(turn_id);
    }

    pub(super) async fn ingest_turn_resolved_config(
        &mut self,
        input: TurnResolvedConfigFact,
        out: &mut DispatchEvents,
    ) {
        let turn_id = input.turn_id.clone();
        let thread_id = input.thread_id.clone();
        let num_input_images = input.num_input_images;
        let Some(turn_state) = self.turn_state(&turn_id, out).await else {
            return;
        };
        turn_state.thread_id = Some(thread_id);
        turn_state.num_input_images = Some(num_input_images);
        turn_state.resolved_config = Some(input);
    }

    pub(super) async fn ingest_turn_token_usage(
        &mut self,
        input: TurnTokenUsageFact,
        out: &mut DispatchEvents,
    ) {
        let turn_id = input.turn_id.clone();
        let Some(turn_state) = self.turn_state(&turn_id, out).await else {
            return;
        };
        turn_state.thread_id = Some(input.thread_id);
        turn_state.token_usage = Some(input.token_usage);
    }

    pub(super) async fn ingest_turn_profile(
        &mut self,
        input: TurnProfileFact,
        out: &mut DispatchEvents,
    ) {
        let TurnProfileFact {
            turn_id,
            profile,
            timing,
        } = input;
        let Some(turn_state) = self.turn_state(&turn_id, out).await else {
            return;
        };
        turn_state.profile = Some(profile);
        if let Some(timing) = timing {
            turn_state.timing = Some(timing);
        }
    }

    pub(super) async fn ingest_turn_codex_error(
        &mut self,
        input: TurnCodexErrorFact,
        out: &mut DispatchEvents,
    ) {
        let TurnCodexErrorFact {
            turn_id,
            thread_id,
            error,
        } = input;
        let Some(turn_state) = self.turn_state(&turn_id, out).await else {
            return;
        };
        turn_state.thread_id.get_or_insert(thread_id);
        turn_state.codex_error = Some(error);
    }

    pub(crate) async fn flush_completed_turns(
        &mut self,
        out: &mut DispatchEvents,
        caught_up: bool,
        expired_prefix_drained: bool,
        closing: bool,
    ) -> Option<Instant> {
        let now = Instant::now();
        let mut next_deadline = None;
        let pending = self.pending_completions.iter().cloned().collect::<Vec<_>>();
        for turn_id in pending {
            let Some(terminal) = self.turns.get(&turn_id).and_then(|turn| turn.completed.as_ref()) else {
                continue;
            };
            let deadline = terminal.finalize_after;
            if closing || (deadline <= now && (caught_up || expired_prefix_drained)) {
                self.emit_turn_event(&turn_id, out, true).await;
            } else if !caught_up || !self.emit_turn_event(&turn_id, out, false).await {
                next_deadline = Some(next_deadline.map_or(deadline, |prior: Instant| prior.min(deadline)));
            }
        }
        self.retire_closed_metadata();
        next_deadline
    }

    async fn emit_turn_event(
        &mut self,
        turn_id: &str,
        out: &mut DispatchEvents,
        allow_incomplete: bool,
    ) -> bool {
        let Some(turn_state) = self.turns.get(turn_id) else {
            return false;
        };
        let Some(terminal) = turn_state.completed.as_ref() else {
            return false;
        };
        let steer_pending = self.pending_steers_by_turn.contains_key(turn_id);
        if !allow_incomplete
            && (steer_pending
                || turn_state.num_input_images.is_none()
                || turn_state.resolved_config.is_none()
                || turn_state.profile.is_none()
                || turn_state.token_usage.is_none())
        {
            return false;
        }
        let Some(thread_id) = turn_state.thread_id.clone() else {
            return false;
        };
        let abandoned_tools = terminal.abandoned_tools;
        let drop_site = AnalyticsDropSite::turn(&thread_id, turn_id);
        let Some((connection_state, thread_state, thread_metadata)) =
            self.thread_context_with_connection_or_warn(drop_site, turn_state.connection_id)
        else {
            return false;
        };
        let app_server_client = thread_state.app_server_client(connection_state);
        let runtime = connection_state.runtime.clone();
        let thread_metadata = thread_metadata.clone();
        // A real completion reduced before publication consumes its start,
        // so it cannot also be counted as a synthetic abandonment.
        let remaining_tools = if let Some((status, completed_at_ms)) = abandoned_tools {
            self.emit_abandoned_tool_items(&thread_id, turn_id, completed_at_ms, status, out);
            false
        } else {
            !self.tool_items_in_progress.take_turn(turn_id).is_empty()
        };
        let Some(turn_state) = self.turns.get_mut(turn_id) else {
            return false;
        };
        turn_state.tool_counts_incomplete |= remaining_tools;
        turn_state.steer_history_incomplete |= steer_pending;
        let turn_event = TrackEventRequest::TurnEvent(Box::new(CodexTurnEventRequest {
            event_type: "codex_turn_event",
            event_params: codex_turn_event_params(
                app_server_client,
                runtime,
                turn_id.to_string(),
                turn_state,
                &thread_metadata,
            ),
        }));
        let accepted_line_event = accepted_line_event_input(turn_id, turn_state);

        out.push(turn_event);
        if let Some((input, cwd)) = accepted_line_event {
            out.push_with_repo(accepted_line_fingerprint_event_request(input), Some(cwd));
        }
        self.item_review_summaries.take_turn(turn_id);
        self.pending_completions.remove(turn_id);
        self.retirement_dirty = true;
        self.turns.insert(
            turn_id.to_string(),
            TurnState {
                emitted: true,
                ..TurnState::default()
            },
        );
        true
    }
}
