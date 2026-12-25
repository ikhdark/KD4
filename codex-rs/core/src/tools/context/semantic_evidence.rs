//! Output identity, lineage and normalized failure evidence for sampling and repair.
mod declared_lineage;
mod diagnostic_text;

use serde_json::Value as JsonValue;
pub(crate) use declared_lineage::declared_file_lineage_evidence;
pub(crate) use declared_lineage::declared_lineage_evidence;
pub(crate) use diagnostic_text::normalize_observation_text;
pub(crate) use diagnostic_text::normalize_tool_failure_text;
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

pub(crate) fn command_evidence(
    raw_output: &[u8],
    command: Option<&str>,
    outcome: codex_tools::ToolOutputOutcome,
) -> Vec<String> {
    // Only a recognized validation producer may normalize diagnostic framing.
    // Ordinary reads, including their whitespace, identify the exact source.
    let Some(crate::validation::ValidationClassification::Validation { leaves, .. }) =
        command.map(crate::validation::classify_validation_script)
    else {
        return canonical_output_evidence(raw_output);
    };
    if outcome == codex_tools::ToolOutputOutcome::Failure
        && leaves.iter().any(|leaf| leaf.operation == crate::validation::ValidationOperation::Test)
    {
        return test_failure_evidence(raw_output)
            .unwrap_or_else(|| canonical_output_evidence(raw_output));
    }
    validation_diagnostic_evidence(raw_output)
}

// Validation success does not make diagnostic owners or source whitespace
// disposable. Share the failure path's conservative framing normalization.
fn validation_diagnostic_evidence(raw_output: &[u8]) -> Vec<String> {
    match std::str::from_utf8(raw_output) {
        Ok(text) => canonical_output_evidence(normalize_tool_failure_text(text).as_bytes()),
        Err(_) => canonical_output_evidence(raw_output),
    }
}

pub(super) fn command_failure_signature(semantic_evidence: &[String], exit_code: Option<i32>) -> String {
    format!(
        "command-failure-v1:{}",
        crate::tool_history::sha256(
            format!("exit_code={exit_code:?}\n{}", semantic_evidence.join("\n")).as_bytes()
        )
    )
}

pub(crate) fn declared_validation_metadata(
    validation: &codex_protocol::validation::ValidationCommandContext,
) -> JsonValue {
    serde_json::json!({
        "covered_paths": validation.covered_paths,
        "coverage_status": codex_protocol::validation::ValidationTerminalStatus::Unverified,
    })
}

pub(crate) fn attach_command_validation(
    signal: &mut JsonValue,
    raw_output: &[u8],
    validation: Option<&crate::validation::CommandValidation>,
    exit_code: Option<i32>,
    terminal: bool,
) {
    let Some(validation) = validation else { return };
    signal["command_validation"] = validation.signal();
    signal["command_validation"]["compile"] = serde_json::json!(validation.execution_context.as_ref()
        .and_then(|context| context.command.split_first())
        .is_some_and(|(program, args)| {
            crate::validation::classify_validation_policy(
                &codex_command_analysis::command_shape::CommandInvocation::Argv {
                    program: program.clone(), args: args.to_vec(),
                },
            ) == crate::validation::ValidationPolicyClassification::TargetedCompilation
        }));
    if !terminal || !validation.is_validation() {
        return;
    }
    let failed = exit_code != Some(0);
    let evidence = if failed {
        validation
            .is_test()
            .then(|| test_failure_evidence(raw_output))
            .flatten()
            .unwrap_or_else(|| validation_diagnostic_evidence(raw_output))
    } else {
        validation_diagnostic_evidence(raw_output)
    };
    signal["semantic_evidence"] = serde_json::json!(evidence);
    if failed {
        signal["failure_signature"] =
            serde_json::json!(command_failure_signature(&evidence, exit_code));
    } else {
        if let Some(lineage) = declared_lineage_evidence(raw_output) {
            signal["declared_lineage"] = lineage;
        }
    }
}
