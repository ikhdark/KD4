use crate::JsonSchema;
use crate::SwitchNeed;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use codex_utils_output_truncation::adaptive_output_budget_description;
use std::collections::BTreeMap;

const WAIT_CELL_ID_DESCRIPTION: &str = "Identifier of the running exec cell.";
const WAIT_TERMINATE_DESCRIPTION: &str =
    "True stops the running exec cell; false or omitted waits for output.";

fn wait_output_budget_description() -> String {
    format!(
        "Output budget for this and later waits. Omit to keep the current budget (initially the exec budget). {}; explicit requests are capped at {} tokens.",
        adaptive_output_budget_description(),
        codex_code_mode_protocol::MAX_OUTPUT_TOKENS_PER_EXEC_CALL
    )
}

fn wait_description() -> String {
    format!(
        "Resumes a live `{}` cell and returns its new output or completion. {}",
        codex_code_mode_protocol::PUBLIC_TOOL_NAME,
        codex_code_mode_protocol::build_wait_tool_description().trim()
    )
}

pub fn create_wait_tool() -> ToolSpec {
    let properties = BTreeMap::from([
        (
            "cell_id".to_string(),
            JsonSchema::string(Some(WAIT_CELL_ID_DESCRIPTION.to_string())),
        ),
        (
            "max_tokens".to_string(),
            JsonSchema {
                minimum: Some(serde_json::Number::from(0_u64)),
                ..JsonSchema::integer(Some(wait_output_budget_description()))
            },
        ),
        (
            "terminate".to_string(),
            JsonSchema::switch(SwitchNeed::Action, Some(WAIT_TERMINATE_DESCRIPTION.to_string())),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: codex_code_mode_protocol::WAIT_TOOL_NAME.to_string(),
        description: wait_description(),
        strict: false,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["cell_id".to_string()]),
            Some(false.into()),
        ),
        output_schema: None,
        defer_loading: None,
    })
}

