//! Owns the nested results handed back with a cell that did not present them.

use std::collections::BTreeMap;

use codex_code_mode::RuntimeResponse;
use codex_protocol::models::FunctionCallOutputContentItem;

use crate::tools::code_mode::ExecContext;
use crate::tools::code_mode::nested_results::bounded_serialized_json;
use crate::tools::code_mode::nested_results::compact_emitted_native_read;
use crate::tools::code_mode::packet::CodeModeNestedResultEvidence;
use crate::tools::code_mode::packet::CodeModePacketReceipt;
use crate::tools::code_mode::response_projection::helper_failure_receipt;

use super::plan_status::summarize_plan_updates;
use super::recovery_directory::push_recovery_directory;
use super::recovery_index::DirectoryIdentity;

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
        && let Some(prefix) = helper["evidence_prefix"].as_str()
        && let Some(bytes) = helper["evidence_bytes"].as_u64()
        && let Some(index) = emitted_text.iter().rposition(|text| {
            text.starts_with(prefix) && text.len() as u64 == bytes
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
    // A clean, silent plan cell needs a status receipt, not a failed-cell
    // recovery dump of the request and checklist. Keep the original packet
    // for every error, interruption, inventory and non-inline result.
    if completed_cleanly && !observation_failed && packet.omitted_nested_result_count == 0 {
        summarize_plan_updates(packet, &mut retained.nested_presentations);
    }
    if packet.omitted_nested_result_count > 0
        || packet
            .nested_results
            .iter()
            .any(|result| result.output_truncated
                && !(result.tool_name == "update_plan" && retained.nested_presentations.contains_key(&result.ordinal)))
    {
        push_recovery_directory(
            exec, packet, script_error, &emitted_text, reported_failure, &mut retained, post_tool_use_feedback,
        )
        .await;
    }
    retained.nested_results = std::mem::take(&mut packet.nested_results);
    retained
}
