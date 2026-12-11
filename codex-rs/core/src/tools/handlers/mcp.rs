use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Instant;

use crate::FunctionCallError;
use crate::mcp_tool_call::HandledMcpToolCall;
use crate::mcp_tool_call::handle_mcp_tool_call;
use crate::tools::context::McpToolOutput;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::flat_tool_name;
use crate::tools::handlers::parse_function_argument_value;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::registry::ToolExecutionTiming;
use crate::tools::registry::ToolExecutor;
use crate::tools::registry::ToolTelemetryTags;
use codex_mcp::ToolInfo;
use codex_protocol::mcp::CallToolResult;
use codex_protocol::openai_models::InputModality;
use codex_protocol::schema_validation::SharedSchemaValidator;
use codex_protocol::schema_validation::shared_schema_validator;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSearchSourceInfo;
use codex_tools::ToolSpec;
use codex_tools::can_request_original_image_detail;
use codex_tools::mcp_tool_to_responses_api_tool;
use codex_tools::schema_search_text;
use serde_json::Map;
use serde_json::Value;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Eq, PartialEq)]
struct McpJobKey {
    server: Arc<str>,
    tool: Arc<str>,
    call: Arc<str>,
    digest: [u8; 32],
    // Exact collision resolution; both map and lease share the same bytes.
    canonical: Arc<str>,
}

impl std::hash::Hash for McpJobKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&(&self.server, &self.tool, &self.call, self.digest), state);
    }
}

/// Session-scoped in-flight calls sharing the original typed MCP result.
#[derive(Default)]
pub(crate) struct McpDeferredJobs {
    inner: std::sync::Mutex<HashMap<McpJobKey, watch::Sender<Option<Arc<HandledMcpToolCall>>>>>,
}

impl McpDeferredJobs {
    /// Include the turn-scoped call ID: distinct requested actions may have identical
    /// arguments and must not be silently merged.
    fn job_key(tool_info: &ToolInfo, arguments: &Value, call_id: &str) -> McpJobKey {
        use sha2::Digest;
        let canonical = canonical_json(arguments);
        McpJobKey {
            server: Arc::from(tool_info.server_name.as_str()),
            tool: Arc::from(tool_info.tool.name.as_ref()),
            call: Arc::from(call_id),
            digest: sha2::Sha256::digest(canonical.as_bytes()).into(),
            canonical: Arc::from(canonical),
        }
    }
}

/// JSON text with object keys sorted at every level, independent of the
/// serializer's key-order feature, so equal arguments always share a key.
fn canonical_json(value: &Value) -> String {
    codex_config::schema::canonicalize(value).to_string()
}

impl McpDeferredJobs {

    fn reserve(&self, key: McpJobKey) -> (bool, watch::Receiver<Option<Arc<HandledMcpToolCall>>>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(sender) = inner.get(&key) {
            return (false, sender.subscribe());
        }
        let (sender, receiver) = watch::channel(None);
        inner.insert(key, sender);
        (true, receiver)
    }

    /// Join an identical in-flight call before dispatch. Keep the actual typed
    /// result on the original tool future; code mode owns yielding and cancellation.
    async fn execute<C, F>(
        self: &Arc<Self>,
        key: McpJobKey,
        input: Value,
        cancellation: CancellationToken,
        call: C,
    ) -> Arc<HandledMcpToolCall>
    where
        C: FnOnce(Value) -> F,
        F: Future<Output = HandledMcpToolCall>,
    {
        let (owner, mut receiver) = self.reserve(key.clone());
        if owner {
            let lease = McpCallLease {
                jobs: Arc::clone(self),
                key,
                input,
            };
            let result = Arc::new(call(lease.input.clone()).await);
            {
                let inner = self
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(sender) = inner.get(&lease.key) {
                    sender.send_replace(Some(Arc::clone(&result)));
                }
            }
            drop(lease);
            return result;
        }
        let cancelled = cancellation.cancelled_owned();
        tokio::pin!(cancelled);
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            tokio::select! {
                _ = &mut cancelled => return cancelled_mcp_result(&key, input),
                changed = receiver.changed() => {
                    if changed.is_err() { return cancelled_mcp_result(&key, input); }
                }
            }
        }
    }
}

/// Reuses session extension data to share overlapping calls before dispatch.
pub(crate) fn session_deferred_jobs(
    session: &crate::session::session::Session,
) -> std::sync::Arc<McpDeferredJobs> {
    session
        .session_extension_data()
        .get_or_init(McpDeferredJobs::default)
}

fn cancelled_mcp_result(key: &McpJobKey, input: Value) -> Arc<HandledMcpToolCall> {
    let message = "MCP call interrupted; remote completion status is unknown. Check its outcome before retrying.";
    // A waiter cannot certify what the shared dispatch owner accomplished.
    let mut failure = ToolFailure::new(ToolFailureCode::UncertainEffects, message);
    failure.details = Some(serde_json::json!({
        "owner_call_id": key.call.as_ref(),
        "server": key.server.as_ref(),
        "tool": key.tool.as_ref(),
        "phase": "shared_owner_interrupted",
    }));
    Arc::new(HandledMcpToolCall {
        result: CallToolResult::from_error_text(message.to_string()),
        tool_input: input,
        failure: Some(failure),
    })
}

struct McpCallLease {
    jobs: Arc<McpDeferredJobs>,
    key: McpJobKey,
    input: Value,
}

impl Drop for McpCallLease {
    fn drop(&mut self) {
        let mut inner = self
            .jobs
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let sender = inner.remove(&self.key);
        let displaced = sender.as_ref().and_then(|sender| {
            if sender.borrow().is_none() {
                sender.send_replace(Some(cancelled_mcp_result(
                    &self.key,
                    std::mem::take(&mut self.input),
                )))
            } else {
                None
            }
        });
        drop(inner);
        drop(displaced);
        drop(sender);
    }
}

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
            format!(
                "tool `{}` rejected before execution: argument schema could not be compiled: {reason}",
                self.tool_name()
            ),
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
        let source_name = self.tool_info.server_name.trim();
        let source_info = (!source_name.is_empty()).then(|| ToolSearchSourceInfo {
            name: source_name.to_string(),
            description: self
                .tool_info
                .namespace_description
                .as_deref()
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .map(str::to_string),
        });

        let search_text = build_mcp_search_text(&self.tool_info, registered_spec);
        // Registration may override the callable contract; only share an unchanged definition.
        let unchanged = match (registered_spec, self.spec.as_ref()) {
            (ToolSpec::Namespace(left), codex_tools::LoadableToolSpec::Namespace(right)) => {
                left == right
            }
            (ToolSpec::Function(left), codex_tools::LoadableToolSpec::Function(right)) => {
                left == right
            }
            _ => false,
        };
        let mut info = if unchanged {
            ToolSearchInfo::from_shared_spec(search_text, Arc::clone(&self.spec), source_info)
        } else {
            ToolSearchInfo::from_spec(search_text, registered_spec, source_info)?
        };
        // Titles describe this operation. They must survive the retrieval /
        // activation boundary without becoming duplicated model-visible prose.
        let unchanged_callable = unchanged
            || match (registered_spec, self.spec.as_ref()) {
                (ToolSpec::Namespace(left), codex_tools::LoadableToolSpec::Namespace(right)) => {
                    left.name == right.name && left.tools == right.tools
                }
                _ => false,
            };
        if unchanged_callable {
            info.entry.callable_title = self
                .tool_info
                .tool
                .title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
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
                return Err(FunctionCallError::RespondToModel(
                    "mcp handler received unsupported payload".to_string(),
                ));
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
            failure.message = format!("tool `{}` rejected before execution: {}", self.tool_name(), failure.message);
            return Err(FunctionCallError::structured(failure));
        }
        let started = Instant::now();
        let jobs = session_deferred_jobs(&session);
        let logical_call_id = format!("{}/{call_id}", turn.sub_id);
        let job_key = McpDeferredJobs::job_key(&self.tool_info, &tool_input_value, &logical_call_id);
        // TODO(sayan): Use StepContext for MCP file arguments when MCP follows dynamic environments.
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

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };

        Some(PreToolUsePayload {
            tool_name: self.pre_tool_use_hook_name(&invocation.tool_name, &invocation.payload)?,
            tool_input: mcp_hook_tool_input(arguments),
        })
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
                arguments: serde_json::to_string(&updated_input).map_err(|err| {
                    FunctionCallError::RespondToModel(format!(
                        "failed to serialize rewritten MCP arguments: {err}"
                    ))
                })?,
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

fn create_tool_spec(
    tool_info: &ToolInfo,
    tool_name: &ToolName,
) -> Result<codex_tools::LoadableToolSpec, serde_json::Error> {
    let tool = mcp_tool_to_responses_api_tool(tool_name, &tool_info.tool)?;
    if tool_name.namespace.is_none() {
        return Ok(codex_tools::LoadableToolSpec::Function(tool));
    }
    let description = tool_info
        .namespace_description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .map(str::to_string)

        .unwrap_or_default();

    Ok(codex_tools::LoadableToolSpec::Namespace(
        ResponsesApiNamespace {
            name: tool_info.callable_namespace.clone(),
            description,
            tools: vec![ResponsesApiNamespaceTool::Function(tool)],
        },
    ))
}

fn mcp_hook_tool_input(raw_arguments: &str) -> Value {
    if raw_arguments.trim().is_empty() {
        return Value::Object(Map::new());
    }

    match crate::tools::handlers::parsed_function_argument_value(raw_arguments) {
        Some(Ok(value)) => value,
        Some(Err(_)) => Value::String(raw_arguments.to_string()),
        None => serde_json::from_str(raw_arguments)
            .unwrap_or_else(|_| Value::String(raw_arguments.to_string())),
    }
}

fn build_mcp_search_text(info: &ToolInfo, registered_spec: &ToolSpec) -> String {
    let tool_name = info.canonical_tool_name();
    let mut parts = vec![
        flat_tool_name(&tool_name).into_owned(),
        info.callable_name.clone(),
        info.tool.name.to_string(),
        info.server_name.clone(),
    ];
    for name in [&info.callable_name, info.tool.name.as_ref()] {
        let words = codex_tools::identifier_search_words(name);
        if !parts.contains(&words) {
            parts.push(words);
        }
    }
    if let Some(title) = info.tool.title.as_deref().map(str::trim)
        && !title.is_empty()
    {
        parts.push(title.to_string());
    }
    if let Some(description) = info.tool.description.as_deref().map(str::trim)
        && !description.is_empty()
    {
        parts.push(description.to_string());
    }
    if let Some(namespace_description) = info.namespace_description.as_deref().map(str::trim)
        && !namespace_description.is_empty()
    {
        parts.push(namespace_description.to_string());
    }
    parts.extend(
        info.plugin_display_names
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|display_name| !display_name.is_empty())
            .map(str::to_string),
    );
    if let ToolSpec::Function(tool) = registered_spec {
        parts.push(schema_search_text(&tool.parameters));
    } else if let ToolSpec::Namespace(namespace) = registered_spec {
        for tool in &namespace.tools {
            let ResponsesApiNamespaceTool::Function(tool) = tool;
            parts.push(schema_search_text(&tool.parameters));
        }
    }
    parts.retain(|part| !part.trim().is_empty());
    parts.join(" ")
}


