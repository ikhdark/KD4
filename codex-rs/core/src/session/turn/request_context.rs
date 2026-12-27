//! Compose the effective request policy and deliver changes to sampling notices.

use super::generation_budget::LogicalGenerationAdmission;
use super::generation_budget::LogicalGenerationBudget;
use super::generation_budget::MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS;
use super::generation_budget::WORKER_HANDOFF_DIRECTIVE;

use codex_context_fragments::RenderedContextFragment;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::mcp_catalog_notice::MCP_DISCOVERY_COMPLETE_NOTICE;
use crate::context::mcp_catalog_notice::mcp_catalog_incomplete_notice;
use crate::session::session::Session;
use crate::session::step_context::McpToolSnapshot;
use crate::session::turn_context::TurnContext;
use crate::tools::ToolRouter;
use codex_conversation::context_manager::TURN_ADVICE_ITEM_ID_BASE;

const RECONCILE_OPEN_CHECKLIST: &str =
    "Reconcile with the accepted input, not the superseded decision.";
const PENDING_COLLECTIONS_OWNERSHIP: &str =
    "Keep the original owners; a pending collection does not establish a live process.";
const MCP_CATALOG_UNAVAILABLE: &str = concat!(
    "The MCP tool catalog was temporarily unavailable when this notice was recorded. ",
    "This does not mean no MCP tools are configured and is not evidence of availability on later requests. ",
    "Continue permitted independent work. ",
    "If the missing capability is required, use an authorized alternative or retry discovery when it can resolve the gap. ",
    "If neither can finish the affected work, report that work as blocked.",
);

pub(super) fn developer_message(text: String) -> ResponseItem {
    ContextualUserFragment::into(RenderedContextFragment::new("developer", text))
}

fn turn_advice(text: String) -> ResponseItem {
    let mut item = developer_message(text);
    item.set_id(Some(codex_protocol::ResponseItemId::new(TURN_ADVICE_ITEM_ID_BASE)));
    item
}

/// Record steering diagnostics only after publication. Callers own cadence
/// and keep conditional commits with their input and cancellation fences.
pub(super) async fn record_developer_steering(
    sess: &Session,
    turn: &TurnContext,
    kind: &'static str,
    text: String,
) -> std::io::Result<()> {
    sess.record_conversation_items(turn, &[turn_advice(text)]).await?;
    sess.note_steering(turn, "developer_message", kind).await;
    Ok(())
}

const TOOL_SEARCH_SOURCES: &str = "tool_search_sources";
const MCP_CATALOG_AVAILABILITY: &str = "mcp_catalog_availability";
const MCP_CATALOG_NOTICE: &str = "mcp_catalog_notice";

pub(super) enum ContextNoticeUpdate<'a> {
    Upsert(&'a str),
    /// Record nothing if no matching notice was previously delivered.
    Supersede(&'a str),
}

/// Initial sampling and authoritative retries publish the finalized router's
/// sources before taking their respective history snapshots.
pub(super) async fn record_tool_search_sources(
    sess: &Session,
    turn: &TurnContext,
    router: &ToolRouter,
) -> CodexResult<()> {
    record_context_notice_if_changed(
        sess,
        turn,
        TOOL_SEARCH_SOURCES,
        ContextNoticeUpdate::Upsert(router.tool_search_sources()),
    )
    .await
}

async fn record_context_notice_if_changed(
    sess: &Session,
    turn: &TurnContext,
    marker: &str,
    update: ContextNoticeUpdate<'_>,
) -> CodexResult<()> {
    if turn.session_source.is_non_root_agent()
        && matches!(marker, TOOL_SEARCH_SOURCES | MCP_CATALOG_AVAILABILITY | MCP_CATALOG_NOTICE)
    {
        return Ok(());
    }
    let history = sess.clone_history().await;
    let Some(item) = context_notice_item_if_changed(history.raw_items(), marker, update) else {
        return Ok(());
    };
    // The notice is owned; don't pin the canonical history during the append.
    drop(history);
    sess.record_conversation_items(turn, &[item]).await?;
    Ok(())
}

fn latest_context_notice<'a>(history: &'a [ResponseItem], opening: &str) -> Option<&'a String> {
    history
        .iter()
        .rev()
        .find_map(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "developer" => {
                content.iter().find_map(|content| match content {
                    ContentItem::InputText { text } if text.starts_with(opening) => Some(text),
                    _ => None,
                })
            }
            _ => None,
        })
}

/// Build the same notice for pure planning without recording an unaccepted plan in history.
pub(super) fn context_notice_item_if_changed(
    history: &[ResponseItem],
    marker: &str,
    update: ContextNoticeUpdate<'_>,
) -> Option<ResponseItem> {
    let opening = format!("<{marker}>");
    let previous = latest_context_notice(history, &opening);
    let text = match update {
        ContextNoticeUpdate::Upsert(text) if previous.is_some() || !text.is_empty() => text,
        ContextNoticeUpdate::Supersede(text) if previous.is_some() => text,
        _ => return None,
    };
    let rendered = format!("{opening}\n{text}\n</{marker}>");
    if previous.is_some_and(|previous| {
        previous == &rendered
            || (marker == MCP_CATALOG_AVAILABILITY
                && crate::context::mcp_catalog_notice::same_mcp_catalog_availability(
                    previous, &rendered,
                ))
    }) {
        return None;
    }
    Some(developer_message(rendered))
}

const EXHAUSTIVE_SCOPE_FEASIBILITY: &str = "exhaustive_scope_feasibility";
const WORKER_SCOPE: &str = concat!(
    "Cover the assigned files and ranges, not a sample. ",
    "Follow relevant evidence beyond the named inputs within existing authority. ",
    "At handback, list unread ranges and unfinished work exactly so the parent retains the remainder.",
);
const HANDOFF_TURN: &str = "Applies only to the final synthesis in turn";
const LATER_INPUT: &str = "Later user input may resume work.";
/// Rough text capacity illustration, not a measured token or timing model.
const SCOPE_ESTIMATE_BYTES_PER_TOKEN: i64 = 4;

/// Spawned agents always need their host-enforced budget, regardless of wording.
/// The runtime ends the turn at the limit; the count appears once there is one.
fn spawned_agent_context_budget_notice(turn: &TurnContext, events: u32) -> String {
    // Three quarters of the limit: instructions, history and output need the rest.
    let capacity = turn
        .model_info
        .auto_compact_token_limit()
        .or_else(|| turn.model_context_window())
        .filter(|limit| *limit > 0)
        .map(|limit| {
            let bytes = i128::from(limit) * 3 / 4 * i128::from(SCOPE_ESTIMATE_BYTES_PER_TOKEN);
            format!("about {:.1} MB of text per context window; ", bytes as f64 / 1_000_000.0)
        })
        .unwrap_or_default();
    let used = if events == 0 { String::new() } else { format!(" Compactions so far: {events}.") };
    format!(
        "Context budget: {capacity}at {MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS} compactions this turn you must hand back.{used} {WORKER_SCOPE}"
    )
}

/// Append only at the sampling tail, after late commands settle. Keep advice
/// out of the policy prefix and use the history owner's turn expiry on replay.
pub(super) async fn record_sampling_interventions(
    sess: &Session,
    turn: &TurnContext,
    accepted_input: bool,
    terminal: bool,
    execution: &super::TurnExecutionControl,
) -> CodexResult<()> {
    use codex_verification::intervention::Notice;
    let prior = execution.plan_snapshot().filter(|plan| plan.has_steps
        && !plan.obligations.unresolved.is_empty());
    turn.interventions.pending_work(prior.is_some(), execution.has_pending_command_collections());
    let notices = turn.interventions.take_notices(
        std::time::Instant::now(),
        codex_verification::intervention::Sampling {
            accepted_input,
            terminal,
        },
    );
    if notices.is_empty() {
        return Ok(());
    }
    let mut text = notices.iter().map(|notice| notice.text()).collect::<Vec<_>>().join("\n");
    if notices.contains(&Notice::UserSteering) {
        if let Some(plan) = prior {
            text.push_str(&format!(
                "\nOpen checklist revision {}: {} unresolved, {} stale check bindings. {RECONCILE_OPEN_CHECKLIST}",
                plan.revision, plan.obligations.unresolved.len(), plan.stale_validation_ids.len(),
            ));
        }
        let pending = execution.pending_command_process_ids();
        if !pending.is_empty() {
            text.push_str(&format!(
                "\n{} pending collections (first process IDs: {:?}). {PENDING_COLLECTIONS_OWNERSHIP}",
                pending.len(), &pending[..pending.len().min(8)],
            ));
        }
    }
    if notices.contains(&Notice::TimeRefresh) {
        text.push_str(&format!("\nSampling boundary (UTC): {}.", chrono::Utc::now().to_rfc3339()));
    }
    if notices.contains(&Notice::RapidRefill)
        && let Some(summary) = turn.interventions.refill_summary()
    {
        text.push('\n');
        text.push_str(&summary);
    }
    if notices.contains(&Notice::SlowCommand)
        && let Some(summary) = turn.interventions.slow_summary()
    {
        text.push('\n');
        text.push_str(&summary);
    }
    sess.record_conversation_items(turn, &[turn_advice(text)]).await?;
    for notice in notices {
        sess.note_steering(turn, "developer_message", notice.kind()).await;
    }
    Ok(())
}

pub(super) async fn record_sampling_notices(
    sess: &Session,
    turn: &TurnContext,
    sampled_plan: Option<&crate::plan_store::PlanSamplingRevision>,
    mcp_snapshot: &McpToolSnapshot,
    admission: LogicalGenerationAdmission,
    budget: LogicalGenerationBudget,
) -> CodexResult<()> {
    // Pending discovery is distinct from a failed or cancelled attempt.
    // A timed-out capture cannot supersede an earlier incomplete notice.
    let incomplete = mcp_catalog_incomplete_notice(
        mcp_snapshot.pending_servers.iter().map(String::as_str),
        mcp_snapshot.failed_servers.iter().map(String::as_str),
    );
    let availability = match incomplete.as_deref() {
        Some(notice) => Some(ContextNoticeUpdate::Upsert(notice)),
        None if !mcp_snapshot.temporarily_unavailable => {
            Some(ContextNoticeUpdate::Supersede(MCP_DISCOVERY_COMPLETE_NOTICE))
        }
        None => None,
    };
    if let Some(update) = availability {
        record_context_notice_if_changed(sess, turn, MCP_CATALOG_AVAILABILITY, update).await?;
    }
    // Host plan changes have no tool response. Use the same immutable
    // sampling fence as update_plan; the durable delta remains rollout-only.
    if let Some(plan) = sampled_plan
        && plan.has_host_pins()
    {
        let history = sess.clone_history().await;
        let marker = crate::plan_store::PlanSamplingRevision::HOST_PIN_MARKER;
        if let Some(receipt) = plan.host_pin_receipt(history.raw_items())
            && let Some(item) = context_notice_item_if_changed(
                history.raw_items(), marker, ContextNoticeUpdate::Upsert(&receipt),
            )
        {
            drop(history);
            sess.record_conversation_items(turn, &[item]).await?;
        }
    }
    // Root scope comes from the actual request and configured instructions, not
    // keyword matches in quotations, prohibitions, reports or rejected input.
    if let Some((events, _)) = budget.subagent_context_pressure(turn) {
        record_context_notice_if_changed(
            sess,
            turn,
            EXHAUSTIVE_SCOPE_FEASIBILITY,
            ContextNoticeUpdate::Upsert(&spawned_agent_context_budget_notice(turn, events)),
        )
        .await?;
    }
    if mcp_snapshot.temporarily_unavailable {
        record_context_notice_if_changed(
            sess,
            turn,
            MCP_CATALOG_NOTICE,
            ContextNoticeUpdate::Upsert(MCP_CATALOG_UNAVAILABLE),
        )
        .await?;
    }
    if admission == LogicalGenerationAdmission::WorkerHandoff {
        record_context_notice_if_changed(
            sess,
            turn,
            "forced_terminal_notice",
            ContextNoticeUpdate::Upsert(&format!(
                "{HANDOFF_TURN} {}. {LATER_INPUT}\n{WORKER_HANDOFF_DIRECTIVE}", turn.sub_id,
            )),
        ).await?;
    }
    Ok(())
}
