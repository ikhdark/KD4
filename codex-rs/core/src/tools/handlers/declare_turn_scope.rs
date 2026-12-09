use std::collections::BTreeMap;

use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde_json::json;

use crate::FunctionCallError;
use crate::session::turn_execution::declarations::TurnDeclaration;
use crate::session::turn_execution::declarations::submit;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;

pub(crate) struct DeclareTurnScopeHandler;

const TOOL_NAME: &str = "declare_turn_scope";

fn required_object(properties: BTreeMap<String, JsonSchema>) -> JsonSchema {
    let required = properties.keys().cloned().collect();
    JsonSchema::object(properties, Some(required), Some(false.into()))
}

impl ToolExecutor<ToolInvocation> for DeclareTurnScopeHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(TOOL_NAME)
    }

    fn spec(&self) -> ToolSpec {
        let decision = required_object(BTreeMap::from([
            (
                "id".into(),
                JsonSchema::string(Some(
                    "Stable decision identifier; use the same ID in request_user_input.".into(),
                )),
            ),
            (
                "question".into(),
                JsonSchema::string(Some(
                    "Exact question for request_user_input, or quote it verbatim in the final message for a message handoff.".into(),
                )),
            ),
            (
                "reason".into(),
                JsonSchema::string(Some(
                    "Why the decision belongs to the user and available evidence cannot settle it.".into(),
                )),
            ),
            (
                "handoff".into(),
                JsonSchema::string_enum(
                    vec![json!("request_user_input"), json!("message")],
                    Some("Use request_user_input when available and suitable; use message for explicit consent or when the tool is unavailable.".into()),
                ),
            ),
        ]));
        let parameters = required_object(BTreeMap::from([
            (
                "case_scope".into(),
                JsonSchema::array(
                    JsonSchema::string(None),
                    Some("Use an open-cases directory name when unique among observed cases. If multiple locations share the name, list each absolute case directory path, such as C:/KDR/open-cases/mobile/example; omit the ambiguous name. Use [] if none.".into()),
                ),
            ),
            (
                "qualification_intent".into(),
                JsonSchema::string_enum(
                    vec![
                        json!("none"),
                        json!("verification"),
                        json!("benchmark"),
                        json!("verification_and_benchmark"),
                    ],
                    Some("Verification and benchmark work required by the request and scope.".into()),
                ),
            ),
            (
                "affected_dependencies".into(),
                JsonSchema::array(
                    JsonSchema::string(None),
                    Some("Session-workspace-relative or absolute paths changed or expected to change, plus affected downstream dependency paths; [] if none.".into()),
                ),
            ),
            (
                "unresolved_user_decisions".into(),
                JsonSchema::array(
                    decision,
                    Some("Material decisions only the user can make; [] if none.".into()),
                ),
            ),
        ]));
        ToolSpec::Function(ResponsesApiTool {
            name: TOOL_NAME.into(),
            description: "Declare working coverage for this turn, not the authoritative scope. Derive all four fields from the request, applicable requirements, and work observed so far. Submit a complete snapshot, not a patch. Update it when cases, qualification intent, dependencies, or decisions change. Use it before dispatching an unresolved question and before completing the turn. Declarations and verification subsets cannot change, settle or supersede original obligations. The declaration does not ask the user, grant authorization, or count as verification evidence.".into(),
            strict: false,
            defer_loading: None,
            parameters,
            output_schema: None,
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            let ToolPayload::Function { arguments } = &invocation.payload else {
                return Err(FunctionCallError::RespondToModel(format!(
                    "{TOOL_NAME} requires function arguments"
                )));
            };
            let declaration = parse_arguments::<TurnDeclaration>(arguments)?;
            let result =
                submit(&invocation, declaration).map_err(FunctionCallError::RespondToModel)?;
            Ok(boxed_tool_output(JsonToolOutput::new(result)))
        })
    }
}

impl CoreToolRuntime for DeclareTurnScopeHandler {}
