//! Function contracts shared by the collaboration handlers.
use codex_agent_task_store::AgentStatusClaim;
use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use crate::FunctionCallError;
use crate::tools::context::ToolPayload;

// The bootstrap suggests ordinary outcomes. The receipt tool also accepts
// violated and abandoned; neither is an ordinary completion template.
pub(super) const RECEIPT_TEMPLATE_STATUSES: [AgentStatusClaim; 4] = [
    AgentStatusClaim::Completed,
    AgentStatusClaim::NeedsMain,
    AgentStatusClaim::Blocked,
    AgentStatusClaim::Failed,
];

pub(super) fn function_spec(name: &str, description: &str, parameters: JsonSchema) -> ToolSpec {
    ToolSpec::Function(ResponsesApiTool {
        name: name.to_string(),
        description: description.to_string(),
        strict: false,
        defer_loading: None,
        parameters,
        output_schema: None,
    })
}

pub(super) fn object_schema<const N: usize>(
    properties: [(&str, JsonSchema); N],
    required: &[&str],
) -> JsonSchema {
    JsonSchema::object(
        properties
            .into_iter()
            .map(|(name, schema)| (name.to_string(), schema))
            .collect(),
        Some(required.iter().map(|name| (*name).to_string()).collect()),
        Some(false.into()),
    )
}

pub(crate) fn function_arguments(payload: ToolPayload) -> Result<String, FunctionCallError> {
    match payload {
        ToolPayload::Function { arguments } => Ok(arguments),
        _ => Err(unsupported_payload()),
    }
}

pub(super) fn unsupported_payload() -> FunctionCallError {
    FunctionCallError::RespondToModel("collab handler received unsupported payload".to_string())
}
