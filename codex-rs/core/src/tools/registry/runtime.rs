use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::flat_tool_name;
use crate::tools::handlers::parsed_function_argument_value;
use crate::tools::hook_names::HookToolName;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolName;
use futures::future::BoxFuture;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::ToolExecutor;

pub(crate) fn rewritten_arguments_not_serialized(tool_name: &str, error: &serde_json::Error) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!("failed to serialize rewritten {tool_name} arguments: {error}"))
}

pub(crate) type ToolTelemetryTags = Vec<(&'static str, String)>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ToolExecutionTiming {
    /// Time the core handler future as the actual tool invocation.
    Handler,
    /// A narrower runtime boundary inside the handler owns execution timing.
    NestedRuntime,
    /// The handler is an interactive wait rather than machine tool execution.
    Interactive,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ToolCleanupPolicy {
    InterruptibleRead,
    ProcessTermination,
    ExternalOperation,
    CommitBarrier,
}

impl ToolCleanupPolicy {
    fn deadline(self) -> Duration {
        Duration::from_secs(match self {
            Self::InterruptibleRead => 2,
            Self::ProcessTermination => 60,
            Self::ExternalOperation => 30,
            Self::CommitBarrier => 120,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum TerminalFailureReuse {
    #[default]
    Never,
    /// Also permits reuse of a previously rejected malformed JSON payload.
    /// The runtime must parse JSON before any effects. Syntax is rechecked by
    /// the current parser; schema errors and transient failures do not qualify.
    RequestRevisionAndJsonSyntax,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ToolSemanticCapabilities {
    pub(crate) mutation: bool,
    pub(crate) coordination: bool,
    pub(crate) native_command: bool,
}

pub(crate) struct NativeOperationRoute {
    pub(crate) name: ToolName,
    pub(crate) payload: ToolPayload,
    pub(crate) runtime: Arc<dyn CoreToolRuntime>,
}

/// Typed runtime contract for locally executed tools, including scheduling,
/// evidence, cancellation and host-owned delivery capabilities.
pub(crate) trait CoreToolRuntime: ToolExecutor<ToolInvocation> {
    /// Canonical input contract for local Code Mode discovery. API-facing
    /// compatibility projections remain in `spec()`.
    fn code_mode_input_schema(&self) -> Option<Value> {
        None
    }

    /// Pure preparation may overlap baseline capture only when the runtime
    /// awaits `wait_for_workspace_baseline` before reading or changing files.
    fn prepares_during_workspace_baseline(&self) -> bool {
        false
    }

    /// Opt in only for the native Unified Exec command producer. A name is not proof.
    fn is_native_command(&self) -> bool {
        false
    }

    /// The next step after a cancellation, when the `result` that still arrived states every effect
    /// of the call. Only a runtime that finishes its commit before it answers can say so.
    fn reported_effects_action(&self, _result: &Value) -> Option<&'static str> {
        None
    }

    fn terminal_failure_reuse(&self) -> TerminalFailureReuse {
        TerminalFailureReuse::Never
    }

    /// Pure native front-door expansion, before scheduling and evidence policy
    /// select a runtime. No I/O, authorization or effects belong here.
    fn resolve_call(
        &self,
        _payload: &ToolPayload,
    ) -> Result<Option<NativeOperationRoute>, FunctionCallError> {
        Ok(None)
    }

    /// Host-owned native operation metadata for the immutable Code Mode catalog.
    fn operation_routes(&self) -> BTreeMap<String, ToolName> {
        BTreeMap::new()
    }

    /// The declared result schema of each routed operation, for its contract section.
    fn operation_results(&self) -> BTreeMap<String, Value> {
        BTreeMap::new()
    }

    /// Resolve a structured request to its executable operation before hooks
    /// and command authorization inspect it. The target must be registered.
    fn prepare_invocation<'a>(
        &'a self,
        invocation: ToolInvocation,
    ) -> BoxFuture<'a, Result<ToolInvocation, FunctionCallError>> {
        Box::pin(async move { Ok(invocation) })
    }
    fn tool_execution_timing(&self) -> ToolExecutionTiming {
        ToolExecutionTiming::Handler
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(
            payload,
            ToolPayload::Function { .. } | ToolPayload::ToolSearch { .. }
        )
    }

    /// Whether cancellation should notify the handler and supervise its teardown.
    fn waits_for_runtime_cancellation(&self) -> bool {
        false
    }

    /// Whether an admitted state commit must finish before an aborted response.
    /// Unlike general teardown, this work has a consumer-visible ordering contract.
    fn cancellation_requires_commit_barrier(&self) -> bool {
        false
    }

    /// Whether this runtime can retain processes in the unified-exec manager.
    /// Routing cleanup by runtime capability keeps aliases and namespaced
    /// registrations on the same cancellation path as the canonical name.
    fn owns_unified_exec_processes(&self) -> bool {
        false
    }

    /// Opts this runtime into shared repository admission only for payloads
    /// it guarantees are observational. Workspace evidence classification is
    /// not proof of read-only execution: an opaque shell may both read and write.
    /// Unknown runtimes remain exclusive; aliases inherit their runtime.
    fn permits_shared_workspace_observation(&self, _payload: &ToolPayload) -> bool {
        false
    }

    /// Whether this payload only asks for something. Such a call changes nothing and can be
    /// repeated whatever became of it. That includes waits and status requests, which need no share
    /// of the workspace. Never taken from what an external tool says about itself.
    fn only_observes(&self, payload: &ToolPayload) -> bool {
        self.permits_shared_workspace_observation(payload)
    }

    /// Trusted passive runtimes neither read nor mutate the workspace and need
    /// no repository admission. Hooks retain their separate workspace leases.
    /// Unknown and external runtimes must not opt in through a public name.
    fn is_workspace_independent(&self) -> bool {
        false
    }

    /// Orchestrators acquire workspace leases through each nested dispatch.
    /// Holding an outer lease while waiting on them would deadlock. This is
    /// runtime-owned, never inferred from a tool's public name.
    fn delegates_workspace_admission(&self) -> bool {
        false
    }

    /// A trusted read-only notification waiter must allow the producers it
    /// waits for to mutate the workspace. It captures non-atomic state itself;
    /// authorization and independently admitted pre/post hooks still apply.
    /// Payload-sensitive so ordinary observations retain existing admission.
    fn waits_for_workspace_changes(&self, _payload: &ToolPayload) -> bool {
        false
    }

    /// Process control is effectful, not a read-only observation. It must be
    /// able to stop a process that holds the workspace lease, so admission is
    /// owned by the process manager rather than the repository gate. This does
    /// not bypass tool authorization or the handler's capability checks.
    fn controls_process(&self, _payload: &ToolPayload) -> bool {
        false
    }

    /// Native file mutations whose exact destinations the runtime enforces.
    /// Admission proves locality and parent/endpoint identity; plain updates
    /// can claim an existing regular file, while additions claim its parent.
    /// This is never inferred from a public tool name or opaque shell text.
    /// Some(empty) requires global mutation exclusion; None is not an opt-in.
    fn native_addition_paths(&self, _payload: &ToolPayload) -> Option<Vec<std::path::PathBuf>> {
        None
    }

    /// Identity used to classify this tool's calls for scheduling and evidence.
    /// A wrapper that registers a handler under another name or namespace
    /// returns the handler's identity, so the alias is classified the same way.
    fn semantic_tool_name(&self) -> ToolName {
        self.tool_name()
    }

    /// Bounded teardown allowance, distinct from the operation's execution timeout.
    /// Unknown runtimes keep the conservative shared deadline: aborting cleanup
    /// early turns their effects into uncertain ones. A runtime may override
    /// this when its teardown is known to be shorter or longer.
    fn cancellation_cleanup_deadline(&self) -> std::time::Duration {
        self.cancellation_cleanup_policy().deadline()
    }

    fn cancellation_cleanup_policy(&self) -> ToolCleanupPolicy {
        if self.cancellation_requires_commit_barrier() {
            ToolCleanupPolicy::CommitBarrier
        } else if self.owns_unified_exec_processes() {
            ToolCleanupPolicy::ProcessTermination
        } else {
            ToolCleanupPolicy::ExternalOperation
        }
    }

    fn telemetry_tags<'a>(
        &'a self,
        _invocation: &'a ToolInvocation,
    ) -> BoxFuture<'a, ToolTelemetryTags> {
        Box::pin(async { Vec::new() })
    }

    fn post_tool_use_hook_name(&self, invocation: &ToolInvocation) -> Option<HookToolName> {
        matches!(&invocation.payload, ToolPayload::Function { .. })
            .then(|| function_hook_tool_name(invocation))
    }

    fn post_tool_use_payload(
        &self,
        invocation: &ToolInvocation,
        result: &dyn ToolOutput,
    ) -> Option<PostToolUsePayload> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };

        Some(PostToolUsePayload {
            tool_name: self.post_tool_use_hook_name(invocation)?,
            tool_use_id: result.post_tool_use_id(&invocation.call_id),
            tool_input: result
                .post_tool_use_input(&invocation.payload)
                .unwrap_or_else(|| function_hook_tool_input(arguments)),
            tool_response: result
                .post_tool_use_response(&invocation.call_id, &invocation.payload)
                .or_else(|| {
                    // Most function tools can expose their model-facing output
                    // as the hook response. Outputs with a more stable hook
                    // contract should override post_tool_use_response above.
                    let ResponseInputItem::FunctionCallOutput {
                        output: FunctionCallOutputPayload { body, .. },
                        ..
                    } = result.to_response_item(&invocation.call_id, &invocation.payload)
                    else {
                        return None;
                    };

                    serde_json::to_value(body).ok()
                })?,
        })
    }

    /// Hook identity that `pre_tool_use_payload` uses for this call, without
    /// parsing hook input. `None` means PreToolUse never runs for the call.
    /// Overrides must return `Some` whenever `pre_tool_use_payload` does.
    fn pre_tool_use_hook_name(
        &self,
        tool_name: &ToolName,
        payload: &ToolPayload,
    ) -> Option<HookToolName> {
        matches!(payload, ToolPayload::Function { .. })
            .then(|| function_hook_tool_name_for(tool_name))
    }

    fn pre_tool_use_payload(&self, invocation: &ToolInvocation) -> Option<PreToolUsePayload> {
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return None;
        };

        Some(PreToolUsePayload {
            tool_name: self.pre_tool_use_hook_name(&invocation.tool_name, &invocation.payload)?,
            tool_input: function_hook_tool_input(arguments),
        })
    }

    /// Arguments that earlier contracts had. The handler ignores them or can do without them, so a
    /// call that still gives one, from habit or from a resumed session, is not refused for it.
    fn retired_arguments(&self) -> &'static [&'static str] {
        &[]
    }

    /// Registered as a top-level control, but not offered as one any more.
    fn hidden_from_model(&self) -> bool {
        false
    }

    /// Local execution cwd reported as `PreToolUse` hook `cwd` for tools with a
    /// per-call working directory. `None` keeps the host cwd (remote commands,
    /// other tools). This never moves the hook process.
    fn pre_tool_use_cwd(
        &self,
        _invocation: &ToolInvocation,
    ) -> Option<codex_utils_path_uri::PathUri> {
        None
    }

    /// Rebuilds a tool invocation from hook-facing `tool_input`.
    ///
    /// Tools that opt into input-rewriting hooks should invert the same stable
    /// hook contract they expose from `pre_tool_use_payload`.
    fn with_updated_hook_input(
        &self,
        invocation: ToolInvocation,
        updated_input: Value,
    ) -> Result<ToolInvocation, FunctionCallError> {
        let ToolPayload::Function { .. } = &invocation.payload else {
            return Err(FunctionCallError::RespondToModel(
                "hook input rewrite received unsupported function tool payload".to_string(),
            ));
        };

        let arguments = serde_json::to_string(&updated_input).map_err(|err| {
            rewritten_arguments_not_serialized(&flat_tool_name(&invocation.tool_name), &err)
        })?;
        Ok(ToolInvocation {
            payload: ToolPayload::Function { arguments },
            ..invocation
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreToolUsePayload {
    /// Hook-facing tool name model.
    ///
    /// The canonical name is serialized to hook stdin, while aliases are used
    /// only for matcher compatibility.
    pub(crate) tool_name: HookToolName,
    /// Tool-specific input exposed at `tool_input`.
    ///
    /// Shell-like tools use `{ "command": ... }`; MCP tools use their resolved
    /// JSON arguments.
    pub(crate) tool_input: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PostToolUsePayload {
    /// Hook-facing tool name model.
    ///
    /// The canonical name is serialized to hook stdin, while aliases are used
    /// only for matcher compatibility.
    pub(crate) tool_name: HookToolName,
    /// The originating tool-use id exposed at `tool_use_id`.
    pub(crate) tool_use_id: String,
    /// Tool-specific input exposed at `tool_input`.
    pub(crate) tool_input: Value,
    /// Tool result exposed at `tool_response`.
    pub(crate) tool_response: Value,
}

fn function_hook_tool_name(invocation: &ToolInvocation) -> HookToolName {
    function_hook_tool_name_for(&invocation.tool_name)
}

fn function_hook_tool_name_for(tool_name: &ToolName) -> HookToolName {
    if tool_name.name == "spawn_agent" && tool_name.namespace.is_none() {
        return HookToolName::spawn_agent();
    }

    HookToolName::new(flat_tool_name(tool_name).into_owned())
}

fn function_hook_tool_input(arguments: &str) -> Value {
    if arguments.trim().is_empty() {
        return Value::Object(serde_json::Map::new());
    }

    match parsed_function_argument_value(arguments) {
        Some(Ok(value)) => value,
        Some(Err(_)) => Value::String(arguments.to_string()),
        None => {
            serde_json::from_str(arguments).unwrap_or_else(|_| Value::String(arguments.to_string()))
        }
    }
}
