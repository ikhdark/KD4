//! Owns the evidence that a cancelled search never launched.

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use super::FileSearchHandler;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SearchLaunch {
    NotAttempted,
    Launched,
}

impl FileSearchHandler {
    pub(crate) fn cancelled_before_launch_for(failure: &ToolFailure, call_id: &str) -> bool {
        failure.code == ToolFailureCode::Cancelled
            && failure.details.as_ref().is_some_and(|details| {
                details["file_search_launch"] == json!(SearchLaunch::NotAttempted)
                    && details["call_id"].as_str() == Some(call_id)
            })
    }
}

pub(crate) fn cancelled_before_launch(
    invocation: &ToolInvocation,
    handler_entered: bool,
) -> FunctionCallError {
    let mut failure = ToolFailure::no_effects(
        ToolFailureCode::Cancelled,
        "file search cancelled before launching ripgrep",
    );
    failure.details = Some(json!({
        "call_id": invocation.call_id,
        "file_search_launch": SearchLaunch::NotAttempted,
        "handler_entered": handler_entered,
    }));
    FunctionCallError::structured(failure)
}
