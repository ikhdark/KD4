//! Owns the disposition list of a terminated cell's nested calls.

use std::collections::HashSet;

use serde_json::Value as JsonValue;

use crate::tools::code_mode::nested_results::compact_emitted_packet_recovery;
use crate::tools::code_mode::packet::CodeModePacketReceipt;
use crate::tools::context::HandlerDisposition;

/// Must run before the recovery directory consumes the packet's recovery index.
pub(super) fn cancelled_call_dispositions(
    packet: &CodeModePacketReceipt,
    aborted_call_ids: &HashSet<String>,
) -> JsonValue {
    let mut pending = packet.unsettled_nested_calls.iter()
        .filter_map(|call| Some((call["call_id"].as_str()?, call)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut calls = packet.nested_recovery.values().map(|entry| {
        // Reuse the existing exact-artifact index instead of placing a
        // second full successful read into non-spillable native metadata.
        let mut entry = entry.clone();
        let _ = compact_emitted_packet_recovery(&mut entry, "");
        // Recovery can precede callback completion. Preserve the evidence
        // but do not report a second, settled disposition for a pending call.
        if let Some(call) = entry["call_id"].as_str().and_then(|id| pending.remove(id)) {
            if let (Some(row), Some(identity)) = (entry.as_object_mut(), call.as_object()) {
                for (key, value) in identity {
                    row.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
            entry["disposition"] = serde_json::json!(HandlerDisposition::Unresolved);
            return entry;
        }
        let failed = entry["failed"].as_bool().or_else(|| packet.nested_results.iter()
            .find(|result| Some(result.call_id.as_str()) == entry["call_id"].as_str())
            .map(|result| result.failed));
        let aborted = entry["dispatch_aborted"] == true
            || entry["call_id"].as_str().is_some_and(|id| aborted_call_ids.contains(id))
            || entry.pointer("/outcome/result/status").and_then(JsonValue::as_str)
                == Some(crate::tools::context::AbortedToolOutput::STATUS);
        entry["disposition"] = serde_json::json!(match failed.filter(|_| !aborted) {
            Some(false) => HandlerDisposition::SettledSuccess,
            Some(true) => HandlerDisposition::SettledFailure,
            None => HandlerDisposition::Unresolved,
        });
        entry
    }).collect::<Vec<_>>();
    calls.extend(packet.unsettled_nested_calls.iter().filter(|entry| {
        entry["call_id"].as_str().is_none_or(|id| pending.contains_key(id))
    }).map(|entry| {
        let mut entry = entry.clone();
        entry["disposition"] = serde_json::json!(HandlerDisposition::Unresolved);
        entry
    }));
    serde_json::json!({"calls":calls,"retry_safe":false})
}
