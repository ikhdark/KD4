//! Owns refusing a nested call whose authoring input has changed.

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::parallel::workspace_hooks::dispatch_hook_entered;

const INPUT_CHANGED: &str =
    "Input changed before dispatch. Preserve completed results and incorporate the new input before continuing in a new cell. Do not replay prior effects.";

const INPUT_CHANGED_KIND: &str = "input_changed_decision_required";

/// Whether the envelope a script failed with is this refusal: new input
/// stopped the script, no call failed.
pub(in crate::tools) fn is_input_change_refusal(error_body: &str) -> bool {
    // Helper evidence may carry megabytes of unrelated command output.
    #[derive(serde::Deserialize)]
    struct Envelope { tool_failure: Failure }
    #[derive(serde::Deserialize)]
    struct Failure { details: Details }
    #[derive(serde::Deserialize)]
    struct Details { r#type: String }

    serde_json::from_str::<Envelope>(error_body.lines().next().unwrap_or_default())
        .is_ok_and(|error| error.tool_failure.details.r#type == INPUT_CHANGED_KIND)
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
    let mut failure = if dispatch_hook_entered() {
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
