//! Compose the effective request policy and deliver changes to sampling notices.

use super::answer_delivery::NoProseAuthorization;
use super::generation_budget::ForcedTerminalReason;
use super::generation_budget::LogicalGenerationBudget;
use super::generation_budget::MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS;

use std::sync::Arc;
use std::sync::Mutex;

use codex_context_fragments::RenderedContextFragment;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use crate::context::mcp_catalog_notice::MCP_DISCOVERY_COMPLETE_NOTICE;
use crate::context::mcp_catalog_notice::mcp_catalog_incomplete_notice;
use crate::session::session::Session;
use crate::session::step_context::McpToolSnapshot;
use crate::session::turn_context::TurnContext;
use crate::tools::ToolRouter;

enum RequestPolicySource {
    Live(Arc<str>),
    Prepared(Arc<BaseInstructions>),
}

impl RequestPolicySource {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Live(left), Self::Live(right)) => Arc::ptr_eq(left, right),
            (Self::Prepared(left), Self::Prepared(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    fn text(&self) -> &str {
        match self {
            Self::Live(text) => text,
            Self::Prepared(base) => &base.text,
        }
    }
}

struct ComposedRequestPolicy {
    source: RequestPolicySource,
    allow_no_prose: bool,
    instructions: Arc<BaseInstructions>,
}

#[derive(Default)]
struct RequestPolicyCache(Mutex<Option<ComposedRequestPolicy>>);

pub(super) fn no_prose_authorized(turn: &TurnContext) -> bool {
    turn.final_output_json_schema.is_none()
        && turn.extension_data.get::<NoProseAuthorization>().is_some()
}

/// Refresh the default policy for normal sampling and compaction alike. Explicit
/// overrides and authored catalog policies retain their replacement semantics.
pub(crate) async fn validation_mode_base_instructions(turn: &TurnContext) -> Arc<BaseInstructions> {
    request_policy(turn).await.0
}

pub(super) async fn request_policy(turn: &TurnContext) -> (Arc<BaseInstructions>, Option<&'static str>) {
    let (source, embedded_policy_source) = if !turn.model_info.uses_default_base_instructions {
        (RequestPolicySource::Prepared(Arc::clone(&turn.base_instructions)), None)
    } else if let Some((text, policy)) =
        codex_protocol::models::embedded_base_policy_if_not_overridden()
    {
        (RequestPolicySource::Live(text), policy)
    } else {
        match tokio::task::spawn_blocking(codex_protocol::models::default_base_policy_shared).await {
            Ok((text, policy)) => (RequestPolicySource::Live(text), policy),
            Err(error) => {
                tracing::warn!(target: "codex_core::session::turn", %error, "retaining prepared default instructions after reload worker failure");
                (RequestPolicySource::Prepared(Arc::clone(&turn.base_instructions)), None)
            }
        }
    };
    let allow_no_prose = no_prose_authorized(turn);
    let cache = turn.extension_data.get_or_init(RequestPolicyCache::default);
    let mut entry = cache.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = entry.as_ref()
        && entry.allow_no_prose == allow_no_prose
        && entry.source.matches(&source)
    {
        return (Arc::clone(&entry.instructions), embedded_policy_source);
    }

    // Each request uses the policy it just observed. The single-entry cache
    // only avoids combining unchanged text and overlays again; it does not
    // participate in observing the file or deciding current turn authority.
    const POLICY_OVERLAY: &str = concat!(
        "\n\n<validation_mode>\n",
        "Full .5 is the only validation policy. ",
        "Compile checks and other task-authorized operations are allowed. ",
        "Tests and test suites must not be run, and authoring test code is forbidden in every language. ",
        "Byte-for-byte preservation of independently verified, pinned upstream source is not test authorship; keep its existing tests and templates unchanged and do not run them. ",
        "Non-compilation checks are allowed. ",
        "Builds, formatting, editing, and benchmarks remain allowed unless they execute a prohibited workload. ",
        "Preserve permissions and built-in safeguards.\n",
        "Follow the base instructions for validation authorization, retry, evidence, and completion rules.\n",
        "There is no validation attempt cap. ",
        "Explicit user restrictions still apply. ",
        "Consume already-running work through its owner without launching duplicates.\n",
        "</validation_mode>\n",
        "\n<task_authorization>\n",
        "A planning-only or read-only request authorizes analysis and reporting, not implementation or workspace edits. ",
        "Authorized implementation does not require a mode switch. ",
        "For a material decision only the user can make, use request_user_input if available and its choices fit; otherwise ask one concise question.\n",
        "</task_authorization>",
    );
    const ANSWER_DELIVERY: &str = concat!(
        "\n\n<answer_delivery>\n",
        "The original turn/start request explicitly permits completion without prose. ",
        "After completing all required work, you may declare that disposition with an exactly empty completed final_answer message, not an absent final item, commentary, or an interrupted response. ",
        "This permission does not waive completion hooks or a truthful blocker. ",
        "Later accepted input revokes this permission.\n",
        "</answer_delivery>",
    );
    let answer_delivery = if allow_no_prose { ANSWER_DELIVERY } else { "" };
    let mut text = String::with_capacity(
        source.text().len() + POLICY_OVERLAY.len() + answer_delivery.len(),
    );
    text.push_str(source.text());
    text.push_str(POLICY_OVERLAY);
    text.push_str(answer_delivery);
    let instructions = Arc::new(BaseInstructions { text });
    *entry = Some(ComposedRequestPolicy {
        source,
        allow_no_prose,
        instructions: Arc::clone(&instructions),
    });
    (instructions, embedded_policy_source)
}

pub(super) fn developer_message(text: String) -> ResponseItem {
    ContextualUserFragment::into(RenderedContextFragment::new("developer", text))
}

/// Record steering diagnostics only after publication. Callers own cadence
/// and keep conditional commits with their input and cancellation fences.
pub(super) async fn record_developer_steering(
    sess: &Session,
    turn: &TurnContext,
    kind: &'static str,
    text: String,
) -> std::io::Result<()> {
    sess.record_conversation_items(turn, &[developer_message(text)]).await?;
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

/// Rough text capacity illustration, not a measured token or timing model.
const SCOPE_ESTIMATE_BYTES_PER_TOKEN: i64 = 4;

/// Spawned agents always need their host-enforced budget, regardless of wording.
fn spawned_agent_context_budget_notice(turn: &TurnContext, events: u32, remaining: u32) -> String {
    let mut notice = String::from(concat!(
        "Before committing to an exhaustive review or full-read request, use the known file count, byte volume, and tool throughput to assess whether the requested coverage is feasible. ",
        "Estimated total volume is a batching or splitting signal, not evidence that the current counted context budget is exhausted.",
    ));
    if let Some(limit) = turn
        .model_info
        .auto_compact_token_limit()
        .or_else(|| turn.model_context_window())
        .filter(|limit| *limit > 0)
    {
        // Illustrate a reserve for instructions, history, and output. This is
        // not current headroom or a prediction of the number of compactions.
        let inline_bytes = i128::from(limit) * 3 / 4 * i128::from(SCOPE_ESTIMATE_BYTES_PER_TOKEN);
        let megabytes = inline_bytes as f64 / 1_000_000.0;
        notice.push_str(&format!(
            " Rough inline capacity illustration, not a timing estimate: at about {SCOPE_ESTIMATE_BYTES_PER_TOKEN} bytes per token, ~{megabytes:.1} MB uses three quarters of this model's compaction/context limit. \
            Actual headroom depends on existing context and how tool output is projected."
        ));
    } else {
        notice.push_str(
            " The model context limit is unknown; no inline capacity estimate is available.",
        );
    }
    notice.push_str(
        " Context pressure may be relieved by retiring exactly recoverable consumed output or by remote compaction on the current model, which can lose detail.",
    );
    notice.push_str(&format!(
        " Authoritative counted events this turn: {events}/{MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS}; remaining: {remaining}. \
        Routine exact retirement is uncounted regardless of its trigger; only remote compaction counts. \
        Required next action: {}.",
        if remaining == 0 { "tool-free partial handback to the parent" } else { "continue the assigned scope within the remaining allowance" },
    ));
    notice.push_str(&format!(
        " As a spawned agent, cover exactly the files or ranges your assignment names and never silently substitute a sample. \
        Your context budget is {MAX_SUBAGENT_CONTEXT_PRESSURE_EVENTS} counted context-pressure events per turn: when the assigned scope needs more, stop at the budget and report what you read with the unread files or byte ranges listed, so the parent can split the remaining work. \
        Report unfinished coverage in the final answer."
    ));
    notice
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
            interactive: !turn.session_source.is_non_root_agent()
                && turn.supports_interactive_user_input()
                && turn.final_output_json_schema.is_none()
                && !no_prose_authorized(turn),
        },
    );
    if notices.is_empty() {
        return Ok(());
    }
    let mut text = notices.iter().map(|notice| notice.text()).collect::<Vec<_>>().join("\n");
    if notices.contains(&Notice::UserSteering) {
        if let Some(plan) = prior {
            text.push_str(&format!(
                "\nOpen checklist revision {}: {} unresolved, {} stale check bindings. Reconcile with the accepted input, not the superseded decision.",
                plan.revision, plan.obligations.unresolved.len(), plan.stale_validation_ids.len(),
            ));
        }
        let pending = execution.pending_command_process_ids();
        if !pending.is_empty() {
            text.push_str(&format!(
                "\n{} pending collections (first process IDs: {:?}). Keep the original owners; a pending collection does not establish a live process.",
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
    let mut item = developer_message(text);
    item.set_id(Some(codex_protocol::ResponseItemId::new("msg_turn_advice")));
    sess.record_conversation_items(turn, &[item]).await?;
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
    forced_terminal: Option<ForcedTerminalReason>,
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
        && let Some(revision) = plan.host_pin_revision()
    {
        let history = sess.clone_history().await;
        let marker = crate::plan_store::PlanSamplingRevision::HOST_PIN_MARKER;
        let opening = format!("<{marker}>");
        let already_visible = latest_context_notice(history.raw_items(), &opening)
            .and_then(|notice| notice.lines().nth(1))
            .and_then(|line| line.strip_prefix("revision=")) == Some(revision);
        if !already_visible
            && let Some(receipt) = plan.host_pin_receipt(history.raw_items())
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
    if let Some((events, remaining)) = budget.subagent_context_pressure(turn) {
        record_context_notice_if_changed(
            sess,
            turn,
            "exhaustive_scope_feasibility",
            ContextNoticeUpdate::Upsert(&spawned_agent_context_budget_notice(turn, events, remaining)),
        )
        .await?;
    }
    if mcp_snapshot.temporarily_unavailable {
        record_context_notice_if_changed(
            sess,
            turn,
            MCP_CATALOG_NOTICE,
            ContextNoticeUpdate::Upsert(concat!(
                "The MCP tool catalog was temporarily unavailable when this notice was recorded. ",
                "This does not mean no MCP tools are configured and is not evidence of availability on later requests. ",
                "Continue independent local work; if needed, retry discovery on a subsequent step or report the unavailable capability.",
            )),
        )
        .await?;
    }
    if let Some(reason) = forced_terminal {
        let directive = reason.directive();
        record_context_notice_if_changed(
            sess,
            turn,
            "forced_terminal_notice",
            ContextNoticeUpdate::Upsert(&format!("Applies only to the final synthesis in turn {}. Later user input may resume work.\n{directive}", turn.sub_id)),
        ).await?;
    }
    Ok(())
}
