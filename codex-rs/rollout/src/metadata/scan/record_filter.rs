//! Owns which raw records the metadata scan may skip without decoding.

use crate::wire::rollout_record_tag;
use crate::wire::take_string_field;

/// Whether a raw JSONL record can change thread metadata.
///
/// This recognizes only the exact shape the current writer emits; any other prefix,
/// including unsupported format versions, keeps the canonical
/// decoder and its errors. Keep it in step with
/// [`codex_state::rollout_item_affects_thread_metadata`], and with the reference
/// candidates in `payload_artifact::is_artifact_candidate`.
pub(super) fn metadata_record_needs_parse(line: &[u8]) -> bool {
    let Some((tag, rest)) = rollout_record_tag(line) else {
        return true;
    };
    match tag {
        b"response_item"
        | b"world_state"
        | b"compacted"
        | b"tool_manifest"
        | b"sampling_boundary"
        | b"reasoning_generation"
        | b"session_diagnostics"
        | b"context_replay"
        | b"inter_agent_communication"
        | b"inter_agent_communication_metadata"
        | b"additional_context_state" => false,
        b"event_msg" => event_record_needs_parse(rest),
        crate::payload_artifact::KIND_BYTES => reference_record_needs_parse(rest),
        _ => true,
    }
}

fn event_record_needs_parse(rest: &[u8]) -> bool {
    let Some((event, rest)) = take_string_field(rest, br#","payload":{"type":""#) else {
        return true;
    };
    match event {
        b"token_count"
        | b"thread_settings_applied"
        | b"task_started" => true,
        b"item_completed" => completed_item_needs_parse(rest),
        _ => false,
    }
}

/// Completed items dominate rollout bytes, yet only a user message affects metadata.
fn completed_item_needs_parse(rest: &[u8]) -> bool {
    let Some((_, rest)) = take_string_field(rest, br#","thread_id":""#) else {
        return true;
    };
    let Some((_, rest)) = take_string_field(rest, br#","turn_id":""#) else {
        return true;
    };
    match take_string_field(rest, br#","item":{"type":""#) {
        Some((item, _)) => item == b"UserMessage",
        None => true,
    }
}

fn reference_record_needs_parse(rest: &[u8]) -> bool {
    let Some((_, rest)) = take_string_field(rest, br#","payload":{"sha256":""#) else {
        return true;
    };
    let Some(rest) = rest.strip_prefix(br#","bytes":"#) else {
        return true;
    };
    let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
    match take_string_field(&rest[digits..], br#","item_type":""#) {
        // Writers offload only patch ends, terminal events, manifests and timing
        // checkpoints besides session metadata; none of those affect metadata.
        Some((b"tool_manifest" | b"sampling_boundary" | b"context_replay"
            | b"session_diagnostics" | b"event_msg", _)) => false,
        _ => true,
    }
}
