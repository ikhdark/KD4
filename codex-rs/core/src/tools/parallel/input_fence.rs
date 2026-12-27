//! Owns refusing a nested call whose authoring input has changed.

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::parallel::workspace_hooks::TOOL_HOOK_EFFECTS;
use crate::tools::parallel::workspace_hooks::TOOL_HOOK_ENTERED;

const INPUT_CHANGED: &str =
    "Input changed before dispatch. Preserve completed results and incorporate the new input before continuing in a new cell. Do not replay prior effects.";

const INPUT_CHANGED_KIND: &str = "input_changed_decision_required";

/// Whether the envelope a script failed with is this refusal: new input
/// stopped the script, no call failed.
pub(in crate::tools) fn is_input_change_refusal(error_body: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(error_body.lines().next().unwrap_or_default())
        .is_ok_and(|error| error.pointer("/tool_failure/details/type")
            .is_some_and(|kind| kind == INPUT_CHANGED_KIND))
}

// Steering can win before packet admission, while waiting on a pre-hook,
// or at the final handler fence. Never certify earlier hook effects as absent.
pub(in crate::tools) fn input_change_refusal(
    cell_id: &str,
    authoring_epoch: u64,
    current_epoch: u64,
    runtime_call_id: Option<&str>,
) -> codex_protocol::tool_failure::ToolFailure {
    use codex_protocol::tool_failure::{ToolDispatchState, ToolFailure, ToolFailureCode};

    let message = INPUT_CHANGED;
    let hook_entered = TOOL_HOOK_EFFECTS.try_with(|effects|
        effects.load(std::sync::atomic::Ordering::Acquire) & TOOL_HOOK_ENTERED != 0
    ).unwrap_or(false);
    let mut failure = if hook_entered {
        ToolFailure::new(ToolFailureCode::StaleInput, message)
    } else {
        ToolFailure::no_effects(ToolFailureCode::StaleInput, message)
    };
    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
    let mut details = serde_json::json!({
        "type": INPUT_CHANGED_KIND, "started": false,
        "cell_id": cell_id, "authoring_epoch": authoring_epoch, "current_epoch": current_epoch,
    });
    if let Some(call_id) = runtime_call_id {
        details["runtime_tool_call_id"] = call_id.into();
    }
    failure.details = Some(details);
    failure
}

pub(in crate::tools::parallel) fn admit_code_mode_user_intent<T>(
    session: &Session,
    intent: Option<&(String, u64)>,
    admit: impl FnOnce() -> T,
) -> Result<T, FunctionCallError> {
    let Some((cell_id, epoch)) = intent else {
        return Ok(admit());
    };
    session
        .input_queue
        .admit_code_mode_tool(*epoch, admit)
        .map_err(|current_epoch| {
            FunctionCallError::structured(input_change_refusal(cell_id, *epoch, current_epoch, None))
        })
}
