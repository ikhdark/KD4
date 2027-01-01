//! Output identity and normalized failure evidence for sampling and repair.
mod diagnostic_text;

use codex_command_analysis::checks::CommandChecks;
use serde_json::Value as JsonValue;
pub(crate) use diagnostic_text::normalize_observation_text;
pub(crate) use diagnostic_text::normalize_tool_failure_text;
pub(crate) use diagnostic_text::strip_ansi_sequences;
use diagnostic_text::test_failure_evidence;

pub(super) fn semantic_sampling_signal(
    semantic_evidence: impl serde::Serialize,
    failure_signature: Option<String>,
) -> JsonValue {
    match failure_signature {
        Some(signature) => serde_json::json!({
            "kind": "semantic_evidence",
            "outcome": crate::session::turn_execution::SamplingToolOutcomeKind::Failure.as_str(),
            "failure_signature": signature,
            "semantic_evidence": semantic_evidence,
        }),
        None => serde_json::json!({
            "kind": "semantic_evidence",
            "semantic_evidence": semantic_evidence,
        }),
    }
}

pub(crate) fn semantic_evidence_sampling_signal(semantic_evidence: JsonValue) -> JsonValue {
    semantic_sampling_signal(semantic_evidence, None)
}

pub(crate) fn semantic_failure_sampling_signal(semantic_evidence: JsonValue) -> JsonValue {
    let failure_signature = format!(
        "tool-output-v1:{}",
        crate::tool_history::sha256(
            serde_json::to_vec(&semantic_evidence)
                .unwrap_or_default()
                .as_slice(),
        )
    );
    semantic_sampling_signal(semantic_evidence, Some(failure_signature))
}

fn canonical_output_evidence(raw_output: &[u8]) -> Vec<String> {
    vec![format!(
        "canonical-output-v1:{}",
        crate::tool_history::sha256(raw_output)
    )]
}

/// Only the output of a check is normalized. Any other output can be source text, a diff or
/// data, and its whitespace, values and metadata identify what was read.
pub(super) fn command_evidence(
    raw_output: &[u8],
    checks: Option<&CommandChecks>,
    failed: bool,
) -> Vec<String> {
    let Some(checks) = checks.filter(|checks| checks.has_checks()) else {
        return canonical_output_evidence(raw_output);
    };
    let tests = (failed && checks.has_tests()).then(|| test_failure_evidence(raw_output)).flatten();
    tests.unwrap_or_else(|| match std::str::from_utf8(raw_output) {
        Ok(text) => canonical_output_evidence(normalize_tool_failure_text(text).as_bytes()),
        Err(_) => canonical_output_evidence(raw_output),
    })
}

pub(super) fn command_failure_signature(semantic_evidence: &[String], exit_code: Option<i32>) -> String {
    format!(
        "command-failure-v1:{}",
        crate::tool_history::sha256(
            format!("exit_code={exit_code:?}\n{}", semantic_evidence.join("\n")).as_bytes()
        )
    )
}
