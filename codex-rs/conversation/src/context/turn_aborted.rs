use super::ContextualUserFragment;
use codex_protocol::models::{ResponseItem, SearchToolCallParams};
use codex_tools::CodeModeToolSearchStatus;
use codex_tools::TOOL_SEARCH_TOOL_NAME;

const LAST_PLAN_HEADING: &str = "\n\nLast retained plan (not proof of completion):\n";

#[derive(Debug, Clone, PartialEq)]
pub struct TurnAborted {
    pub guidance: String,
}

const INTERRUPTED: &str = "The previous turn was interrupted on purpose.";
const NOTHING_IN_FLIGHT: &str = " No call above lacks a result and no process is running.";
const NO_FINAL_RESULT: &str = " No final result for: ";
const STILL_RUNNING: &str = " Still running: ";
const STOPPED_AGENTS: &str = " Its agents were told to stop too and keep their work; followup_task continues one: ";
const CHECK_EFFECTS: &str = " They may have taken effect: check before repeating them; read_file on context:resume-state has the full inventory.";
const AFTER_INTERRUPTION: &str = " Follow the user's latest direction; this notice does not authorize resuming work the user stopped.";
const REPLY_LOST: &str = "The provider stream ended before completion, not at the user's request. Outcome and usage are unknown; automatic replay stopped. Treat partial output as unfinished.";
/// Stays in history, so it must be true while the turn goes on and after it ended.
const REPLY_LOST_TURN_GOES_ON: &str = "The provider stream of the previous request ended before completion, not at the user's request. Its outcome and usage are unknown. KD4 went on from here by itself with one new request. The completed items above stand, and unfinished output of the lost reply was discarded: go on from them without repeating finished work or text. At that moment:";
const RECONCILE_OPEN_WORK: &str = " Reuse recorded results and reconcile uncertain effects and live work with their owners before repeating anything.";
const SHUT_DOWN: &str = "The previous turn ended because the session shut down, not because the user stopped it.";
const APP_LOST: &str = "The app closed unexpectedly during the previous turn; the user did not stop it.";
const EFFECTS_UNCERTAIN: &str = " Its processes and cells were ended with it, except remote or detached ones; unfinished work and cleanup may have taken effect in part. Check effects before repeating anything; read_file on context:resume-state has the inventory. Continue with the user's latest direction.";

impl TurnAborted {
    /// States what the runtime knows: calls without a final result, processes still alive and
    /// the names of the agents that were stopped with the turn.
    pub fn interrupted_guidance(
        history: &[ResponseItem],
        plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>,
        current_turn_id: &str,
        pending: &std::collections::BTreeSet<(String, String)>,
        running: &[serde_json::Value],
        stopped_agents: &str,
    ) -> String {
        let mut guidance = String::from(INTERRUPTED);
        if push_open_work(&mut guidance, unfinished_calls(history, current_turn_id, pending), running) {
            guidance.push_str(CHECK_EFFECTS);
        }
        if !stopped_agents.is_empty() {
            guidance.push_str(STOPPED_AGENTS);
            guidance.push_str(stopped_agents);
            guidance.push('.');
        }
        guidance.push_str(AFTER_INTERRUPTION);
        push_checklist(&mut guidance, plan);
        guidance
    }

    /// The provider's reply was lost, and the turn ended or went on by itself: the same facts as
    /// for a user stop.
    pub fn reply_lost_guidance(
        goes_on: bool,
        history: &[ResponseItem],
        plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>,
        current_turn_id: &str,
        pending: &std::collections::BTreeSet<(String, String)>,
        running: &[serde_json::Value],
    ) -> String {
        let mut guidance = String::from(if goes_on { REPLY_LOST_TURN_GOES_ON } else { REPLY_LOST });
        push_open_work(&mut guidance, unfinished_calls(history, current_turn_id, pending), running);
        guidance.push_str(RECONCILE_OPEN_WORK);
        push_checklist(&mut guidance, plan);
        guidance
    }

    pub fn append_retained_plan(
        notice: &mut String,
        plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>,
    ) {
        if let Some(plan) = plan.and_then(|plan| serde_json::to_string(plan).ok()) {
            notice.push_str(LAST_PLAN_HEADING);
            notice.push_str(&plan);
        }
    }

    pub fn shutdown_guidance(
        history: &[ResponseItem],
        plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>,
        current_turn_id: &str,
        pending: &std::collections::BTreeSet<(String, String)>,
    ) -> String {
        let mut guidance = String::from(SHUT_DOWN);
        push_calls(&mut guidance, unfinished_calls(history, current_turn_id, pending));
        guidance.push_str(EFFECTS_UNCERTAIN);
        Self::append_retained_plan(&mut guidance, plan);
        guidance
    }

    /// A turn whose process disappeared. `without_result` are its calls that recorded no result.
    pub fn unfinished_guidance(without_result: &[&str]) -> String {
        let mut guidance = String::from(APP_LOST);
        push_calls(
            &mut guidance,
            without_result.iter().take(MAX_UNFINISHED_CALLS).map(|id| serde_json::json!(shown_call_id(id))).collect(),
        );
        if let Some(more) = without_result.len().checked_sub(MAX_UNFINISHED_CALLS).filter(|more| *more > 0) {
            guidance.push_str(&format!(" And {more} more."));
        }
        guidance.push_str(EFFECTS_UNCERTAIN);
        guidance
    }

    pub fn new(guidance: impl Into<String>) -> Self {
        Self {
            guidance: guidance.into(),
        }
    }
}

const MAX_UNFINISHED_CALLS: usize = 32;

fn shown_call_id(call_id: &str) -> String {
    codex_utils_string::truncate_middle_chars(call_id, 160)
}

/// Names what was in flight. False when nothing was.
fn push_open_work(guidance: &mut String, calls: Vec<serde_json::Value>, running: &[serde_json::Value]) -> bool {
    if calls.is_empty() && running.is_empty() {
        guidance.push_str(NOTHING_IN_FLIGHT);
        return false;
    }
    push_calls(guidance, calls);
    if !running.is_empty() {
        guidance.push_str(STILL_RUNNING);
        guidance.push_str(&serde_json::json!(running).to_string());
        guidance.push('.');
    }
    true
}

fn push_checklist(guidance: &mut String, plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>) {
    use codex_protocol::plan_tool::StepStatus;
    use std::fmt::Write;
    let Some(plan) = plan else { return };
    let unresolved = plan.plan.iter().filter(|step| step.status != StepStatus::Completed).count();
    if unresolved == 0 {
        return;
    }
    let next = plan.plan.iter().position(|step| step.status == StepStatus::InProgress)
        .or_else(|| plan.plan.iter().position(|step| step.status != StepStatus::Completed));
    let _ = write!(guidance, "\nRetained checklist: {unresolved} unfinished step(s).");
    if let Some(index) = next {
        let _ = write!(guidance, " Suspended at checklist row {} (one-based); retain other obligations.", index + 1);
    }
}

fn push_calls(guidance: &mut String, calls: Vec<serde_json::Value>) {
    if !calls.is_empty() {
        guidance.push_str(NO_FINAL_RESULT);
        guidance.push_str(&serde_json::Value::Array(calls).to_string());
        guidance.push('.');
    }
}

/// The latest calls without a recorded result, or with work that outlived it.
fn unfinished_calls(
    history: &[ResponseItem], current_turn_id: &str,
    pending: &std::collections::BTreeSet<(String, String)>,
) -> Vec<serde_json::Value> {
    // Pair before filtering. A duplicate outside the display window can make
    // a selected call ambiguous; a synthetic output does not restore delivery.
    let pairs = crate::tool_occurrence::pairs(history);
    let mut current = Vec::new();
    let mut older = Vec::new();
    for (index, item) in history.iter().enumerate().rev() {
        let Some((_, true, call_id)) = crate::tool_occurrence::identity(item) else {
            continue;
        };
        let name = match item {
            ResponseItem::FunctionCall { name, .. } | ResponseItem::CustomToolCall { name, .. } => {
                name.as_str()
            }
            // Match router admission: malformed searches are recorded but not dispatched.
            ResponseItem::ToolSearchCall {
                execution,
                arguments,
                ..
            } if execution == CodeModeToolSearchStatus::EXECUTION
                && <SearchToolCallParams as serde::Deserialize>::deserialize(arguments).is_ok() =>
            {
                TOOL_SEARCH_TOOL_NAME
            }
            _ => continue,
        };
        let current_turn = item.turn_id() == Some(current_turn_id);
        if !current_turn && older.len() + current.len() >= MAX_UNFINISHED_CALLS {
            continue;
        }
        let recorded_result = pairs[index].is_some_and(|output_index| {
            let output = &history[output_index];
            !matches!(output, ResponseItem::ToolSearchOutput { execution, .. }
                if execution != CodeModeToolSearchStatus::EXECUTION)
                && !item.turn_id().zip(output.turn_id()).is_some_and(|(call, result)| call != result)
                && !crate::tool_history::is_unavailable_tool_result(output, history.get(output_index + 1))
        });
        // A cell or command can return a handle first: its call has a result while its work goes on.
        if recorded_result && !item.turn_id().is_some_and(|id| {
            pending.contains(&(id.to_owned(), call_id.to_owned()))
        }) {
            continue;
        }
        if current_turn {
            current.push((call_id, name));
            if current.len() == MAX_UNFINISHED_CALLS {
                break;
            }
        } else {
            older.push((call_id, name));
        }
    }

    // Calls of the interrupted turn come first when not all fit.
    older.truncate(MAX_UNFINISHED_CALLS - current.len());
    current
        .into_iter()
        .chain(older)
        .rev()
        .map(|(call_id, name)| {
            serde_json::json!({
                "call_id": shown_call_id(call_id),
                "tool": codex_utils_string::truncate_middle_chars(name, 80),
            })
        })
        .collect()
}

impl ContextualUserFragment for TurnAborted {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        codex_context_fragments::user_context::TURN_ABORTED
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(format!("\n{}\n", self.guidance))
    }
}
