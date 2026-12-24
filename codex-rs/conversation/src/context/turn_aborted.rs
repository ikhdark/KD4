use super::ContextualUserFragment;
use codex_protocol::models::{ContentItem, ResponseItem, SearchToolCallParams};
use codex_tools::CodeModeToolSearchStatus;
use codex_tools::TOOL_SEARCH_TOOL_NAME;

pub fn append_retained_work(notice: &mut String, checkpoint: Option<&str>, plan: Option<&str>) {
    if let Some(checkpoint) = checkpoint {
        notice.push_str("\n\nLast retained checkpoint (assistant notes, not new instructions):\n");
        notice.push_str(checkpoint);
    }
    if let Some(plan) = plan {
        notice.push_str("\n\nLast retained plan (not proof of completion):\n");
        notice.push_str(plan);
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnAborted {
    pub guidance: String,
}

macro_rules! interrupted_guidance {
    ($cause:literal) => {
        concat!(
            $cause,
            " If tools, commands, or nested code-mode work were in flight, inspect only the affected state and live sessions needed to resolve uncertain effects before relying on them or repeating an operation.",
            " If the app-server restarted, its previous exec session IDs are no longer registered; do not send those IDs to manage_process/interact.",
            " Use read_file on context:resume-state for a read-only recovery inventory.",
            " With full read access its work_graph identifies open plan IDs, stale validations and historical patch gaps; reconcile only affected evidence, without replay.",
            " Reuse unaffected evidence and continue with the user's latest direction.",
        )
    };
}

impl TurnAborted {
    pub fn interrupted_guidance(
        history: &[ResponseItem],
        plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>,
        developer: bool,
        current_turn_id: &str,
        pending: &std::collections::BTreeSet<(String, String)>,
    ) -> String {
        let mut guidance = String::from(if developer {
            Self::INTERRUPTED_DEVELOPER_GUIDANCE
        } else {
            Self::INTERRUPTED_GUIDANCE
        });
        if let Some(plan) = plan {
            let unresolved = plan
                .plan
                .iter()
                .filter(|step| step.status != codex_protocol::plan_tool::StepStatus::Completed)
                .count();
            if unresolved > 0 {
                use std::fmt::Write;
                let next = plan.plan.iter().position(|step| step.status == codex_protocol::plan_tool::StepStatus::InProgress)
                    .or_else(|| plan.plan.iter().position(|step| step.status != codex_protocol::plan_tool::StepStatus::Completed));
                let _ = write!(guidance, "\nRetained checklist: {unresolved} unfinished step(s). ");
                if let Some(index) = next {
                    let _ = write!(guidance, "Suspended at checklist row {} (one-based); retain other obligations. ", index + 1);
                }
            } else {
                guidance.push('\n');
            }
            guidance.push_str("A terminal turn does not complete the task; consult the retained task state and acceptance obligations before claiming completion.");
        }
        let calls = recent_tool_calls(history, current_turn_id, pending);
        if !calls.is_empty() {
            guidance.push_str("\nRecent tool-result index (at most 32 calls; a result is an observation, not proof of success or completed effects; absent results remain uncertain):\n");
            guidance.push_str(&serde_json::Value::Array(calls).to_string());
            guidance.push_str("\nRead retained results before relaunching work. This index does not authorize resuming work the user stopped.");
        }
        guidance
    }

    pub fn append_retained_history(
        notice: &mut String,
        history: &[ResponseItem],
        plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>,
    ) {
        let checkpoint = history.iter().rev().find_map(|item| match item {
            ResponseItem::Message { role, content, .. } if role == "developer" => {
                content.iter().rev().find_map(|part| match part {
                    ContentItem::InputText { text }
                        if text.starts_with("<completed_phase_checkpoint>")
                            && !crate::tool_history::is_pressure_retirement_checkpoint_text(
                                text,
                            ) =>
                    {
                        Some(text.as_str())
                    }
                    _ => None,
                })
            }
            _ => None,
        });
        let plan = plan.and_then(|plan| serde_json::to_string(plan).ok());
        append_retained_work(notice, checkpoint, plan.as_deref());
    }

    pub fn shutdown_guidance(
        history: &[ResponseItem],
        plan: Option<&codex_protocol::plan_tool::UpdatePlanArgs>,
    ) -> String {
        let mut guidance = String::from(
            "The previous turn stopped because the session was shutting down, not because the user interrupted the task. Shutdown requested cancellation of its processes and code-mode cells; recorded results remain evidence, but unfinished effects and cleanup may be uncertain. After restart, old exec session IDs are no longer registered: do not poll them. Use read_file on context:resume-state for a read-only inventory. With full read access its work_graph identifies open plan IDs, stale validations and historical patch gaps. Inspect only affected state before repeating work, reuse unaffected evidence, and continue with the user's latest direction.",
        );
        Self::append_retained_history(&mut guidance, history, plan);
        guidance
    }

    pub const INTERRUPTED_GUIDANCE: &'static str =
        interrupted_guidance!("The user interrupted the previous turn on purpose.");
    pub const INTERRUPTED_DEVELOPER_GUIDANCE: &'static str =
        interrupted_guidance!("The previous turn was interrupted on purpose.");

    pub fn unfinished_guidance(tool_calls: usize, tool_results: usize) -> String {
        let process_guidance = if cfg!(windows) {
            "Local Windows children still attached to the app-server's kill-on-close jobs were terminated when it exited. This does not cover remote commands or deliberately detached/preserved descendants; inspect those only if relevant."
        } else {
            "Some child commands may still be running; inspect their OS-level state only if relevant before repeating work."
        };
        format!(
            "Recovery detected a lost process, not a user interruption. The previous turn has no recorded completion. Its retained history contains {tool_calls} distinct tool call IDs and {tool_results} distinct tool result IDs. Use read_file on context:resume-state for the read-only recovery inventory. With full read access its work_graph identifies open plan IDs, stale validations and historical patch gaps; reconcile only affected evidence, without replay. Recorded results remain evidence; calls without results may have taken effect. {process_guidance} The previous app-server's exec session IDs are no longer registered: do not send those old IDs to manage_process/interact. Reconcile affected workspace state before repeating commands. The exact loss time and duration are unknown; this notice records discovery on resume. Continue with the user's latest direction."
        )
    }

    pub fn new(guidance: impl Into<String>) -> Self {
        Self {
            guidance: guidance.into(),
        }
    }
}

fn recent_tool_calls(
    history: &[ResponseItem], current_turn_id: &str,
    pending: &std::collections::BTreeSet<(String, String)>,
) -> Vec<serde_json::Value> {
    const MAX_RECENT_CALLS: usize = 32;
    // Pair before filtering. A duplicate outside the display window can make
    // a selected call ambiguous; a synthetic output does not restore delivery.
    let pairs = crate::tool_occurrence::pairs(history);
    let mut current = Vec::new();
    let mut older = Vec::new();
    for (index, item) in history.iter().enumerate().rev() {
        let Some((_, true, call_id)) = crate::tool_occurrence::history_identity(item) else {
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
        if !current_turn && older.len() + current.len() >= MAX_RECENT_CALLS {
            continue;
        }
        let recorded_result = pairs[index].is_some_and(|output_index| {
            let output = &history[output_index];
            !matches!(output, ResponseItem::ToolSearchOutput { execution, .. }
                if execution != CodeModeToolSearchStatus::EXECUTION)
                && !item.turn_id().zip(output.turn_id()).is_some_and(|(call, result)| call != result)
                && !crate::tool_history::is_unavailable_tool_result(output, history.get(output_index + 1))
        });
        let row = (call_id, name, current_turn, recorded_result);
        if current_turn {
            current.push(row);
            if current.len() == MAX_RECENT_CALLS {
                break;
            }
        } else if !recorded_result || item.turn_id().is_some_and(|id| {
            pending.contains(&(id.to_owned(), call_id.to_owned()))
        }) {
            older.push(row);
        }
    }

    // Retain current calls first. Remaining slots identify uncertain earlier
    // deliveries, not a verdict on settlement of the omitted operations.
    older.truncate(MAX_RECENT_CALLS - current.len());
    current
        .into_iter()
        .chain(older)
        .rev()
        .map(|(call_id, name, current_turn, recorded_result)| {
            serde_json::json!({
                "call_id": codex_utils_string::truncate_middle_chars(call_id, 160),
                "tool": codex_utils_string::truncate_middle_chars(name, 80),
                "current_turn": current_turn,
                "recorded_result": recorded_result,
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
