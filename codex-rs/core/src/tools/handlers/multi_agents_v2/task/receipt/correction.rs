//! Reopen only the bound turn's last source-refused report, never a seal or host evidence.

use std::collections::{BTreeMap, BTreeSet};

use codex_agent_task_store::{AgentTask, AttemptId};
use serde::Deserialize;

use crate::FunctionCallError;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::{ParsedFunctionArguments, deserialize_argument_value, parse_arguments};

use super::{SubmitAgentReceiptArgs, receipt_validation_refusal, sources};

const MAX_BYTES: usize = 64 * 1024;
const RECHECK: &str = concat!(
    "This turn only, recheck and seal the same report with agent_task/submit_receipt using only ",
    "draft_id and citation_paths. Map exact unresolved paths (without line numbers) to verified full paths, ",
    "or use {} after obtaining missing reads. All occurrences in summary and evidence change together. ",
    "For any other change, submit a full receipt.",
);
const STALE: &str = "No active source-refused draft matches that draft_id in this turn.";
const INVALID: &str = "Correction must change only unresolved citation paths, preserve every citation and fit in 64 KiB.";
const RECOVER: &str = "Use the latest refusal's draft_id and exact path spellings, or submit a full receipt if still active.";

// Keep one bounded worker input, not the derived draft with resolved evidence.
// Reopening goes back through the ordinary admission, read and store checks.
pub(super) struct Pending {
    id: String,
    attempt: AttemptId,
    arguments: String,
    unresolved: BTreeSet<String>,
}

pub(super) fn offer(
    turn: &TurnContext,
    task: &AgentTask,
    arguments: &str,
    unresolved: BTreeSet<String>,
    recovery: &str,
) -> String {
    if arguments.len() > MAX_BYTES || task.current_attempt.state.is_terminal() {
        return recovery.into();
    }
    let id = uuid::Uuid::new_v4().to_string();
    let action = format!("draft_id={id}. {RECHECK} {recovery}");
    turn.extension_data.insert(Pending {
        id,
        attempt: task.current_attempt.attempt_id,
        arguments: arguments.to_owned(),
        unresolved,
    });
    action
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Correction {
    draft_id: String,
    citation_paths: BTreeMap<String, String>,
}

fn refused(reason: &str) -> FunctionCallError {
    receipt_validation_refusal("receipt_correction", reason.into(), RECOVER)
}

pub(super) enum Submission {
    Full(SubmitAgentReceiptArgs),
    Correct(Correction),
}

pub(super) fn decode(payload: &ToolPayload) -> Result<Submission, FunctionCallError> {
    let parsed = ParsedFunctionArguments::from_payload(payload)
        .ok_or_else(super::super::super::schema::unsupported_payload)?;
    let input = parsed.checked_value().map_err(|error| FunctionCallError::structured(error.clone()))?;
    if input.get("draft_id").is_some() {
        deserialize_argument_value(input).map(Submission::Correct)
    } else {
        deserialize_argument_value(input).map(Submission::Full)
    }
}

pub(super) fn resolve(
    submission: Submission,
    turn: &TurnContext,
    task: &AgentTask,
    arguments: &mut String,
) -> Result<SubmitAgentReceiptArgs, FunctionCallError> {
    let correction = match submission {
        Submission::Full(args) => {
            turn.extension_data.remove::<Pending>();
            return Ok(args);
        }
        Submission::Correct(correction) => correction,
    };
    if arguments.len() > MAX_BYTES {
        return Err(refused(INVALID));
    }
    let pending = turn.extension_data.get::<Pending>().filter(|draft| {
        draft.id == correction.draft_id && draft.attempt == task.current_attempt.attempt_id
            && !task.current_attempt.state.is_terminal()
    }).ok_or_else(|| refused(STALE))?;
    let mut args: SubmitAgentReceiptArgs = parse_arguments(&pending.arguments)?;
    let paths = correction.citation_paths;
    if paths.is_empty() {
        arguments.clone_from(&pending.arguments);
        return Ok(args);
    }
    if paths.iter().any(|(from, to)| from == to || !pending.unresolved.contains(from)) {
        return Err(refused(INVALID));
    }
    let mut remaining = MAX_BYTES;
    let evidence = args.criterion_results.iter_mut().filter_map(|row| row.evidence.as_mut());
    for text in std::iter::once(&mut args.summary).chain(evidence) {
        let mut out = String::new();
        let mut end = 0;
        let mut expected = Vec::new();
        for (path, lines) in sources::citations(text) {
            let name = path.as_str();
            let target = paths.get(name).map(String::as_str).unwrap_or(name);
            remaining = remaining.checked_sub(target.len()).ok_or_else(|| refused(INVALID))?;
            out.push_str(&text[end..path.start()]);
            out.push_str(target);
            expected.push((target, lines));
            end = path.end();
        }
        out.push_str(&text[end..]);
        // A malformed replacement must never make a citation disappear or change its lines.
        if !sources::citations(&out).map(|(path, lines)| (path.as_str(), lines)).eq(expected) {
            return Err(refused(INVALID));
        }
        *text = out;
    }
    *arguments = serde_json::to_string(&args).map_err(|_| refused(INVALID))?;
    if arguments.len() > MAX_BYTES {
        return Err(refused(INVALID));
    }
    Ok(args)
}
