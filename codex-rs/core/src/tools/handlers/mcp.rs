//! The MCP tool handler with its input contract.

mod in_flight_calls;
mod tool_description;

use std::sync::Arc;
use std::time::Instant;

use crate::FunctionCallError;
use crate::mcp_tool_call::handle_mcp_tool_call;
use crate::mcp_tool_call::mcp_owner_call_id;
use crate::tools::context::McpToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_function_argument_value;
use crate::tools::handlers::unsupported_payload;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::ToolTelemetryTags;
use codex_mcp::ToolInfo;
use codex_protocol::openai_models::InputModality;
use codex_protocol::schema_validation::SharedSchemaValidator;
use codex_protocol::schema_validation::shared_schema_validator;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use codex_tools::ToolSpec;
use codex_tools::can_request_original_image_detail;
use serde_json::Value;
pub(crate) use in_flight_calls::McpDeferredJobs;
pub(crate) use in_flight_calls::session_deferred_jobs;
use tool_description::build_mcp_search_text;
use tool_description::create_tool_spec;
use tool_description::mcp_metadata_text;

pub struct McpHandler {
    tool_info: ToolInfo,
    tool_name: ToolName,
    spec: Arc<codex_tools::LoadableToolSpec>,
    /// The canonical input schema and its validator, shared with every other
    /// owner of the same document (other plans, registry preflight, the
    /// negotiated catalog) so it is compiled once while any of them lives.
    input_contract: Arc<SharedSchemaValidator>,
}

fn invalid_input_schema(error: impl std::fmt::Display) -> serde_json::Error {
    <serde_json::Error as serde::de::Error>::custom(format!(
        "invalid MCP tool input schema: {error}"
    ))
}

impl McpHandler {
    /// MCP tools always run nested in Code Mode under their canonical
    /// namespaced name; the provider never addresses them directly.
    pub fn new(tool_info: ToolInfo) -> Result<Self, serde_json::Error> {
        let handler = Self::deferred(tool_info)?;
        // A directly exposed tool is either callable as planned or rejected here.
        handler.input_contract.validator().map_err(invalid_input_schema)?;
        Ok(handler)
    }

    /// A tool behind deferred exposure passes the same admission limits here,
    /// but its input contract is compiled on its first call rather than for
    /// every plan. A contract already known not to compile is still rejected
    /// here; one found invalid later rejects the call before dispatch.
    pub fn deferred(tool_info: ToolInfo) -> Result<Self, serde_json::Error> {
        let tool_name = tool_info.canonical_tool_name();
        let spec = Arc::new(create_tool_spec(&tool_info, &tool_name)?);
        let mut schema = Value::Object(tool_info.tool.input_schema.as_ref().clone());
        // Match the existing MCP compatibility rule for omitted/null properties.
        if schema.get("properties").is_some_and(Value::is_null) {
            schema["properties"] = serde_json::json!({});
        }
        let input_contract = shared_schema_validator(&schema).map_err(invalid_input_schema)?;
        if let Some(Err(error)) = input_contract.compiled() {
            return Err(invalid_input_schema(error));
        }
        Ok(Self {
            tool_info,
            tool_name,
            spec,
            input_contract,
        })
    }

    fn hook_tool_name(&self) -> HookToolName {
        HookToolName::mcp(&self.tool_info.server_name, &self.tool_info.tool.name)
    }

    /// The compiled canonical input contract. A deferred tool compiles it on
    /// first use, off the async worker; an uncompilable one sends nothing.
    async fn input_validator(&self) -> Result<Arc<jsonschema::Validator>, FunctionCallError> {
        if self.input_contract.compiled().is_none() {
            let contract = Arc::clone(&self.input_contract);
            // Dropping this call does not cancel the compilation; the next
            // owner of the contract finds it finished.
            tokio::task::spawn_blocking(move || contract.validator().is_ok())
                .await
                .ok();
        }
        let reason = match self.input_contract.compiled() {
            Some(Ok(validator)) => return Ok(Arc::clone(validator)),
            Some(Err(error)) => {
                crate::tools::registry::bounded_preflight_diagnostic(error.masked())
            }
            None => "compilation did not finish".to_string(),
        };
        Err(FunctionCallError::structured(ToolFailure::no_effects(
            ToolFailureCode::Failed,
            crate::tools::registry::schema_compile_error(&self.tool_name, reason),
        )))
    }
}
impl ToolExecutor<ToolInvocation> for McpHandler {
    fn tool_name(&self) -> ToolName {
        self.tool_name.clone()
    }

    fn spec(&self) -> ToolSpec {
        self.spec.as_ref().clone().into()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        // Only explicit host configuration can authorize parallel MCP calls.
        self.tool_info.supports_parallel_tool_calls
    }

    fn search_info_for_registered_spec(
        &self,
        registered_spec: &ToolSpec,
    ) -> Option<ToolSearchInfo> {
        let source_info = mcp_metadata_text(&self.tool_info.server_name).map(|name| {
            ToolSearchSourceInfo {
                name: name.to_string(),
                description: self
                    .tool_info
                    .namespace_description
                    .as_deref()
                    .and_then(mcp_metadata_text)
                    .map(str::to_string),
            }
        });

        let search_text = build_mcp_search_text(&self.tool_info, registered_spec);
        // Registration may override the callable contract; only share an unchanged definition.
        // A namespace description override changes the shared spec, not the callable title.
        let (unchanged, unchanged_callable) = match (registered_spec, self.spec.as_ref()) {
            (ToolSpec::Namespace(left), codex_tools::LoadableToolSpec::Namespace(right)) => {
                let unchanged = left == right;
                (unchanged, unchanged || (left.name == right.name && left.tools == right.tools))
            }
            (ToolSpec::Function(left), codex_tools::LoadableToolSpec::Function(right)) => {
                let unchanged = left == right;
                (unchanged, unchanged)
            }
            _ => (false, false),
        };
        let mut info = if unchanged {
            ToolSearchInfo::from_shared_spec(search_text, Arc::clone(&self.spec), source_info)
        } else {
            ToolSearchInfo::from_spec(search_text, registered_spec, source_info)?
        };
        // Titles describe this operation. They must survive the retrieval /
        // activation boundary without becoming duplicated model-visible prose.
        if unchanged_callable {
            info.entry.operation_description = Some(self.tool_info.operation_description.clone().unwrap_or_default());
            info.entry.source_labels.clone_from(&self.tool_info.plugin_display_names);
            info.entry.callable_title = self
                .tool_info
                .tool
                .title
                .as_deref()
                .and_then(mcp_metadata_text)
                .map(str::to_owned);
        }
        Some(info)
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl McpHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            cancellation_token,
            call_id,
            payload,
            source,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);

        let payload = match payload {
            ToolPayload::Function { arguments } => arguments,
            _ => {
                return Err(FunctionCallError::RespondToModel(unsupported_payload("mcp")));
            }
        };

        // This is after hook rewrites and before reserving/dispatching remote work.
        // The advertised schema may be simplified; never validate against it alone.
        let tool_input_value = parse_function_argument_value(&payload)?;
        if !tool_input_value.is_object() {
            return Err(FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                "MCP arguments rejected before execution: $: expected a JSON object",
            )));
        }
        let input_validator = self.input_validator().await?;
        if let Some(mut failure) = crate::tools::registry::argument_schema_diagnostic(
            &input_validator,
            self.input_contract.schema(),
            &tool_input_value,
        ) {
            failure.message = crate::tools::registry::rejection_message(&self.tool_name, &failure.message);
            return Err(FunctionCallError::structured(failure));
        }
        let started = Instant::now();
        let jobs = session_deferred_jobs(&session);
        let logical_call_id = mcp_owner_call_id(&turn, &call_id);
        let job_key = McpDeferredJobs::job_key(&self.tool_info, &tool_input_value, &logical_call_id);
        let call = {
            let session = Arc::clone(&session);
            let step_context = Arc::clone(&step_context);
            let tool_info = self.tool_info.clone();
            let call_id = call_id.clone();
            let cancellation_token = cancellation_token.clone();
            move |arguments| async move {
                handle_mcp_tool_call(
                    session,
                    &step_context,
                    call_id,
                    &tool_info,
                    arguments,
                    cancellation_token,
                )
                .await
            }
        };
        let visit_started = std::time::SystemTime::now();
        let result = jobs
            .execute(
                job_key,
                tool_input_value,
                cancellation_token,
                call,
            )
            .await;
        let (result, tool_input, failure) = match Arc::try_unwrap(result) {
            Ok(owned) => (owned.result, owned.tool_input, owned.failure),
            Err(shared) => (
                shared.result.clone(),
                shared.tool_input.clone(),
                shared.failure.clone(),
            ),
        };
        if failure.is_none() && result.is_error != Some(true) {
            let name = format!("{}/{}", self.tool_info.server_name, self.tool_info.tool.name);
            crate::tools::runs::used_by_tool(&session, &name, &payload, &result.content, visit_started).await;
        }
        let output = McpToolOutput::new(
            result,
            tool_input,
            started.elapsed(),
            turn.model_info.input_modalities.contains(&InputModality::Image),
            can_request_original_image_detail(&turn.model_info),
            turn.model_info.truncation_policy.into(),
        )
        .with_owner_failure(failure);
        let output = if matches!(
            source,
            crate::tools::context::ToolCallSource::CodeMode { .. }
        ) {
            output
        } else {
            output
                .retain_reduced_result(
                    turn.config.codex_home.to_path_buf(),
                    session.thread_id.to_string(),
                    Some((session, call_id)),
                )
                .await
        };
        Ok(boxed_tool_output(output))
    }
}

impl CoreToolRuntime for McpHandler {
    fn code_mode_input_schema(&self) -> Option<Value> {
        Some(self.input_contract.schema().clone())
    }

    // A deferred tool's contract first compiles here, before any hook or
    // authorization sees the call, so one that cannot compile reaches neither.
    // A compiled contract costs one load.
    fn prepare_invocation<'a>(
        &'a self,
        invocation: ToolInvocation,
    ) -> futures::future::BoxFuture<'a, Result<ToolInvocation, FunctionCallError>> {
        Box::pin(async move {
            if !matches!(self.input_contract.compiled(), Some(Ok(_))) {
                self.input_validator().await?;
            }
            Ok(invocation)
        })
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        ToolExecutionTiming::NestedRuntime
    }

    fn telemetry_tags<'a>(
        &'a self,
        _invocation: &'a ToolInvocation,
    ) -> futures::future::BoxFuture<'a, ToolTelemetryTags> {
        let tags = vec![("mcp_server", self.tool_info.server_name.clone())];
        Box::pin(async move { tags })
    }

    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &codex_tools::ToolName,
        payload: &ToolPayload,
    ) -> Option<HookToolName> {
        matches!(payload, ToolPayload::Function { .. }).then(|| self.hook_tool_name())
    }

    fn post_tool_use_hook_name(&self, invocation: &ToolInvocation) -> Option<HookToolName> {
        matches!(&invocation.payload, ToolPayload::Function { .. }).then(|| self.hook_tool_name())
    }

    fn with_updated_hook_input(
        &self,
        mut invocation: ToolInvocation,
        updated_input: Value,
    ) -> Result<ToolInvocation, FunctionCallError> {
        invocation.payload = match invocation.payload {
            ToolPayload::Function { .. } => ToolPayload::Function {
                arguments: serde_json::to_string(&updated_input).map_err(|err| crate::tools::registry::rewritten_arguments_not_serialized("MCP", &err))?,
            },
            payload => {
                return Err(FunctionCallError::RespondToModel(format!(
                    "tool {} does not support hook input rewriting for payload {payload:?}",
                    self.tool_name()
                )));
            }
        };
        Ok(invocation)
    }
    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn crate::tools::context::ToolOutput,
    ) -> Option<PostToolUsePayload> {
        let ToolPayload::Function { .. } = &invocation.payload else {
            return None;
        };

        let tool_response =
            result.post_tool_use_response(&invocation.call_id, &invocation.payload)?;
        Some(PostToolUsePayload {
            tool_name: self.hook_tool_name(),
            tool_use_id: invocation.call_id.clone(),
            tool_input: result.post_tool_use_input(&invocation.payload)?,
            tool_response,
        })
    }
}
