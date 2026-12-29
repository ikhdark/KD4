//! Owns what the result of a launch tells the turn about the checks in it.

use codex_code_mode::command_outcome::CommandOutcome;
use codex_command_analysis::checks::CommandChecks;
use codex_command_analysis::shell_output_summary::first_diagnosis;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

use super::semantic_evidence::command_evidence;
use super::semantic_evidence::command_failure_signature;
use super::semantic_evidence::strip_ansi_sequences;

// Fields of the sampling signal.
const CHECKS: &str = "command_checks";
const FAILURE: &str = "check_failure";

const EXCERPT_CHARS: usize = 200;

/// How a launch with checks ended without passing.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct CheckFailure {
    pub(crate) end: CheckEnd,
    /// The first diagnosis in its output, or its last line if none is known, on one line.
    pub(crate) excerpt: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CheckEnd {
    ExitCode(i32),
    Stopped,
    #[default]
    Unknown,
}

impl CheckFailure {
    fn of(output: &[u8], exit_code: Option<i32>, facts: CommandOutcome) -> Self {
        let end = match exit_code {
            _ if facts.shutdown.is_some() => CheckEnd::Stopped,
            Some(code) if !facts.failure => CheckEnd::ExitCode(code),
            _ => CheckEnd::Unknown,
        };
        Self { end, excerpt: excerpt(output) }
    }
}

fn excerpt(output: &[u8]) -> Option<String> {
    let output = strip_ansi_sequences(&String::from_utf8_lossy(output));
    let lines = output.lines().map(str::trim).collect::<Vec<_>>();
    let text = match first_diagnosis(&output).as_slice() {
        // Lines that only draw say nothing on their own.
        [] => lines.iter().rfind(|line| line.contains(char::is_alphanumeric))?.to_string(),
        // PowerShell draws a margin before the message of an error.
        found => found.iter().map(|&line| lines[line].trim_start_matches("| ")).collect::<Vec<_>>().join(" "),
    };
    Some(match text.char_indices().nth(EXCERPT_CHARS) {
        Some((end, _)) => format!("{} …", text[..end].trim_end()),
        None => text,
    })
}

/// Adds the checks of a launch to its signal and, once it has ended, their result.
pub(crate) fn attach_checks(
    signal: &mut JsonValue,
    output: &[u8],
    checks: Option<&CommandChecks>,
    exit_code: Option<i32>,
    facts: CommandOutcome,
) {
    let Some(checks) = checks else { return };
    signal[CHECKS] = serde_json::json!(checks);
    if !facts.closed() || !checks.has_checks() {
        return;
    }
    let failed = facts.validation_passed() != Some(true);
    let evidence = command_evidence(output, Some(checks), failed);
    signal["semantic_evidence"] = serde_json::json!(evidence);
    if failed {
        signal["failure_signature"] = serde_json::json!(command_failure_signature(&evidence, exit_code));
        signal[FAILURE] = serde_json::json!(CheckFailure::of(output, exit_code, facts));
    }
}

/// Collecting the result of a launch does not make its checks again.
pub(crate) fn detach_checks(signal: &mut JsonValue) {
    if let Some(fields) = signal.as_object_mut() {
        fields.remove(CHECKS);
    }
}

pub(crate) fn checks_in(signal: &JsonValue) -> Option<CommandChecks> {
    CommandChecks::deserialize(signal.get(CHECKS)?).ok()
}

pub(crate) fn check_failure_in(signal: &JsonValue) -> Option<CheckFailure> {
    CheckFailure::deserialize(signal.get(FAILURE)?).ok()
}
