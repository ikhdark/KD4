//! What an offline run replaces in its threads: the model service and, on request, tool results.
//!
//! Everything else in the turn is the production code. `codex debug run-turn` is the only caller.

use std::borrow::Cow;
use std::sync::Arc;

use codex_model_client::ScriptedModel;
use codex_protocol::ThreadId;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::openai_models::ModelInfo;
use codex_tools::ToolName;
use codex_tools::builtin_specs::UPDATE_PLAN_TOOL_NAME;

use crate::FunctionCallError;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::router::ToolCallSource;

/// Installed on a `ThreadManager` before its first thread. Every thread it starts uses it.
#[derive(Clone)]
pub struct OfflineDriver {
    pub model: Arc<dyn ScriptedModel>,
    pub tools: Arc<dyn OfflineTools>,
    /// The catalog that the model service would have listed.
    pub catalog: Vec<ModelInfo>,
}

/// One accepted tool call, just before its handler would start.
pub struct OfflineToolCall<'a> {
    pub thread_id: ThreadId,
    pub call_id: &'a str,
    pub tool_name: &'a str,
    /// A Code Mode cell made this call.
    pub nested: bool,
    pub input: Cow<'a, str>,
}

pub enum OfflineToolDecision {
    /// Run the real handler.
    Run,
    /// Skip the handler and return `output`. `plan_updates` are `update_plan`
    /// arguments that the skipped call had applied; the real plan tool applies
    /// them again, so that plan state and the checks that read it stay real.
    Answer {
        output: FunctionCallOutputPayload,
        plan_updates: Vec<String>,
    },
    Refuse { message: String },
}

pub trait OfflineTools: Send + Sync {
    fn decide(&self, call: OfflineToolCall<'_>) -> OfflineToolDecision;

    /// The outcome of one re-applied plan update.
    fn plan_update_applied(&self, call_id: &str, error: Option<String>);
}

/// The result of a call the driver settles itself, or `None` when its handler must run.
pub(crate) async fn settle_tool_call(
    invocation: &ToolInvocation,
) -> Option<Result<Box<dyn ToolOutput>, FunctionCallError>> {
    let tools = invocation.session.services.offline_tools.as_ref()?;
    let decision = tools.decide(OfflineToolCall {
        thread_id: invocation.session.thread_id,
        call_id: &invocation.call_id,
        tool_name: &invocation.tool_name.name,
        nested: matches!(invocation.source, ToolCallSource::CodeMode { .. }),
        input: invocation.payload.log_payload(),
    });
    match decision {
        OfflineToolDecision::Run => None,
        OfflineToolDecision::Refuse { message } => {
            Some(Err(FunctionCallError::RespondToModel(message)))
        }
        OfflineToolDecision::Answer { output, plan_updates } => {
            for (index, arguments) in plan_updates.into_iter().enumerate() {
                let error = apply_plan_update(invocation, index, arguments).await.err();
                tools.plan_update_applied(&invocation.call_id, error);
            }
            let content = match output.body {
                FunctionCallOutputBody::Text(text) => {
                    vec![FunctionCallOutputContentItem::InputText { text }]
                }
                FunctionCallOutputBody::ContentItems(items) => items,
            };
            Some(Ok(boxed_tool_output(FunctionToolOutput::from_content(
                content,
                Some(output.success.unwrap_or(true)),
            ))))
        }
    }
}

async fn apply_plan_update(
    invocation: &ToolInvocation,
    index: usize,
    arguments: String,
) -> Result<(), String> {
    let tool_name = ToolName::plain(UPDATE_PLAN_TOOL_NAME);
    let runtime = invocation
        .step_context
        .tool_router()
        .and_then(|router| router.registered_runtime(&tool_name))
        .ok_or_else(|| format!("{UPDATE_PLAN_TOOL_NAME} is not registered in this session"))?;
    let runtime_tool_call_id = format!("{}:plan-{index}", invocation.call_id);
    runtime
        .handle(ToolInvocation {
            call_id: runtime_tool_call_id.clone(),
            tool_name,
            source: ToolCallSource::CodeMode {
                cell_id: invocation.call_id.clone(),
                parent_call_id: Some(invocation.call_id.clone()),
                runtime_tool_call_id,
                nested_deadline: None,
                cancellation_cause: None,
            },
            payload: ToolPayload::Function { arguments },
            ..invocation.clone()
        })
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}
