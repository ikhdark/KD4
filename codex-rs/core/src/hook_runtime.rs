mod context;
mod subagent;
pub(crate) use subagent::{lifecycle_hooks, lifecycle_owner};
mod tool_use;

use context::admit_stop_hook_fragments;
use context::record_session_start_additional_contexts;
pub(crate) use context::dedupe_existing_developer_contexts;
pub(crate) use context::post_tool_rejection_context_items;
pub(crate) use context::prepare_additional_context_items;
pub(crate) use context::record_additional_contexts;
pub(crate) use tool_use::PreToolUseHookResult;
pub(crate) use tool_use::run_permission_request_hooks;
pub(crate) use tool_use::run_post_tool_use_hooks;
pub(crate) use tool_use::run_pre_tool_use_hooks;

use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use codex_analytics::CompactionTrigger;
use codex_analytics::HookRunFact;
use codex_analytics::build_track_events_context;
use codex_hooks::ContextInjectingHookOutcome;
use codex_hooks::InterruptRequest;
use codex_hooks::StartHookTarget;
use codex_hooks::StopHookTarget;
use codex_hooks::StopOutcome;
use codex_hooks::SubagentHookContext;
use codex_hooks::UserPromptSubmitRequest;
use codex_otel::HOOK_RUN_DURATION_METRIC;
use codex_otel::HOOK_RUN_METRIC;
use codex_protocol::items::UserMessageItem;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_protocol::protocol::HookStartedEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::WarningEvent;
use codex_thread_store::ReadThreadParams;
use codex_thread_store::ThreadStore;
use tracing::instrument;

use crate::session::TurnInput;
use crate::session::paired_lifecycle::StartHookInvocation;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

#[derive(Default)]
pub(crate) struct HookRuntimeOutcome {
    pub should_stop: bool,
    pub stop_reason: Option<String>,
    pub additional_contexts: Vec<String>,
}

#[derive(Default)]
pub(crate) struct TurnStopHookOutcome {
    pub(crate) stop: StopOutcome,
    /// Names the hooks that reached no decision. It labels the answer, never blocks it.
    pub(crate) failure: Option<String>,
}

/// The hook result already carries the reason. Its text can come from outside
/// the host, so the label only says which configuration to look at.
fn failed_stop_hooks(events: &[HookCompletedEvent]) -> Option<String> {
    let failed = || {
        events
            .iter()
            .map(|event| &event.run)
            .filter(|run| run.status == HookRunStatus::Failed)
    };
    let event = failed().next()?.event_name.as_pascal_case_label();
    let sources = failed()
        .map(|run| run.source_path.display().to_string())
        .collect::<std::collections::BTreeSet<_>>();
    Some(format!(
        "A {event} hook failed and was ignored ({}). See its hook result for the reason.",
        sources.into_iter().collect::<Vec<_>>().join(", ")
    ))
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_pending_session_start_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
) -> bool {
    subagent::bind_parent(sess, turn_context).await;
    while let Some(session_start_source) = sess.take_pending_session_start_source().await {
        // Pending session-start hooks are reused to dispatch thread-spawn subagent
        // starts. Other subagent sessions are internal/system work and do not run
        // start hooks.
        let target = match &turn_context.session_source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { agent_role, .. })
                if matches!(
                    session_start_source,
                    codex_hooks::SessionStartSource::Startup
                ) =>
            {
                let context = subagent_hook_context(sess, agent_role);
                StartHookTarget::SubagentStart {
                    turn_id: turn_context.sub_id.clone(),
                    agent_id: context.agent_id,
                    agent_type: context.agent_type,
                }
            }
            SessionSource::SubAgent(_) => return false,
            _ => StartHookTarget::SessionStart {
                source: session_start_source,
            },
        };
        let parent = lifecycle_owner(turn_context);
        let mut request = codex_hooks::SessionStartRequest {
            session_id: sess.session_id().into(),
            cwd: parent.as_ref().map_or(turn_context, |p| &p.turn).cwd().clone(),
            transcript_path: sess.hook_transcript_path().await,
            model: turn_context.model_info.slug.clone(),
            permission_mode: hook_permission_mode(turn_context),
            target,
        };
        let outcome = if let Some(owner) = parent {
            let hooks = owner.session.hooks();
            if !hooks.has_handler_for(HookEventName::SubagentStart) {
                continue;
            }
            request.transcript_path = owner.session.hook_transcript_path().await;
            request.permission_mode = hook_permission_mode(&owner.turn);
            let child = Arc::clone(sess);
            let turn = Arc::clone(turn_context);
            let result = crate::tools::parallel::run_workspace_hook(
                owner.session, owner.turn, owner.tracker, owner.cancel,
                async move { dispatch_start(&child, &turn, &hooks, request).await },
            ).await;
            match result {
                Ok(outcome) => outcome,
                Err(error) => {
                    sess.send_event(turn_context, EventMsg::Warning(WarningEvent {
                        message: format!("SubagentStart hook owner failed: {error}"),
                    })).await;
                    return true;
                }
            }
        } else {
            dispatch_start(sess, turn_context, &sess.hooks(), request).await
        };
        if outcome.record_session_start_contexts(sess, turn_context).await
        {
            return true;
        }
    }

    false
}

async fn dispatch_start(
    sess: &Arc<Session>, turn: &Arc<TurnContext>, hooks: &codex_hooks::Hooks,
    request: codex_hooks::SessionStartRequest,
) -> HookRuntimeOutcome {
    let preview = hooks.preview_session_start(&request, Some(turn.sub_id.as_str()));
    run_context_injecting_hook(
        sess, turn, preview, Some(turn.paired_lifecycle().start_hook_invocation()),
        hooks.run_session_start(request, Some(turn.sub_id.clone())),
    ).await
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_turn_stop_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    owner_turn: &TurnContext,
    hooks: &codex_hooks::Hooks,
    dispatched_mcp_servers: &HashSet<String>,
    stop_hook_active: bool,
    last_assistant_message: Option<String>,
) -> TurnStopHookOutcome {
    // Matching uses only the target/event identity and run gate; transcript
    // lookup is needed only when at least one command or MCP hook can run.
    let (target, parent_thread_id) = match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            agent_role,
            parent_thread_id,
            ..
        }) => {
            let context = subagent_hook_context(sess, agent_role);
            (
                StopHookTarget::SubagentStop {
                    agent_id: context.agent_id,
                    agent_type: context.agent_type,
                    agent_transcript_path: None,
                },
                Some(*parent_thread_id),
            )
        }
        SessionSource::SubAgent(_) => {
            return TurnStopHookOutcome::default();
        }
        _ => (StopHookTarget::Stop, None),
    };
    let mut request = codex_hooks::StopRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        cwd: owner_turn.cwd().clone(),
        transcript_path: None,
        model: turn_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(owner_turn),
        stop_hook_active,
        last_assistant_message,
        target,
    };
    let preview_runs = hooks.preview_stop(&request, dispatched_mcp_servers);
    if preview_runs.is_empty() {
        return TurnStopHookOutcome::default();
    }
    if let (Some(parent_thread_id), StopHookTarget::SubagentStop { agent_transcript_path, .. }) =
        (parent_thread_id, &mut request.target)
    {
        *agent_transcript_path = sess.hook_transcript_path().await;
        request.transcript_path = match sess.services.thread_store.read_thread(ReadThreadParams {
            thread_id: parent_thread_id,
            include_archived: true,
            include_history: false,
        }).await {
            Ok(thread) => thread.rollout_path,
            Err(error) => {
                tracing::warn!(
                    %parent_thread_id,
                    %error,
                    "failed to resolve parent transcript path for subagent hook"
                );
                None
            }
        };
    } else {
        request.transcript_path = sess.hook_transcript_path().await;
    }
    let events = HookEvents::start(sess, turn_context, preview_runs, None).await;

    let mut outcome = hooks.run_stop(request, dispatched_mcp_servers).await;
    // A sibling's explicit block still stands. A new completion attempt runs
    // every Stop hook again, whether or not this one succeeded.
    let failure = failed_stop_hooks(&outcome.hook_events);
    events.complete(std::mem::take(&mut outcome.hook_events)).await;
    match admit_stop_hook_fragments(
        sess,
        turn_context,
        std::mem::take(&mut outcome.continuation_fragments),
    )
    .await
    {
        Ok(fragments) => outcome.continuation_fragments = fragments,
        Err(()) => {
            // Keep the block, but do not resample with an incomplete set of directives
            // or tell the model to fetch a source that was not retained.
            outcome.block_reason = Some(
                "Required Stop hook feedback could not be retained; recovery is unavailable."
                    .to_string(),
            );
        }
    }
    TurnStopHookOutcome { stop: outcome, failure }
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_turn_interrupt_hooks(sess: &Arc<Session>, turn_context: &Arc<TurnContext>) {
    // User-configured Interrupt hooks describe the root turn lifecycle. Internal
    // and thread-spawned subagent sessions have their own parent-owned terminal
    // lifecycle and must not dispatch a second Interrupt notification.
    if matches!(&turn_context.session_source, SessionSource::SubAgent(_)) {
        return;
    }

    let hooks = sess.hooks();
    let dispatched_mcp_servers = turn_context.dispatched_mcp_servers();
    let preview_runs = hooks.preview_interrupt(
        sess.session_id().into(),
        &turn_context.sub_id,
        &dispatched_mcp_servers,
    );
    if preview_runs.is_empty() {
        return;
    }

    let request = InterruptRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        cwd: turn_context.cwd().clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(turn_context),
    };

    // Interrupt hooks may inspect the transcript, so make the durable history
    // written by terminal preparation visible before the process starts.
    if let Err(error) = sess.flush_rollout().await {
        tracing::warn!(
            turn_id = %turn_context.sub_id,
            %error,
            "failed to flush rollout before Interrupt hooks"
        );
    }

    let events = HookEvents::start(sess, turn_context, preview_runs, None).await;
    let outcome = hooks.run_interrupt(request, &dispatched_mcp_servers).await;
    events.complete(outcome.hook_events).await;
}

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

pub(crate) async fn inspect_pending_input(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    pending_input_item: &TurnInput,
) -> HookRuntimeOutcome {
    match pending_input_item {
        TurnInput::UserInput { content, identity, .. } => {
            let hooks = sess.hooks();
            if !hooks.has_handler_for(HookEventName::UserPromptSubmit) {
                return HookRuntimeOutcome::default();
            }
            let request = UserPromptSubmitRequest {
                session_id: sess.session_id().into(),
                turn_id: turn_context.sub_id.clone(),
                subagent: thread_spawn_subagent_hook_context(sess, turn_context),
                cwd: turn_context.cwd().clone(),
                transcript_path: sess.hook_transcript_path().await,
                model: turn_context.model_info.slug.clone(),
                permission_mode: hook_permission_mode(turn_context),
                prompt: UserMessageItem::new(content).message(),
            };
            let preview_runs = hooks.preview_user_prompt_submit(&request);
            run_context_injecting_hook(
                sess,
                turn_context,
                preview_runs,
                /*start_hook_invocation*/ None,
                async {
                    let mut outcome = hooks.run_user_prompt_submit(request).await;
                    for event in &mut outcome.hook_events {
                        event.run.client_user_message_id = identity.client_id().map(str::to_owned);
                    }
                    outcome
                },
            )
            .await
        }
        TurnInput::ResponseItem(_)
        | TurnInput::AdditionalContext { .. }
        | TurnInput::InternalResponseItem(_)
        | TurnInput::InterAgentCommunication(_) => HookRuntimeOutcome::default(),
    }
}

async fn run_context_injecting_hook<Fut>(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    preview_runs: Vec<HookRunSummary>,
    start_hook_invocation: Option<StartHookInvocation>,
    outcome_future: Fut,
) -> HookRuntimeOutcome
where
    Fut: Future<Output = ContextInjectingHookOutcome>,
{
    let events =
        HookEvents::start(sess, turn_context, preview_runs, start_hook_invocation).await;

    let ContextInjectingHookOutcome {
        hook_events,
        should_stop,
        stop_reason,
        additional_contexts,
    } = outcome_future.await;
    events.complete(hook_events).await;
    HookRuntimeOutcome {
        should_stop,
        stop_reason,
        additional_contexts,
    }
}

impl HookRuntimeOutcome {
    async fn record_session_start_contexts(
        self,
        sess: &Arc<Session>,
        turn_context: &Arc<TurnContext>,
    ) -> bool {
        if let Err(error) =
            record_session_start_additional_contexts(sess, turn_context, self.additional_contexts)
                .await
        {
            sess.send_event(
                turn_context,
                EventMsg::Error(codex_protocol::protocol::ErrorEvent {
                    message: format!("Could not record SessionStart hook context: {error}"),
                    codex_error_info: None,
                }),
            )
            .await;
            return true;
        }

        if self.should_stop {
            emit_hook_stop_reason(
                sess,
                turn_context,
                HookEventName::SessionStart.as_pascal_case_label(),
                self.stop_reason.as_deref(),
            )
            .await;
        }

        self.should_stop
    }
}

fn hook_reason_or_default(reason: Option<&str>) -> &str {
    reason
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or("no reason was provided by the hook")
}

pub(crate) async fn emit_hook_stop_reason(
    sess: &Session,
    turn_context: &TurnContext,
    hook_name: &str,
    stop_reason: Option<&str>,
) {
    let stop_reason = hook_reason_or_default(stop_reason);
    sess.send_event(
        turn_context,
        EventMsg::Warning(WarningEvent {
            message: format!("{hook_name} hook stopped the operation: {stop_reason}"),
        }),
    )
    .await;
}

/// Keep paired start-hook publication on the same invocation for both events.
/// Other hooks use the ordinary session stream, with the same telemetry.
struct HookEvents<'a> {
    sess: &'a Session,
    turn_context: &'a TurnContext,
    start_invocation: Option<StartHookInvocation>,
}

impl<'a> HookEvents<'a> {
    async fn start(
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

    async fn complete(self, completed_events: Vec<HookCompletedEvent>) {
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

fn hook_permission_mode(turn_context: &TurnContext) -> String {
    match turn_context.approval_policy.value() {
        AskForApproval::Never => "bypassPermissions",
        AskForApproval::UnlessTrusted | AskForApproval::OnRequest | AskForApproval::Granular(_) => {
            "default"
        }
    }
    .to_string()
}

fn thread_spawn_subagent_hook_context(
    sess: &Arc<Session>,
    turn_context: &TurnContext,
) -> Option<SubagentHookContext> {
    match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { agent_role, .. }) => {
            Some(subagent_hook_context(sess, agent_role))
        }
        _ => None,
    }
}

fn subagent_hook_context(sess: &Arc<Session>, agent_role: &Option<String>) -> SubagentHookContext {
    SubagentHookContext {
        agent_id: sess.thread_id().to_string(),
        // Preserve the hook wire value for untyped agents and historical metadata on resume.
        agent_type: agent_role.clone().unwrap_or_else(|| "default".to_string()),
    }
}

fn compaction_trigger_label(value: CompactionTrigger) -> &'static str {
    match value {
        CompactionTrigger::Manual => "manual",
        CompactionTrigger::Auto => "auto",
    }
}
