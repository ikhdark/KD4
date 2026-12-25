//! Owns reporting that a hook started or completed.

use std::time::Duration;

use codex_analytics::HookRunFact;
use codex_analytics::build_track_events_context;
use codex_otel::HOOK_RUN_DURATION_METRIC;
use codex_otel::HOOK_RUN_METRIC;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_protocol::protocol::HookStartedEvent;

use crate::session::paired_lifecycle::StartHookInvocation;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// Keep paired start-hook publication on the same invocation for both events.
/// Other hooks use the ordinary session stream, with the same telemetry.
pub(super) struct HookEvents<'a> {
    sess: &'a Session,
    turn_context: &'a TurnContext,
    start_invocation: Option<StartHookInvocation>,
}

impl<'a> HookEvents<'a> {
    pub(super) async fn start(
        sess: &'a Session,
        turn_context: &'a TurnContext,
        preview_runs: Vec<HookRunSummary>,
        start_invocation: Option<StartHookInvocation>,
    ) -> Self {
        for run in preview_runs {
            let event = HookStartedEvent {
                turn_id: Some(turn_context.sub_id.clone()),
                run,
            };
            if let Some(invocation) = start_invocation {
                sess.emit_scoped_start_hook_started(turn_context, invocation, event)
                    .await;
            } else {
                sess.send_event(turn_context, EventMsg::HookStarted(event)).await;
            }
        }
        Self {
            sess,
            turn_context,
            start_invocation,
        }
    }

    pub(super) async fn complete(self, completed_events: Vec<HookCompletedEvent>) {
        for completed in completed_events {
            emit_hook_completed_metrics(self.turn_context, &completed);
            track_hook_completed_analytics(self.sess, self.turn_context, &completed);
            if let Some(invocation) = self.start_invocation {
                self.sess
                    .emit_scoped_start_hook_completed(self.turn_context, invocation, completed)
                    .await;
            } else {
                self.sess
                    .send_event(self.turn_context, EventMsg::HookCompleted(completed))
                    .await;
            }
        }
    }
}

fn emit_hook_completed_metrics(turn_context: &TurnContext, completed: &HookCompletedEvent) {
    let tags = hook_run_metric_tags(&completed.run);
    turn_context
        .session_telemetry
        .counter(HOOK_RUN_METRIC, /*inc*/ 1, &tags);
    if let Some(duration_ms) = completed.run.duration_ms
        && let Ok(duration_ms) = u64::try_from(duration_ms)
    {
        turn_context.session_telemetry.record_duration(
            HOOK_RUN_DURATION_METRIC,
            Duration::from_millis(duration_ms),
            &tags,
        );
    }
}

fn track_hook_completed_analytics(
    sess: &Session,
    turn_context: &TurnContext,
    completed: &HookCompletedEvent,
) {
    let (tracking, hook) =
        hook_run_analytics_payload(sess.thread_id.to_string(), turn_context, completed);
    sess.services
        .analytics_events_client
        .track_hook_run(tracking, hook);
}

fn hook_run_analytics_payload(
    thread_id: String,
    turn_context: &TurnContext,
    completed: &HookCompletedEvent,
) -> (codex_analytics::TrackEventsContext, HookRunFact) {
    (
        build_track_events_context(
            turn_context.model_info.slug.clone(),
            thread_id,
            completed
                .turn_id
                .clone()
                .unwrap_or_else(|| turn_context.sub_id.clone()),
            turn_context.originator.clone(),
        ),
        HookRunFact {
            event_name: completed.run.event_name,
            hook_source: completed.run.source,
            status: completed.run.status,
        },
    )
}

fn hook_run_metric_tags(run: &HookRunSummary) -> [(&'static str, &'static str); 3] {
    let hook_name = run.event_name.as_pascal_case_label();
    let hook_source = run.source.as_snake_case_label();
    let status = match run.status {
        HookRunStatus::Running => "running",
        HookRunStatus::Completed => "completed",
        HookRunStatus::Failed => "failed",
        HookRunStatus::Blocked => "blocked",
        HookRunStatus::Stopped => "stopped",
    };

    [
        ("hook_name", hook_name),
        ("source", hook_source),
        ("status", status),
    ]
}
