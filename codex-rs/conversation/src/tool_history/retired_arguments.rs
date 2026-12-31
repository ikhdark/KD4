//! Recovery metadata for retired tool input, never an executable replacement.

use super::retired_index::RETIRED_OUTPUT_HELP;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RetiredArguments<T> {
    retired_arguments_bytes: usize,
    call_id: T,
}

pub(super) fn argument_stub(call_id: &str, bytes: usize) -> Option<String> {
    // A JS comment looks like a successful empty cell when copied into exec.
    serde_json::to_string(&RetiredArguments { retired_arguments_bytes: bytes, call_id }).ok()
}

/// Only a whole marker is ineligible. The ID is untrusted and may not exist.
pub fn retired_script_notice(source: &str) -> Option<&'static str> {
    let source = source.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    let marker = if let Some(comment) = source.strip_prefix("/* ").and_then(|s| s.strip_suffix(" */")) {
        // Previously delivered pins retain their original wording. Never consume
        // JavaScript between two comments as part of a marker.
        !comment.contains("*/") && legacy_marker(comment)
    } else {
        source.starts_with('{') && source.contains("retired_arguments_bytes")
            && serde_json::from_str::<RetiredArguments<String>>(source).is_ok()
    };
    marker.then_some(RETIRED_OUTPUT_HELP)
}

fn legacy_marker(comment: &str) -> bool {
    if let Some(rest) = comment.strip_prefix("retired script, ") {
        return rest.split_once(" bytes, call_id=").is_some_and(|(bytes, id)| {
            bytes.parse::<usize>().is_ok() && !id.is_empty()
        });
    }
    comment.starts_with("evicted_arguments call_id=")
        && comment.contains(" bytes=") && comment.contains(" sha256=")
        && comment.ends_with(" restore: read_file path=context:resume-state with resume_filter.call_id")
}
