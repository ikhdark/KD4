//! The dynamic tool handler: registration plus result delivery.

mod client_request;
mod images;

use crate::FunctionCallError;
use crate::tools::context::FunctionToolFailureOutput;
use crate::tools::context::FunctionToolOutput;
use crate::tools::code_mode::VISIBLE_OUTPUT_TRUNCATED_KEY;
use crate::tools::context::ToolCallSource;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_function_argument_value;
use crate::tools::handlers::unsupported_payload;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::ToolExposure;
use codex_protocol::dynamic_tools::DynamicToolFunctionSpec;
use codex_protocol::dynamic_tools::DynamicToolNamespaceSpec;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use codex_tools::ToolSpec;
use codex_tools::default_namespace_description;
use codex_tools::dynamic_tool_to_responses_api_tool;
use serde_json::Value;
use std::sync::Arc;
use client_request::DynamicFailurePhase;
use client_request::dynamic_failure_receipt;
use client_request::request_dynamic_tool;
use images::project_dynamic_images;

const DYNAMIC_TOOLS_SOURCE_DESCRIPTION: &str = "Tools provided by the current Codex thread.";

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub struct DynamicToolHandler {
    tool_name: ToolName,
    spec: ToolSpec,
    exposure: ToolExposure,
}

impl DynamicToolHandler {
    pub fn new(tool: &DynamicToolFunctionSpec) -> Result<Self, serde_json::Error> {
        Self::from_parts(tool, /*namespace*/ None)
    }

    pub fn new_in_namespace(
        namespace: &DynamicToolNamespaceSpec,
        tool: &DynamicToolFunctionSpec,
    ) -> Result<Self, serde_json::Error> {
        Self::from_parts(tool, Some(namespace))
    }

    fn from_parts(
        tool: &DynamicToolFunctionSpec,
        namespace: Option<&DynamicToolNamespaceSpec>,
    ) -> Result<Self, serde_json::Error> {
        let tool_name = ToolName::new(
            namespace.map(|namespace| namespace.name.clone()),
            tool.name.clone(),
        );
        let mut output_tool = dynamic_tool_to_responses_api_tool(tool)?;
        // Exposure controls deferral; tool search restores this marker for deferred results.
        output_tool.defer_loading = None;
        let spec = match namespace {
            Some(namespace) => ToolSpec::Namespace(ResponsesApiNamespace {
                name: namespace.name.clone(),
                description: if namespace.description.trim().is_empty() {
                    default_namespace_description(&namespace.name)
                } else {
                    namespace.description.clone()
                },
                tools: vec![ResponsesApiNamespaceTool::Function(output_tool)],
            }),
            None => ToolSpec::Function(output_tool),
        };
        Ok(Self {
            tool_name,
            spec,
            exposure: if tool.defer_loading {
                ToolExposure::Deferred
            } else {
                ToolExposure::Direct
            },
        })
    }
}

impl ToolExecutor<ToolInvocation> for DynamicToolHandler {
    fn tool_name(&self) -> ToolName {
        self.tool_name.clone()
    }

    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn search_info_for_registered_spec(
        &self,
        registered_spec: &ToolSpec,
    ) -> Option<ToolSearchInfo> {
        let source = match registered_spec {
            ToolSpec::Namespace(namespace) => ToolSearchSourceInfo {
                name: namespace.name.clone(),
                description: Some(namespace.description.clone()),
            },
            _ => ToolSearchSourceInfo {
                name: "Dynamic tools".to_string(),
                description: Some(DYNAMIC_TOOLS_SOURCE_DESCRIPTION.to_string()),
            },
        };
        ToolSearchInfo::from_tool_spec(registered_spec, Some(source))
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl DynamicToolHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            call_id,
            payload,
            cancellation_token,
            source,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        let arguments = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(unsupported_payload("dynamic tool")));
            }
        };

        let args = parse_function_argument_value(&arguments)?;
        let (response, missing_failure_detail, unscreened_images) = request_dynamic_tool(
            &session,
            &turn,
            call_id.clone(),
            self.tool_name.clone(),
            args,
            cancellation_token,
        )
        .await?;

        let DynamicToolResponse {
            content_items,
            success,
        } = response;
        let mut body = content_items
            .into_iter()
            .map(FunctionCallOutputContentItem::from)
            .collect::<Vec<_>>();
        // The success flag is internal metadata, not part of the provider wire
        // payload or the default code-mode result. Preserve a reported failure
        // in both consumers without replacing the client's multimodal evidence.
        if !success {
            body.insert(
                0,
                FunctionCallOutputContentItem::InputText {
                    text: missing_failure_detail
                        .unwrap_or("Dynamic tool response has success=false.")
                        .to_string(),
                },
            );
        }
        // Keep the original opaque URLs available to canonical recovery even
        // when the validation budget or cancellation prevented model delivery.
        let unscreened_count = unscreened_images.len();
        let canonical = (!unscreened_images.is_empty()).then(|| {
            let mut canonical = Vec::with_capacity(body.len().saturating_add(unscreened_count));
            let mut deferred = unscreened_images.into_iter().peekable();
            for (i, item) in body.iter().enumerate() {
                while deferred.peek().is_some_and(|(at, _)| at + usize::from(!success) == i) {
                    if let Some((_, item)) = deferred.next() {
                        canonical.push(item.into());
                    }
                }
                canonical.push(item.clone());
            }
            canonical.extend(deferred.map(|(_, item)| item.into()));
            canonical
        });
        let mut output = if matches!(source, ToolCallSource::Direct)
            && body.iter().any(|item| matches!(item, FunctionCallOutputContentItem::InputImage { .. }))
        {
            let image_tokens = step_context.model_output_token_limit(&session, crate::tools::context::RESULT_TOKEN_CEILING).await;
            project_dynamic_images(body, success, image_tokens)
        } else {
            FunctionToolOutput::from_content(body, Some(success))
        };
        if let Some(canonical) = canonical {
            output = output.with_canonical_body(canonical);
            output.essential_inline.insert(VISIBLE_OUTPUT_TRUNCATED_KEY.to_string(), Value::Bool(true));
            output.essential_inline.insert(
                "dynamic_images_validation_deferred".to_string(),
                Value::from(unscreened_count),
            );
        }
        if success {
            Ok(boxed_tool_output(output))
        } else {
            // The client ended the request, but success=false supplies no
            // claim about what it already did. Keep its content verbatim.
            let failure = dynamic_failure_receipt(
                ToolFailure::new(
                    ToolFailureCode::Failed,
                    "The dynamic client reported failure; external effects are unknown.",
                )
                .with_completed_execution(),
                &turn,
                &call_id,
                DynamicFailurePhase::ResponseFailure,
            );
            Ok(boxed_tool_output(FunctionToolFailureOutput { output, failure }))
        }
    }
}

impl CoreToolRuntime for DynamicToolHandler {
    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }
}
