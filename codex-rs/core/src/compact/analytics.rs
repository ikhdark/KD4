//! Attempt timing and outcome reporting for remote compaction.

use std::time::Instant;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_analytics::CodexCompactionEvent;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionStatus;
use codex_analytics::CompactionTrigger;
use codex_analytics::now_unix_seconds;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::TokenUsage;
use codex_otel::SessionTelemetry;

pub(crate) struct CompactionAnalyticsAttempt {
    _timing_guard: crate::turn_timing::TurnTimingGuard,
    thread_id: String,
    turn_id: String,
    trigger: CompactionTrigger,
    reason: CompactionReason,
    phase: CompactionPhase,
    active_context_tokens_before: i64,
    started_at: u64,
    start_instant: Instant,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CompactionAnalyticsDetails {
    pub(crate) active_context_tokens_before: Option<i64>,
    pub(crate) retained_image_count: Option<usize>,
    pub(crate) compaction_summary_tokens: Option<i64>,
    pub(crate) cached_input_tokens: Option<i64>,
}

impl CompactionAnalyticsDetails {
    /// Applies a compaction receipt. Only components the provider reported
    /// replace the current values; an unreported class keeps the local
    /// measurement (or stays unknown) instead of becoming a numeric zero.
    pub(crate) fn record_compaction_receipt(&mut self, token_usage: &TokenUsage) {
        if let Some(input_tokens) = token_usage.known_input() {
            self.active_context_tokens_before = Some(input_tokens);
        }
        if let Some(output_tokens) = token_usage.known_output() {
            self.compaction_summary_tokens = Some(output_tokens);
        }
        if let Some(cached_input_tokens) = token_usage.known_cached_input() {
            self.cached_input_tokens = Some(cached_input_tokens);
        }
    }
}

impl CompactionAnalyticsAttempt {
    pub(crate) async fn begin(
        sess: &Session,
        turn_context: &TurnContext,
        trigger: CompactionTrigger,
        reason: CompactionReason,
        phase: CompactionPhase,
    ) -> Self {
        let timing_guard = turn_context
            .turn_timing_state
            .begin_local_phase(crate::turn_timing::TurnLocalPhase::Compaction);
        let active_context_tokens_before = sess.get_total_token_usage().await;
        Self {
            _timing_guard: timing_guard,
            thread_id: sess.thread_id.to_string(),
            turn_id: turn_context.sub_id.clone(),
            trigger,
            reason,
            phase,
            active_context_tokens_before,
            started_at: now_unix_seconds(),
            start_instant: Instant::now(),
        }
    }

    pub(crate) async fn track(
        self,
        sess: &Session,
        status: CompactionStatus,
        codex_error: Option<&CodexErr>,
        details: CompactionAnalyticsDetails,
    ) {
        let CompactionAnalyticsDetails {
            active_context_tokens_before,
            retained_image_count,
            compaction_summary_tokens,
            cached_input_tokens,
        } = details;
        let active_context_tokens_before =
            active_context_tokens_before.unwrap_or(self.active_context_tokens_before);
        let active_context_tokens_after = sess.get_total_token_usage().await;
        sess.services
            .analytics_events_client
            .track_compaction(CodexCompactionEvent {
                thread_id: self.thread_id,
                turn_id: self.turn_id,
                trigger: self.trigger,
                reason: self.reason,
                phase: self.phase,
                status,
                codex_error_kind: codex_error.map(Into::into),
                codex_error_http_status_code: codex_error
                    .and_then(CodexErr::http_status_code_value),
                active_context_tokens_before,
                active_context_tokens_after,
                retained_image_count,
                compaction_summary_tokens,
                cached_input_tokens,
                started_at: self.started_at,
                completed_at: now_unix_seconds(),
                duration_ms: Some(
                    u64::try_from(self.start_instant.elapsed().as_millis()).unwrap_or(u64::MAX),
                ),
            });
    }
}

pub(crate) fn compaction_status_from_result<T>(result: &CodexResult<T>) -> CompactionStatus {
    match result {
        Ok(_) => CompactionStatus::Completed,
        Err(CodexErr::Interrupted | CodexErr::TurnAborted) => CompactionStatus::Interrupted,
        Err(_) => CompactionStatus::Failed,
    }
}

const TASK_COMPACT_METRIC: &str = "codex.task.compact";

pub(crate) fn emit_compact_metric(
    session_telemetry: &SessionTelemetry,
    manual: bool,
) {
    session_telemetry.counter(
        TASK_COMPACT_METRIC,
        /*inc*/ 1,
        &[("type", "remote_v2"), ("manual", bool_tag(manual))],
    );
}

fn bool_tag(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}
