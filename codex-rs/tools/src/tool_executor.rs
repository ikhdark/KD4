use crate::FunctionCallError;
use crate::ToolName;
use crate::ToolOutput;
use crate::ToolPayload;
use crate::ToolSearchInfo;
use crate::ToolSpec;
use std::future::Future;
use std::pin::Pin;

/// The boxed future returned by [`ToolExecutor::handle`].
pub type ToolExecutorFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Box<dyn ToolOutput>, FunctionCallError>> + Send + 'a>>;


/// Conversation history an extension needs for one tool invocation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ConversationHistoryRequirement {
    /// Preserve compatibility by exposing the complete retained history.
    #[default]
    Full,
    /// Skip the history snapshot entirely for payloads that cannot read it.
    None,
}

/// Controls where a tool is exposed to the model.
///
/// Ordinary tools run only inside Code Mode (`exec`); the model never calls
/// them as top-level tools.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToolExposure {
    /// Include this tool in Code Mode's initial nested tool surface.
    Direct,

    /// Register this tool for later discovery, but omit it from the initial
    /// nested tool surface. Deferred tools must provide search metadata via
    /// [`ToolExecutor::search_info`]. The default implementation derives
    /// metadata from function and namespace specs.
    Deferred,

    /// A core-owned top-level control: a model tool outside Code Mode, never
    /// nested. Only core registrations (Code Mode's outer controls and the
    /// fixed user-interaction and agent-coordination controls) may use it;
    /// extension executors that declare it are rejected.
    DirectModelOnly,

    /// Keep the registration internal; it is not a callable name at ingress.
    Hidden,
}

/// Shared runtime contract for model-visible tools.
///
/// Implementations keep the model-visible spec tied to the executable runtime.
/// Host crates can layer routing, hooks, telemetry, or other orchestration on
/// top without reopening the spec/runtime split.
pub trait ToolExecutor<Invocation>: Send + Sync {
    /// The concrete tool name handled by this runtime instance.
    fn tool_name(&self) -> ToolName;

    fn spec(&self) -> ToolSpec;

    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    fn search_info(&self) -> Option<ToolSearchInfo> {
        let spec = self.spec();
        self.search_info_for_registered_spec(&spec)
    }

    /// Builds search metadata from the registry's authoritative spec snapshot.
    ///
    /// Hosts should use this after registration instead of asking the runtime
    /// to regenerate its spec. The separate method preserves the existing
    /// extension-facing `search_info` contract.
    fn search_info_for_registered_spec(
        &self,
        registered_spec: &ToolSpec,
    ) -> Option<ToolSearchInfo> {
        ToolSearchInfo::from_tool_spec(registered_spec, /*source_info*/ None)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        false
    }



    /// Returns the history needed for this payload before the invocation is built.
    fn conversation_history_requirement(
        &self,
        _payload: &ToolPayload,
    ) -> ConversationHistoryRequirement {
        ConversationHistoryRequirement::Full
    }

    /// Whether this executor observes the invocation cancellation token and
    /// completes any runtime-owned lifecycle cleanup before returning.
    fn handles_runtime_cancellation(&self) -> bool {
        false
    }

    fn handle(&self, invocation: Invocation) -> ToolExecutorFuture<'_>;
}
