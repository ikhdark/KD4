//! Owns the hooks that run around a compaction.

use std::future::Future;
use std::sync::Arc;

use codex_analytics::CompactionTrigger;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookRunSummary;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use super::emit_hook_stop_reason;
use super::events::HookEvents;
use super::thread_spawn_subagent_hook_context;

pub(crate) async fn run_pre_compact_hook_gate(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    trigger: CompactionTrigger,
) -> bool {
    let request = codex_hooks::PreCompactRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: turn_context.cwd().clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        trigger: compaction_trigger_label(trigger).to_string(),
    };
    let hooks = sess.hooks();
    run_compact_hook_gate(
        sess,
        turn_context,
        HookEventName::PreCompact,
        hooks.preview_pre_compact(&request),
        hooks.run_pre_compact(request),
    )
    .await
}

pub(crate) async fn run_post_compact_hook_gate(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    trigger: CompactionTrigger,
) -> bool {
    let request = codex_hooks::PostCompactRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: turn_context.cwd().clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        trigger: compaction_trigger_label(trigger).to_string(),
    };
    let hooks = sess.hooks();
    run_compact_hook_gate(
        sess,
        turn_context,
        HookEventName::PostCompact,
        hooks.preview_post_compact(&request),
        hooks.run_post_compact(request),
    )
    .await
}

async fn run_compact_hook_gate(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    event: HookEventName,
    preview_runs: Vec<HookRunSummary>,
    outcome_future: impl Future<Output = codex_hooks::StatelessHookOutcome>,
) -> bool {
    let events = HookEvents::start(sess, turn_context, preview_runs, None).await;
    let outcome = outcome_future.await;
    events.complete(outcome.hook_events).await;
    if outcome.should_stop {
        emit_hook_stop_reason(
            sess,
            turn_context,
            event.as_pascal_case_label(),
            outcome.stop_reason.as_deref(),
        )
        .await;
    }
    outcome.should_stop
}

fn compaction_trigger_label(value: CompactionTrigger) -> &'static str {
    match value {
        CompactionTrigger::Manual => "manual",
        CompactionTrigger::Auto => "auto",
    }
}
