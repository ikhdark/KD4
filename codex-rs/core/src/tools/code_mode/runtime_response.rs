//! Owns the sequence that packages a cell response for the model.

use codex_code_mode::CellId;
use codex_code_mode::RuntimeResponse;
use codex_code_mode::command_outcome::CommandOutcome;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::can_request_original_image_detail;
use serde_json::Value as JsonValue;

use crate::tools::context::FunctionToolOutput;

use super::ExecContext;
use super::VISIBLE_OUTPUT_TRUNCATED_KEY;
use super::command_control::refresh_ready_command_states;
use super::command_state::command_owns_work;
use super::delivery::DeliveryDecision;
use super::nested_results::already_shown::reported_failure_ordinal;
use super::response_projection::format_runtime_response;
use super::response_projection::merge_code_mode_signal;

mod cancelled_calls;
mod command_notices;
mod directory_display;
mod edit_draft;
pub(super) mod effects_found;
mod effect_notices;
mod lifecycle;
pub(super) mod operation_status;
pub(super) mod plan_notes;
mod plan_status;
mod preview_deferral;
mod recovery_directory;
mod recovery_index;
mod running_command;
pub(super) mod retained_results;
pub(super) mod silent_failures;

pub(super) use lifecycle::bounded_failed_cell_error;
pub(super) use lifecycle::emit_failed_code_mode_cell_item;
pub(super) use lifecycle::failed_code_mode_cell_item;
pub(crate) use lifecycle::is_code_mode_cell_item;
pub(super) use lifecycle::observation_error_response;
pub(super) use lifecycle::observed_cell_state;
pub(super) use lifecycle::publish_code_mode_cell_item;
use cancelled_calls::cancelled_call_dispositions;
use command_notices::push_command_notices;
use edit_draft::retain_edit_draft;
pub(crate) use effects_found::written_since;
use effect_notices::push_call_transitions;
use effect_notices::push_unobserved_settlements;
use effect_notices::push_unsettled_calls;
use plan_notes::push_plan_notes;
use retained_results::RetainedResults;
use retained_results::collect_retained_results;
use retained_results::finished_before_check;
use silent_failures::push_silent_failures;

/// Packaged exec output, the nested call ids it delivered, and the delivery
/// decision consumed by `attach_delivery`.
pub(super) type RuntimeResponseOutput = (
    FunctionToolOutput,
    Vec<String>,
    DeliveryDecision,
);

/// The texts that the script itself printed.
fn printed_texts(response: &RuntimeResponse) -> impl Iterator<Item = &str> {
    use codex_code_mode::FunctionCallOutputContentItem as ScriptItem;

    response.script_items().filter_map(|item| match item {
        ScriptItem::InputText { text } | ScriptItem::AttributedText { text, .. } => Some(text.as_str()),
        ScriptItem::InputImage { .. } => None,
    })
}

pub(super) async fn handle_runtime_response(
    exec: &ExecContext,
    response: RuntimeResponse,
    observation_failed: bool,
    max_output_tokens: Option<usize>,
    context_token_limit: usize,
    started_at: std::time::Instant,
    (boundary, explicit_limit): (&'static str, Option<usize>),
) -> Result<RuntimeResponseOutput, String> {
    // Nested tool results have already crossed their owning tool boundary. Keep
    // one coherent, model-safe exec packet here instead of applying the much
    // smaller generic per-tool diagnostic budget a second time.
    let hard_limit = codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL.min(context_token_limit);
    let original_image_detail_supported = can_request_original_image_detail(&exec.turn.model_info);

    let cell_id = response.cell_id().as_str();
    let terminal = response.is_terminal();
    let mut packet = exec.session.services.code_mode_service.finish_packet(
        cell_id,
        observation_failed || !terminal,
    );
    // Retention can replace the inline result with an artifact descriptor.
    // Dispatch still owns the terminal outcome for both representations.
    let aborted_call_ids = packet.nested_call_transitions.iter()
        .filter(|entry| crate::tools::context::ToolDispatchState::observation_is_aborted(&entry["execution"]))
        .filter_map(|entry| entry["call_id"].as_str().map(str::to_owned))
        .collect::<std::collections::HashSet<_>>();
    // Recovery contains every settled result, including results omitted from
    // bounded inline diagnostics. Pending retention descriptors can also be
    // present, so exclude the packet's exact unsettled-call snapshot.
    let delivered_call_ids = {
        let unsettled = packet
            .unsettled_nested_calls
            .iter()
            .filter_map(|entry| entry["call_id"].as_str())
            .collect::<std::collections::HashSet<_>>();
        packet
            .nested_recovery
            .values()
            .filter_map(|entry| entry["call_id"].as_str())
            .filter(|call_id| !unsettled.contains(call_id))
            // A cancelled callback can be dropped before it creates a result.
            // The packet still carries the dispatch owner's terminal abort
            // receipt. Persist that cancellation, not a fabricated tool result.
            .map(str::to_owned)
            .chain(aborted_call_ids.iter().cloned())
            .collect()
    };
    // Ready-only settlement acknowledges output and retires the handle. A
    // yielded or unobserved script may still collect those bytes itself.
    if !observation_failed && terminal {
        refresh_ready_command_states(exec, &mut packet);
    }
    // Ready-only settlement stays outside the packet-admission lock. Eligibility
    // consumes the owner's refreshed proof, never a guessed process-exit flag.
    let service = &exec.session.services.code_mode_service;
    let scope = if terminal {
        service.delivery_scope(&response, exec).await
    } else {
        None
    };
    let delivery = service.delivery_for_response(
        &CellId::new(cell_id.to_string()),
        &exec.turn,
        &response,
        &packet.command_states,
        scope,
    );
    tracing::info!(
        target: "codex.code_mode.packet",
        cell_id,
        post_tool_use_feedback_count = packet.post_tool_use_feedback.len(),
        retained_nested_result_count = packet.nested_results.len(),
        omitted_nested_result_count = packet.omitted_nested_result_count,
        "code-mode packet admission receipt"
    );
    if let RuntimeResponse::Result { stored_keys: Some(keys), .. } = &response {
        crate::compact::stored_keys::remember(&exec.session, keys);
    }
    let completed_cleanly = matches!(&response, RuntimeResponse::Result {
        error_text: None, output_loss: None, ..
    });
    let packet_kind = codex_verification::intervention::PacketKind::classify(
        packet.tool_output_recovery_count > 0,
        !packet.command_states.is_empty(),
        packet.nested_recovery.values().any(|entry|
            entry["tool_name"].as_str().is_some_and(codex_code_mode::is_read_name)),
    );
    let script_was_silent = response.script_items().next().is_none();
    let quiet_code_mode_result = completed_cleanly && script_was_silent
        && packet.post_tool_use_feedback.is_empty()
        && packet.unsettled_nested_calls.is_empty()
        && packet.command_states.is_empty();
    let reported_failure = match &response {
        RuntimeResponse::Result { error_text: Some(error), .. } if !observation_failed => {
            reported_failure_ordinal(&mut packet, error)
        }
        _ => None,
    };
    let mut post_tool_use_feedback = std::mem::take(&mut packet.post_tool_use_feedback);
    push_call_transitions(&packet, observation_failed, terminal, &mut post_tool_use_feedback);
    let pending_effects_possible = packet.pending_effects_possible();
    let cancelled_nested_calls = matches!(&response, RuntimeResponse::Terminated { .. })
        .then(|| cancelled_call_dispositions(&packet, &aborted_call_ids));
    // Progress and synthetic activity are not acknowledgment of nested
    // effects. Hand their receipts to the model before draining the packet.
    // A script stopped by its own check had observed its calls and, as in a
    // clean cell, chose what to print.
    let finished_before_check = finished_before_check(&response, &packet, observation_failed);
    let operations = if terminal && (!completed_cleanly || packet.first_required_terminal.is_some()) {
        operation_status::Recovery::from_packet(&packet)
    } else {
        operation_status::Recovery::default()
    };
    let needs_retained_results = (!completed_cleanly && finished_before_check.is_none())
        || script_was_silent;
    let mut retained = if needs_retained_results {
        collect_retained_results(
            exec,
            &response,
            &mut packet,
            completed_cleanly,
            observation_failed,
            reported_failure,
            &mut post_tool_use_feedback,
        )
        .await
    } else {
        RetainedResults::default()
    };
    retained.finished_before_check = finished_before_check;
    retained.operations = operations;
    retained.operations.directory = retained.directory_identity.is_some();
    let directory_identity = retained.directory_identity.take();
    // The script handled what it observed. A cancelled wait observed only an
    // error, so the owner's settled outcome must still reach the model, and so
    // must a failure the script got as an ordinary value and what KD4 added to
    // a plan. Cells that keep retained results already carry it in those results.
    if !needs_retained_results {
        push_silent_failures(&mut packet, &response, &mut post_tool_use_feedback);
        push_plan_notes(&mut packet, &response, &mut post_tool_use_feedback);
        push_unobserved_settlements(&mut packet, &mut post_tool_use_feedback);
    }
    push_unsettled_calls(
        &packet, observation_failed, terminal, pending_effects_possible, &mut post_tool_use_feedback,
    );
    // Host lifecycle state stays in the canonical record. Only live handles
    // need a separate inline receipt when the script did not print them.
    let mut canonical_states = std::mem::take(&mut packet.command_states);
    let mut observations = Vec::new();
    for state in &mut canonical_states {
        if let Some(JsonValue::Array(prior)) = state.as_object_mut()
            .and_then(|fields| fields.remove("prior_command_observations"))
        {
            observations.extend(prior);
        }
    }
    // A failed helper can return plain text or an envelope, and the local
    // store can decline a draft. Neither error shape proves draft custody.
    // Retain only the bounded historical input, never executable retry state.
    let settled_without_effects = !observation_failed
        && packet.owner_observed
        && canonical_states.is_empty()
        && packet.unsettled_nested_calls.is_empty()
        && packet.settled_calls.without_effects == packet.nested_calls_admitted;
    let mut draft_available = false;
    // A cell that printed its own reason, or whose text the next cell can load, needs no offer.
    let draft_is_offered = !script_was_silent || matches!(&response,
        RuntimeResponse::Result { error_text: Some(error), .. } if error.contains(codex_code_mode::EDIT_DRAFT_KEPT));
    if settled_without_effects && !draft_is_offered
        && let Some(source) = packet.edit_draft.take()
        && matches!(&response, RuntimeResponse::Result { output_loss: None, .. })
        && let Some(notice) = retain_edit_draft(exec, cell_id, source).await
    {
        post_tool_use_feedback.push(notice);
        draft_available = true;
    }
    push_command_notices(&observations, &canonical_states, &mut post_tool_use_feedback);
    retained.effects_found = if terminal && !completed_cleanly && packet.first_call_at.is_some() && !settled_without_effects {
        effects_found::EffectsFound::collect(exec, &packet, &canonical_states).await
    } else {
        effects_found::EffectsFound::default()
    };
    // Nothing of a finished cell still runs: after a lost connection the turn can go on from its
    // answer as it would have after the complete response.
    let answer_is_final = completed_cleanly
        && !observation_failed
        && packet.owner_observed
        && packet.unsettled_nested_calls.is_empty()
        && packet.process_handles.is_empty()
        && canonical_states.iter().all(|state| CommandOutcome::from_receipt(state).closed());
    let requested = exec.display_token_limit(
        &packet, packet_kind, &canonical_states, completed_cleanly, (max_output_tokens, explicit_limit), hard_limit,
    );
    // Keep earlier call-specific evidence in the canonical record as well
    // as the visible controls, without restoring superseded live handles.
    if !observations.is_empty() {
        observations.append(&mut canonical_states);
        canonical_states = observations;
    }
    let completed_cell_id = cell_id.to_string();
    let (mut output, mut budget) = format_runtime_response(
        response,
        observation_failed,
        requested,
        hard_limit,
        original_image_detail_supported,
        started_at,
        post_tool_use_feedback,
        retained,
        reported_failure,
        packet.first_required_terminal,
        (packet.tool_output_recovery_count > 0 && !packet.output_budget_explicit)
            .then_some(hard_limit),
        &canonical_states,
        &packet.process_handles,
        completed_cleanly,
        // A repeated or restored terminal observation can lack the original
        // dispatch packet. Missing counters are not proof of zero effects.
        packet.owner_observed && packet.nested_calls_admitted == 0,
        packet.owner_observed && !pending_effects_possible
            && packet.process_handles.is_empty() && !canonical_states.iter().any(command_owns_work)
            && packet.settled_calls.without_effects + packet.unsettled_nested_calls.len() == packet.nested_calls_admitted,
    );
    if output.essential_inline.get(VISIBLE_OUTPUT_TRUNCATED_KEY) == Some(&JsonValue::Bool(true))
        && let Some(identity) = directory_identity
        && let Some(items) = &output.canonical_body
        && let Some(locator) = identity.locator(items)
    {
        output.essential_inline.insert("nested_result_directory".into(), locator);
    }
    if let Some(bytes) = budget.consumed_bytes {
        exec.turn.interventions.projected(packet_kind, bytes);
    }
    budget.boundary = boundary;
    budget.requested = explicit_limit;
    exec.turn.turn_timing_state.record_budget_decisions(
        &exec.turn.model_info.slug,
        exec.turn.model_context_window(),
        Some(&completed_cell_id),
        &[budget],
    );
    if answer_is_final
        && let Some(signal) = output.sampling_request_signal.as_mut()
    {
        signal[super::INTERRUPTION_CHECKPOINT_SIGNAL] = JsonValue::Bool(true);
    }
    if quiet_code_mode_result && !draft_available {
        output = merge_code_mode_signal(output, serde_json::json!({"quiet_code_mode_result": true}));
    }
    // The cell budget is the only projection in-cell recovery crosses after
    // its own bounded read, so a truncated delivery reduced that evidence again.
    if packet.tool_output_recovery_count > 0
        && output.essential_inline.get(VISIBLE_OUTPUT_TRUNCATED_KEY) == Some(&JsonValue::Bool(true))
    {
        exec.turn
            .turn_timing_state
            .record_tool_output_recovery_retruncation();
    }
    if completed_cleanly && !needs_retained_results {
        // The script consumed its recovery results and emitted its own result.
        // Keep drain accounting without appending raw recovered pages to that
        // computed answer. Failed, silent, and yielded cells retain the fallback.
        let service = &exec.session.services.code_mode_service;
        let receipts = service
            .owner_drained_continuation_snapshot(&completed_cell_id)
            .into_iter()
            .map(|continuation| continuation.receipt)
            .collect::<Vec<_>>();
        output.deterministic_continuation_receipts.extend(receipts);
    }
    output.essential_inline.insert(
        "nested_commands".into(),
        JsonValue::Array(canonical_states.clone()),
    );
    if !canonical_states.is_empty()
        && let Some(canonical) = &mut output.canonical_body
    {
        canonical.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_commands": canonical_states}).to_string(),
        });
    }
    // Cancellation can win even after the host has returned an ordinary
    // response. Keep identities in native metadata, never infer them from text.
    if !packet.process_handles.is_empty() {
        output.essential_inline.insert(
            super::CodeModeService::NESTED_PROCESS_IDENTITIES.into(),
            serde_json::json!(packet.process_handles),
        );
    }
    if let Some(calls) = cancelled_nested_calls {
        output.essential_inline.insert("cancelled_nested_calls".into(), calls);
    }
    Ok((output, delivered_call_ids, delivery))
}

const RETENTION_PENDING: &str = "The terminal response is captured; its storage has not settled yet.";

pub(super) fn attach_pending_retention(output: &mut FunctionToolOutput, cell_id: &CellId, call_id: &str) {
    if let Some(signal) = output.sampling_request_signal.as_mut().and_then(JsonValue::as_object_mut) {
        signal.remove(super::INTERRUPTION_CHECKPOINT_SIGNAL);
    }
    let receipt = serde_json::json!({"canonical_retention": {
        "status": super::nested_results::CanonicalRetention::Pending,
        "cell_id": cell_id.as_str(), "observation_call_id": call_id,
        "retry_safe": false,
        "notice": RETENTION_PENDING,
    }});
    output.essential_inline.insert(
        "canonical_retention".into(),
        receipt["canonical_retention"].clone(),
    );
    let item = FunctionCallOutputContentItem::InputText {
        text: receipt.to_string(),
    };
    output.body.push(item.clone());
    if let Some(canonical) = &mut output.canonical_body {
        canonical.push(item);
    }
}
