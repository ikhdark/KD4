//! Owns the nested results handed back with a cell that did not present them.

use std::collections::BTreeMap;

use codex_code_mode::RuntimeResponse;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::builtin_specs::UPDATE_PLAN_TOOL_NAME;

use crate::tools::code_mode::ExecContext;
use crate::tools::code_mode::command_state::command_owns_work;
use crate::tools::code_mode::nested_results::bounded_serialized_json;
use crate::tools::code_mode::nested_results::compact_emitted_native_read;
use crate::tools::code_mode::packet::CodeModeNestedResultEvidence;
use crate::tools::code_mode::packet::CodeModePacketReceipt;
use crate::tools::code_mode::response_projection::helper_failure_receipt;
use crate::tools::code_mode::response_projection::script_failure;

use super::plan_status::show_plan_updates;
use super::recovery_directory::push_recovery_directory;
use super::recovery_index::DirectoryIdentity;
use super::running_command::present_running_commands;

#[derive(Default)]
pub(in crate::tools::code_mode) struct RetainedResults {
    pub(in crate::tools::code_mode) nested_results: Vec<CodeModeNestedResultEvidence>,
    /// By call ordinal: the text shown instead of the stored preview, and
    /// whether it is cut.
    pub(in crate::tools::code_mode) nested_presentations: BTreeMap<usize, (String, bool)>,
    /// The feedback position of the directory, and its shorter display copy.
    pub(in crate::tools::code_mode) nested_recovery_preview: Option<(usize, String)>,
    pub(super) directory_identity: Option<DirectoryIdentity>,
    pub(in crate::tools::code_mode) covered_commands: Vec<usize>,
    pub(in crate::tools::code_mode) preserve_emitted_prefix_offsets: bool,
    pub(in crate::tools::code_mode) operations: super::operation_status::Recovery,
    pub(in crate::tools::code_mode) effects_found: super::effects_found::EffectsFound,
    /// When only the script's own check failed: the calls before it that may have changed something.
    pub(in crate::tools::code_mode) finished_before_check: Option<Vec<String>>,
}

/// The calls that may have changed something before the cell's `require_checks`
/// threw. None for any other end, and when a call failed, still runs or was not
/// observed: then the results themselves must reach the model.
pub(super) fn finished_before_check(
    response: &RuntimeResponse,
    packet: &CodeModePacketReceipt,
    observation_failed: bool,
) -> Option<Vec<String>> {
    let RuntimeResponse::Result { error_text: Some(error), output_loss: None, .. } = response else {
        return None;
    };
    (!observation_failed
        && codex_code_mode::is_failed_check(&script_failure(error))
        && packet.owner_observed
        && !packet.settled_calls.any_failed
        && packet.settled_calls.count() == packet.nested_calls_admitted
        && packet.process_handles.is_empty()
        && !packet.command_states.iter().any(command_owns_work)
        && packet.unobserved_settlements.is_empty()
        && packet.omitted_unobserved_settlement_count == 0)
        .then(|| packet.settled_calls.with_possible_effects.clone())
}

pub(super) async fn collect_retained_results(
    exec: &ExecContext,
    response: &RuntimeResponse,
    packet: &mut CodeModePacketReceipt,
    completed_cleanly: bool,
    observation_failed: bool,
    reported_failure: Option<usize>,
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) -> RetainedResults {
    let mut retained = RetainedResults::default();
    let content_items = response.content_items();
    let script_error = match response {
        RuntimeResponse::Result { error_text, .. } => error_text.as_deref(),
        _ => None,
    };
    let mut emitted_text = content_items
        .iter()
        .filter_map(|item| match item {
            codex_code_mode::FunctionCallOutputContentItem::InputText { text }
            | codex_code_mode::FunctionCallOutputContentItem::AttributedText { text, .. } => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    // The projection moves this attachment to the end of the canonical
    // artifact. It cannot back an earlier-cell-output byte reference.
    if let Some(error) = script_error
        && let Some(helper) = helper_failure_receipt(error)
        && let Some(index) = emitted_text.iter().rposition(|text| {
            super::super::response_projection::matches_helper_evidence(&helper, text)
        })
    {
        emitted_text.remove(index);
    }
    for (ordinal, entry) in &mut packet.nested_recovery {
        if let Some(presentation) = compact_emitted_native_read(entry, &emitted_text) {
            let (text, truncated, _) = bounded_serialized_json(&presentation);
            retained.nested_presentations.insert(*ordinal, (text, truncated));
            entry["outcome"]["result"] = presentation;
        }
    }
    // A clean, silent plan cell needs the plan result, not a failed-cell
    // recovery dump of the request and checklist. Keep the original packet
    // for every error, interruption and non-inline result.
    if completed_cleanly && !observation_failed && packet.omitted_nested_result_count == 0 {
        show_plan_updates(packet, &mut retained.nested_presentations);
        present_running_commands(packet, &mut retained.nested_presentations);
    }
    if packet.omitted_nested_result_count > 0
        || packet
            .nested_results
            .iter()
            .any(|result| result.output_truncated
                && !((result.tool_name == UPDATE_PLAN_TOOL_NAME || codex_code_mode::is_command_name(&result.tool_name))
                    && retained.nested_presentations.contains_key(&result.ordinal)))
    {
        push_recovery_directory(
            exec, packet, script_error, &emitted_text, reported_failure, &mut retained, post_tool_use_feedback,
        )
        .await;
    }
    retained.nested_results = std::mem::take(&mut packet.nested_results);
    retained
}
