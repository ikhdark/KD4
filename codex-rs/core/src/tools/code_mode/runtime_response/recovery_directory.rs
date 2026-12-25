//! Owns the directory of nested results that the model can still recover.

use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::Value as JsonValue;

use crate::tools::code_mode::ExecContext;
use crate::tools::code_mode::nested_results::compact_emitted_packet_recovery;
use crate::tools::code_mode::nested_results::retain_bulk_settled_result;
use crate::tools::code_mode::nested_results::script_error_body;
use crate::tools::code_mode::packet::CodeModePacketReceipt;

use super::directory_display::compact_directory_display;
use super::preview_deferral::complete_read_summary;
use super::preview_deferral::defer_inline_preview;
use super::recovery_index;
use super::retained_results::RetainedResults;

pub(super) async fn push_recovery_directory(
    exec: &ExecContext,
    packet: &mut CodeModePacketReceipt,
    script_error: Option<&str>,
    emitted_text: &[&str],
    reported_failure: Option<usize>,
    retained: &mut RetainedResults,
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) {
    let emitted = emitted_text.join("\n");
    let script_failed = script_error.is_some();
    // An intact, call-bound failure also identifies itself directly.
    let reported = script_error.and_then(script_error_body)
        .and_then(|body| body.lines().next())
        .and_then(|line| serde_json::from_str::<JsonValue>(line).ok());
    let projected_call = reported_failure
        .and_then(|ordinal| packet.nested_results.iter().find(|r| r.ordinal == ordinal))
        .map(|result| result.call_id.as_str());
    let mut directory = Vec::with_capacity(packet.nested_recovery.len());
    for (ordinal, mut entry) in std::mem::take(&mut packet.nested_recovery) {
        // A retained text or structured selection already has an exact recovery
        // recipe. Keep its source identity, not a truncated graph preview.
        let read_summary = complete_read_summary(&entry, script_failed);
        let original = compact_emitted_packet_recovery(&mut entry, &emitted);
        if let Some(result) = entry.pointer("/outcome/result") {
            let has_emitted_prefix = ["stdout", "stderr", "output"]
                .iter()
                .any(|key| result[*key].get("emitted_prefix").is_some());
            // A yield can interrupt a batch after large commands have
            // settled. Keep their bounded previews and exact recovery
            // instead of clipping a second copy of the command streams.
            // Never spill a live handle or an unsettled transition.
            let settled_command = entry["failed"] == false
                && entry["tool_name"].as_str().is_some_and(codex_code_mode::is_command_name)
                && entry["call_id"].as_str().is_some_and(|id| {
                    !packet.unsettled_nested_calls.iter().any(|call| call["call_id"] == id)
                });
            if (script_failed || settled_command) && (!has_emitted_prefix || original.is_some()) {
                // Never persist a reference into a potentially clipped
                // display as the standalone native result.
                let projected = original.map(|raw| {
                    std::mem::replace(&mut entry["outcome"]["result"], raw)
                });
                retain_bulk_settled_result(exec, &mut entry).await;
                if let Some(projected) = projected
                    && let Some(result) = entry.pointer_mut("/outcome/result")
                {
                    *result = projected;
                }
            }
            retained.preserve_emitted_prefix_offsets |= has_emitted_prefix
                && entry.pointer("/outcome/result").is_some();
        }
        defer_inline_preview(ordinal, &mut entry, read_summary, script_failed, &packet.nested_results, retained);
        directory.push(entry);
    }
    let mut directory = serde_json::json!({
        "nested_result_recovery_directory": directory,
        "omitted_inline_result_count": packet.omitted_nested_result_count,
        "notice": "Inline diagnostics retain at most two results. Recover settled outcomes through this directory; do not rerun successful siblings. Artifact bytes are historical evidence, not fresh execution.",
    });
    let canonical_text = directory.to_string();
    retained.directory_identity = Some(recovery_index::DirectoryIdentity::new(&canonical_text));
    let mut compacted = compact_directory_display(
        &mut directory, &emitted, reported.as_ref(), projected_call, &mut retained.preserve_emitted_prefix_offsets,
    );
    if script_failed {
        compacted |= recovery_index::compact(&mut directory);
    }
    if compacted {
        retained.nested_recovery_preview =
            Some((post_tool_use_feedback.len(), directory.to_string()));
    }
    post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
        text: canonical_text,
    });
}
