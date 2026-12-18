//! Validate the reviewer wire response and forward events under the parent turn.

use std::collections::HashSet;

use codex_prompts::IncompleteReviewStatus;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::TurnItem;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ItemCompletedEvent;
use codex_protocol::protocol::ReviewCodeLocation;
use codex_protocol::protocol::ReviewFinding;
use codex_protocol::protocol::ReviewLineRange;
use codex_protocol::protocol::ReviewOutputEvent;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

use super::BlockedReviewResponse;
use super::ReviewOutcome;
use super::ReviewTask;
use super::review_recovery_excerpt;

// Enforce the exact model-facing schema without tightening the public wire
// types used to deserialize previously saved reviews.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, remote = "ReviewOutputEvent")]
struct CompletedReviewResponse {
    #[serde(deserialize_with = "deserialize_review_findings")]
    findings: Vec<ReviewFinding>,
    overall_correctness: String,
    overall_explanation: String,
    overall_confidence_score: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, remote = "ReviewFinding")]
struct StrictReviewFinding {
    title: String,
    body: String,
    confidence_score: f32,
    priority: i32,
    #[serde(with = "StrictReviewLocation")]
    code_location: ReviewCodeLocation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, remote = "ReviewCodeLocation")]
struct StrictReviewLocation {
    absolute_file_path: std::path::PathBuf,
    #[serde(with = "StrictReviewLineRange")]
    line_range: ReviewLineRange,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, remote = "ReviewLineRange")]
struct StrictReviewLineRange {
    start: u32,
    end: u32,
}

fn deserialize_review_findings<'de, D>(deserializer: D) -> Result<Vec<ReviewFinding>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct ExactFinding(#[serde(with = "StrictReviewFinding")] ReviewFinding);

    Vec::<ExactFinding>::deserialize(deserializer)
        .map(|findings| findings.into_iter().map(|ExactFinding(finding)| finding).collect())
}

pub(super) async fn process_review_events(
    session: &Session,
    ctx: &TurnContext,
    receiver: async_channel::Receiver<Event>,
    task: &ReviewTask,
    cancellation_token: &CancellationToken,
) -> Option<ReviewOutcome> {
    let mut prev_agent_message: Option<(ItemCompletedEvent, String)> = None;
    let mut forwarded_terminal_error = None;
    loop {
        let event = tokio::select! {
            biased;
            () = cancellation_token.cancelled() => return None,
            result = receiver.recv() => match result {
                Ok(event) => event,
                Err(_) => break,
            },
        };
        match event.msg {
            EventMsg::ItemCompleted(message)
                if matches!(&message.item, TurnItem::AgentMessage(item) if item.interruption.is_none()) =>
            {
                let TurnItem::AgentMessage(item) = &message.item else {
                    unreachable!()
                };
                let text: String = item.content.iter().map(|part| match part {
                    AgentMessageContent::Text { text } => text.as_str(),
                }).collect();
                {
                    let mut state = task.state();
                    // A previous completed message is not the review verdict.
                    if let Some(update) = prev_agent_message.as_ref()
                        .and_then(|(_, previous)| review_recovery_excerpt(previous))
                    {
                        state.progress.update = Some(update);
                    }
                    state.progress.record_message(&text, item.phase.as_ref());
                }
                if let Some((previous, _)) = prev_agent_message.replace((message, text)) {
                    let mut event = EventMsg::ItemCompleted(previous);
                    reparent_review_event(&mut event, session.thread_id, &ctx.sub_id);
                    if let EventMsg::ItemCompleted(completed) = event {
                        session.emit_turn_item_started(ctx, &completed.item).await;
                        session.emit_turn_item_completed(ctx, completed.item).await;
                    }
                }
            }
            // A review verdict is exposed only through the structured result.
            EventMsg::ItemStarted(codex_protocol::protocol::ItemStartedEvent {
                item: TurnItem::AgentMessage(_),
                ..
            })
            | EventMsg::ItemCompleted(ItemCompletedEvent {
                item: TurnItem::AgentMessage(_),
                ..
            })
            | EventMsg::AgentMessageContentDelta(AgentMessageContentDeltaEvent { .. }) => {}
            // The parent review task owns the visible turn lifecycle. Forwarding the
            // delegate's start would expose two `TurnStarted` events for one review turn.
            EventMsg::TurnStarted(_) => {}
            // The reviewer's OwnTask ledger is not a parent plan update. In
            // particular, persisting it here would replace parent scope on resume.
            EventMsg::PlanUpdate(_) => {}
            EventMsg::Error(error) => {
                if error.affects_turn_status() {
                    forwarded_terminal_error = Some(error.clone());
                }
                session.send_event(ctx, EventMsg::Error(error)).await;
            }
            EventMsg::TurnComplete(task_complete) => {
                let candidate = task_complete.last_agent_message.as_deref();
                if let Some(error) = task_complete.error {
                    if let Some(excerpt) = candidate.and_then(review_recovery_excerpt) {
                        task.state().progress.unvalidated_output = Some(excerpt);
                    }
                    let reason = error.message.clone();
                    // Keep forwarding the original, typed error once.
                    if forwarded_terminal_error.as_ref() != Some(&error) {
                        session.send_event(ctx, EventMsg::Error(error)).await;
                    }
                    return Some(review_failed(reason, /*emit_diagnostic*/ false));
                }
                let outcome = match candidate.map(parse_model_review_response) {
                    Some(ModelReviewResponse::Completed(output)) => ReviewOutcome::Completed(output),
                    Some(ModelReviewResponse::Blocked(output)) => {
                        task.state().progress.unvalidated_output = None;
                        ReviewOutcome::Blocked(output)
                    }
                    Some(ModelReviewResponse::Invalid) | None => {
                        if let Some(excerpt) = candidate.and_then(review_recovery_excerpt) {
                            task.state().progress.unvalidated_output = Some(excerpt);
                        }
                        let reason = if candidate.is_some_and(|text| !text.trim().is_empty()) {
                            "The reviewer returned text that did not match the review result schema."
                        } else {
                            "The reviewer did not return a structured result."
                        };
                        ReviewOutcome::Incomplete {
                            status: IncompleteReviewStatus::Invalid,
                            reason: reason.to_owned(),
                            required_action: "Check any retained excerpts against the requested source and obtain a valid result for the unresolved review.",
                            emit_diagnostic: true,
                        }
                    }
                };
                return Some(outcome);
            }
            EventMsg::TurnAborted(aborted) => {
                // A delegate interruption is not a parent/user cancellation.
                let outcome = forwarded_terminal_error.map_or_else(
                    || ReviewOutcome::after_abort(&aborted.reason, /*parent_abort*/ false),
                    |error| review_failed(error.message, /*emit_diagnostic*/ false),
                );
                return Some(outcome);
            }
            mut other => {
                reparent_review_event(&mut other, session.thread_id, &ctx.sub_id);
                session.send_event(ctx, other).await;
            }
        }
    }
    Some(match forwarded_terminal_error {
        Some(error) => review_failed(error.message, /*emit_diagnostic*/ false),
        None => ReviewOutcome::Incomplete {
            status: IncompleteReviewStatus::Interrupted,
            reason: "The reviewer event stream closed without a terminal result.".to_owned(),
            required_action: "Check for a reviewer disconnect or failure before resuming the remaining review.",
            emit_diagnostic: true,
        },
    })
}

fn review_failed(reason: String, emit_diagnostic: bool) -> ReviewOutcome {
    ReviewOutcome::Incomplete {
        status: IncompleteReviewStatus::Failed,
        reason,
        required_action: "Resolve the reported reviewer error before resuming the remaining review.",
        emit_diagnostic,
    }
}

// The parent owns the only announced lifecycle. Namespace provider IDs and
// normalize every surfaced payload owner to that parent lifecycle.
fn reparent_review_event(event: &mut EventMsg, thread_id: codex_protocol::ThreadId, turn_id: &str) {
    match event {
        EventMsg::ItemStarted(event) => {
            event.thread_id = thread_id;
            event.turn_id = turn_id.to_string();
            namespace_review_item(&mut event.item, turn_id);
        }
        EventMsg::ItemCompleted(event) => {
            event.thread_id = thread_id;
            event.turn_id = turn_id.to_string();
            namespace_review_item(&mut event.item, turn_id);
        }
        EventMsg::ReasoningContentDelta(event) => {
            event.thread_id = thread_id.to_string();
            event.turn_id = turn_id.to_string();
            event.item_id = format!("review-{turn_id}:{}", event.item_id);
        }
        EventMsg::ReasoningRawContentDelta(event) => {
            event.thread_id = thread_id.to_string();
            event.turn_id = turn_id.to_string();
            event.item_id = format!("review-{turn_id}:{}", event.item_id);
        }
        EventMsg::AgentReasoningSectionBreak(event) => {
            event.item_id = format!("review-{turn_id}:{}", event.item_id)
        }
        EventMsg::ExecCommandOutputDelta(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id)
        }
        EventMsg::TerminalInteraction(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id)
        }
        EventMsg::McpToolCallProgress(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id)
        }
        EventMsg::PatchApplyUpdated(event) => {
            event.call_id = format!("review-{turn_id}:{}", event.call_id);
        }
        EventMsg::TurnPhaseChanged(event) => event.turn_id = turn_id.to_string(),
        _ => {}
    }
}

fn namespace_review_item(item: &mut TurnItem, turn_id: &str) {
    macro_rules! namespace {
        ($item:ident) => {
            $item.id = format!("review-{turn_id}:{}", $item.id)
        };
    }
    match item {
        TurnItem::UserMessage(item) => namespace!(item),
        TurnItem::HookPrompt(item) => namespace!(item),
        TurnItem::AgentMessage(item) => namespace!(item),
        TurnItem::Reasoning(item) => namespace!(item),
        TurnItem::CommandExecution(item) => {
            namespace!(item);
            if let Some(parent) = &mut item.parent_call_id {
                *parent = format!("review-{turn_id}:{parent}");
            }
        }
        TurnItem::DynamicToolCall(item) => namespace!(item),
        TurnItem::CollabAgentToolCall(item) => namespace!(item),
        TurnItem::SubAgentActivity(item) => namespace!(item),
        TurnItem::ImageView(item) => namespace!(item),
        TurnItem::Sleep(item) => namespace!(item),
        TurnItem::ImageGeneration(item) => namespace!(item),
        TurnItem::EnteredReviewMode(item) => namespace!(item),
        TurnItem::ExitedReviewMode(item) => namespace!(item),
        TurnItem::FileChange(item) => namespace!(item),
        TurnItem::McpToolCall(item) => namespace!(item),
        TurnItem::ContextCompaction(item) => namespace!(item),
        // Extension-owned IDs are already host-generated, not provider item IDs.
        TurnItem::Extension(_) => {}
    }
}

fn review_output_json(text: &str) -> Option<&str> {
    let text = text.trim();
    let json = if let Some(fenced) = text.strip_prefix("```") {
        let (language, body) = fenced.split_once('\n')?;
        if !matches!(language.trim(), "" | "json") {
            return None;
        }
        body.strip_suffix("```")?.trim()
    } else {
        text
    };
    json.starts_with('{').then_some(json)
}

enum ModelReviewResponse {
    Completed(ReviewOutputEvent),
    Blocked(BlockedReviewResponse),
    Invalid,
}

/// Accept one complete JSON object, optionally enclosed in one Markdown fence.
/// Keep saved review wire types unchanged; validate new output at this boundary.
fn parse_model_review_response(text: &str) -> ModelReviewResponse {
    let Some(json) = review_output_json(text) else {
        return ModelReviewResponse::Invalid;
    };
    let Ok(shape) = serde_json::from_str::<serde_json::Value>(json) else {
        return ModelReviewResponse::Invalid;
    };
    // Only the blocked shape has a discriminator. An explicit null, unknown
    // status or mixed object must not fall through to a completed verdict.
    if shape.get("status").is_some() {
        return parse_blocked_review_response(json)
            .map_or(ModelReviewResponse::Invalid, ModelReviewResponse::Blocked);
    }
    parse_completed_review_response(json, &shape)
        .map_or(ModelReviewResponse::Invalid, ModelReviewResponse::Completed)
}

fn parse_completed_review_response(
    json: &str,
    shape: &serde_json::Value,
) -> Option<ReviewOutputEvent> {
    // Ordinary Serde structs can also deserialize positional JSON arrays.
    // Require objects in every location the review response declares as an object.
    if shape.get("findings")?.as_array()?.iter().any(|finding| {
        !finding.is_object()
            || !finding
                .get("code_location")
                .is_some_and(serde_json::Value::is_object)
            || !finding
                .pointer("/code_location/line_range")
                .is_some_and(serde_json::Value::is_object)
    }) {
        return None;
    }
    let mut deserializer = serde_json::Deserializer::from_str(json);
    let mut output = CompletedReviewResponse::deserialize(&mut deserializer).ok()?;
    deserializer.end().ok()?;
    if !matches!(
        output.overall_correctness.as_str(),
        "patch is correct" | "patch is incorrect"
    ) || !(0.0..=1.0).contains(&output.overall_confidence_score)
        || output.overall_explanation.trim().is_empty()
        || (!output.findings.is_empty() && output.overall_correctness == "patch is correct")
        || !output.findings.iter().all(|finding| {
            (0.0..=1.0).contains(&finding.confidence_score)
                && (0..=3).contains(&finding.priority)
                && !finding.title.trim().is_empty()
                && !finding.body.trim().is_empty()
                && finding.code_location.absolute_file_path.is_absolute()
                && finding.code_location.line_range.start > 0
                && finding.code_location.line_range.end >= finding.code_location.line_range.start
        })
    {
        return None;
    }
    for finding in &mut output.findings {
        finding.title =
            codex_protocol::review_format::canonical_review_title(&finding.title, finding.priority);
        if finding.title.trim().len() <= 4 {
            return None;
        }
    }
    let mut seen = HashSet::new();
    output.findings.retain(|finding| {
        seen.insert((
            finding.title.clone(),
            finding.body.clone(),
            finding.confidence_score.to_bits(),
            finding.priority,
            finding.code_location.absolute_file_path.clone(),
            finding.code_location.line_range.start,
            finding.code_location.line_range.end,
        ))
    });
    Some(output)
}

fn parse_blocked_review_response(json: &str) -> Option<BlockedReviewResponse> {
    let output: BlockedReviewResponse = serde_json::from_str(json).ok()?;
    (output.status == "blocked"
        && !output.reason.trim().is_empty()
        && !output.unreviewed_scope.is_empty()
        && output
            .unreviewed_scope
            .iter()
            .all(|scope| !scope.trim().is_empty())
        && !output.required_action.trim().is_empty())
    .then_some(output)
}
