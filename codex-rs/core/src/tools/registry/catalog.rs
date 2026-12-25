use codex_tools::ToolExposure;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use crate::agent::task_capabilities::TypedToolClass;
use crate::client_common::ToolSchemaArtifact;
use crate::FunctionCallError;
use crate::tools::context::ToolPayload;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use super::preflight::CodeModeArgumentPreflight;
use super::runtime::CoreToolRuntime;
use super::runtime::TerminalFailureReuse;
use super::runtime::ToolSemanticCapabilities;
use super::ToolRegistry;

const UNSUPPORTED_CALL_ADVICE: &str =
    "Rejected before execution; no tool was run. Use an exact name and call form from the current tool declarations.";
const NAME_CORRECTIONS_SCOPE: &str =
    "These are name corrections, not proof of equivalent behavior or permission.";
const TOOL_SEARCH_AVAILABLE: &str =
    " The registered tool_search can discover and activate tools; inspect its current contract.";
const REJECTION_SCOPE: &str =
    " Preserve earlier results and effects; this rejection does not authorize replaying other operations.";

pub(super) fn tool_not_registered_failure(
    message: String,
    code: codex_protocol::tool_failure::ToolFailureCode,
) -> FunctionCallError {
    // Preserve the calling path's correction category without presenting a
    // missing registration as a schema error or as an authorization decision.
    let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(code, message);
    failure.details = Some(serde_json::json!({"unavailable": super::ToolUnavailableReason::ToolNotRegistered}));
    FunctionCallError::structured(failure)
}

pub(super) fn unsupported_tool_call_message(
    payload: &ToolPayload,
    tool_name: &ToolName,
    tools: &HashMap<ToolName, RegisteredTool>,
) -> String {
    let message = match payload {
        ToolPayload::Custom { .. } => format!("unsupported custom tool call: {tool_name}"),
        _ => format!("unsupported call: {tool_name}"),
    };
    let leaf = tool_name.name.rsplit('.').next().unwrap_or(&tool_name.name);
    let mut alternatives = tools.iter()
        .filter(|(name, tool)| {
            tool.exposure() != ToolExposure::Hidden
                && (name.name == tool_name.name || name.name == leaf)
        })
        .map(|(name, _)| name.to_string()).collect::<Vec<_>>();
    alternatives.sort();
    let mut message = format!("{message}. {UNSUPPORTED_CALL_ADVICE}");
    if !alternatives.is_empty() {
        message.push_str(&format!(" Current catalog names with this leaf: {}. {NAME_CORRECTIONS_SCOPE}", alternatives.join(", ")));
    }
    if tools.values().any(|tool| {
        tool.exposure() != ToolExposure::Hidden
            && tool.native_name() == Some(codex_tools::TOOL_SEARCH_TOOL_NAME)
    }) {
        message.push_str(TOOL_SEARCH_AVAILABLE);
    }
    message.push_str(REJECTION_SCOPE);
    message
}

pub(crate) struct RegisteredTool {
    provider_authority: Option<String>,
    tool_name: ToolName,
    runtime: Arc<dyn CoreToolRuntime>,
    exposure: ToolExposure,
    authorization_class: TypedToolClass,
    spec: ToolSpec,
    canonical_spec_sha256: OnceLock<String>,
    effective_input_schema: OnceLock<Option<Value>>,
    effective_contract_revision: OnceLock<String>,
    search_info: OnceLock<Option<codex_tools::ToolSearchInfo>>,
    pub(super) code_mode_argument_preflight: Arc<CodeModeArgumentPreflight>,
}

impl RegisteredTool {
    pub(crate) fn new(
        runtime: Arc<dyn CoreToolRuntime>,
        authorization_class: TypedToolClass,
    ) -> Self {
        let exposure = runtime.exposure();
        Self::with_exposure(runtime, exposure, authorization_class)
    }

    pub(crate) fn with_exposure(
        runtime: Arc<dyn CoreToolRuntime>,
        exposure: ToolExposure,
        authorization_class: TypedToolClass,
    ) -> Self {
        assert_ne!(
            authorization_class,
            TypedToolClass::Unknown,
            "registered tools must declare an authorization class"
        );
        let spec = runtime.spec();
        let tool_name = spec.sole_callable_tool_name().unwrap_or_else(|| {
            panic!("registered runtime specs must declare exactly one callable tool")
        });
        Self {
            tool_name,
            runtime,
            provider_authority: None,
            exposure,
            authorization_class,
            spec,
            canonical_spec_sha256: OnceLock::new(),
            effective_input_schema: OnceLock::new(),
            effective_contract_revision: OnceLock::new(),
            search_info: OnceLock::new(),
            code_mode_argument_preflight: Arc::new(CodeModeArgumentPreflight::default()),
        }
    }

    pub(crate) fn runtime(&self) -> &Arc<dyn CoreToolRuntime> {
        &self.runtime
    }

    pub(crate) fn with_provider_authority(mut self, authority: String) -> Self {
        self.effective_contract_revision.take();
        self.provider_authority = Some(authority);
        self
    }

    pub(crate) fn provider_authority(&self) -> Option<&str> {
        self.provider_authority.as_deref()
    }

    pub(crate) fn tool_name(&self) -> &ToolName {
        &self.tool_name
    }

    /// Native result adapters require the registered owner, not just a matching leaf.
    pub(crate) fn native_name(&self) -> Option<&str> {
        if self.tool_name.namespace.is_some() {
            return None;
        }
        let name = self.tool_name.name.as_str();
        let owned = match name {
            codex_tools::TOOL_SEARCH_TOOL_NAME => self.authorization_class == TypedToolClass::ReadSearch
                && matches!(self.spec(), ToolSpec::ToolSearch { .. }),
            "read_file" | "read_tool_output" => self.authorization_class == TypedToolClass::ReadSearch,
            "exec_command" | "cargo_workspace" => self.runtime.is_native_command(),
            "write_stdin" => self.authorization_class == TypedToolClass::Shell,
            "apply_patch" => self.authorization_class == TypedToolClass::StructuredEdit,
            _ => !matches!(self.authorization_class, TypedToolClass::DynamicExternal | TypedToolClass::Unknown),
        };
        owned.then_some(name)
    }

    pub(crate) fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    pub(crate) fn authorization_class(&self) -> TypedToolClass {
        self.authorization_class
    }

    pub(crate) fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    pub(crate) fn spec_mut(&mut self) -> &mut ToolSpec {
        self.canonical_spec_sha256.take();
        self.effective_input_schema.take();
        self.effective_contract_revision.take();
        self.search_info.take();
        self.code_mode_argument_preflight = Arc::new(CodeModeArgumentPreflight::default());
        &mut self.spec
    }

    pub(crate) fn canonical_spec_sha256(&self) -> &str {
        self.canonical_spec_sha256.get_or_init(|| {
            let canonical_spec = self.spec.callable_contract();
            hex::encode(Sha256::digest(
                serde_json::to_vec(&canonical_spec).unwrap_or_default(),
            ))
        })
    }

    /// Capture the executable schema once, shared by validation and declarations.
    pub(crate) fn effective_input_schema(&self) -> Option<&Value> {
        self.effective_input_schema
            .get_or_init(|| {
                self.runtime
                    .code_mode_input_schema()
                    .or_else(|| self.spec.input_schema_for(&self.tool_name))
            })
            .as_ref()
    }

    pub(crate) fn effective_contract_revision(&self) -> &str {
        self.effective_contract_revision.get_or_init(|| {
            let contract = serde_json::json!({
                "version": 1,
                "identity": self.tool_name,
                "provider_authority": self.provider_authority(),
                "contract": self.spec.effective_callable_contract(
                    &self.tool_name, self.effective_input_schema(),
                ),
            });
            format!(
                "v1:{}",
                hex::encode(Sha256::digest(contract.to_string().as_bytes()))
            )
        })
    }

    pub(crate) fn search_info(&self) -> Option<codex_tools::ToolSearchInfo> {
        self.search_info_ref().cloned()
    }

    pub(crate) fn search_info_ref(&self) -> Option<&codex_tools::ToolSearchInfo> {
        self.search_info
            .get_or_init(|| self.runtime.search_info_for_registered_spec(&self.spec))
            .as_ref()
    }

    pub(crate) fn set_exposure(&mut self, exposure: ToolExposure) {
        self.exposure = exposure;
    }
}

impl ToolRegistry {
    fn new(tools: HashMap<ToolName, RegisteredTool>) -> Self {
        Self {
            tools,
            model_visible_schemas: Arc::new(ToolSchemaArtifact::default()),
        }
    }


    pub(crate) fn from_unique_registered_tools(
        tools: impl IntoIterator<Item = RegisteredTool>,
    ) -> Self {
        let tools_by_name = tools
            .into_iter()
            .map(|tool| (tool.tool_name().clone(), tool))
            .collect();
        Self::new(tools_by_name)
    }


    fn tool(&self, name: &ToolName) -> Option<Arc<dyn CoreToolRuntime>> {
        self.tools.get(name).map(|tool| Arc::clone(tool.runtime()))
    }


    pub(crate) fn registered_tool(&self, name: &ToolName) -> Option<&RegisteredTool> {
        self.tools.get(name)
    }

    pub(crate) fn tool_exposure(&self, name: &ToolName) -> Option<ToolExposure> {
        self.tools.get(name).map(RegisteredTool::exposure)
            .filter(|exposure| *exposure != ToolExposure::Hidden)
    }

    pub(crate) fn tool_authorization_class(&self, name: &ToolName) -> Option<TypedToolClass> {
        self.tools
            .get(name)
            .map(RegisteredTool::authorization_class)
    }


    pub(crate) fn unsupported_call(
        &self,
        name: &ToolName,
        payload: &ToolPayload,
    ) -> FunctionCallError {
        tool_not_registered_failure(
            unsupported_tool_call_message(payload, name, &self.tools),
            codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
        )
    }

    pub(crate) fn set_model_visible_specs(&mut self, specs: Vec<ToolSpec>) {
        self.model_visible_schemas = Arc::new(ToolSchemaArtifact::new(specs));
    }

    pub(crate) fn model_visible_schemas(&self) -> Arc<ToolSchemaArtifact> {
        Arc::clone(&self.model_visible_schemas)
    }

    pub(crate) fn manifest_entries(&self) -> Vec<&RegisteredTool> {
        let mut entries = self.tools.values()
            .filter(|tool| tool.exposure() != ToolExposure::Hidden)
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| left.tool_name().cmp(right.tool_name()));
        entries
    }
}

impl ToolRegistry {
    pub(crate) fn supports_parallel_tool_calls(&self, name: &ToolName) -> Option<bool> {
        let tool = self.tools.get(name)?;
        Some(tool.runtime().supports_parallel_tool_calls())
    }

    pub(crate) fn waits_for_runtime_cancellation(&self, name: &ToolName) -> Option<bool> {
        let tool = self.tool(name)?;
        Some(tool.waits_for_runtime_cancellation())
    }

    pub(crate) fn cancellation_requires_commit_barrier(&self, name: &ToolName) -> Option<bool> {
        Some(self.tool(name)?.cancellation_requires_commit_barrier())
    }

    /// The registered runtime's classification identity; unregistered names
    /// classify as themselves.
    pub(crate) fn semantic_tool_name(&self, name: &ToolName) -> ToolName {
        self.tools
            .get(name)
            .map_or_else(|| name.clone(), |tool| tool.runtime().semantic_tool_name())
    }

    pub(crate) fn semantic_capabilities(&self, name: &ToolName) -> ToolSemanticCapabilities {
        let Some(tool) = self.tools.get(name) else {
            return ToolSemanticCapabilities {
                mutation: true,
                ..Default::default()
            };
        };
        ToolSemanticCapabilities {
            // External tool annotations are advisory, not read-only authority.
            mutation: matches!(
                tool.authorization_class(),
                TypedToolClass::StructuredEdit | TypedToolClass::DynamicExternal
            ),
            coordination: matches!(
                tool.authorization_class(),
                TypedToolClass::AgentCommunication | TypedToolClass::RootTaskControl
            ),
            native_command: tool.runtime().is_native_command(),
        }
    }

    pub(crate) fn terminal_failure_reuse(&self, name: &ToolName) -> TerminalFailureReuse {
        self.tools
            .get(name)
            .map_or(TerminalFailureReuse::Never, |tool| {
                tool.runtime().terminal_failure_reuse()
            })
    }

    pub(crate) fn prepares_during_workspace_baseline(&self, name: &ToolName) -> bool {
        self.tool(name)
            .is_some_and(|tool| tool.prepares_during_workspace_baseline())
    }

    pub(crate) fn permits_shared_workspace_observation(
        &self,
        name: &ToolName,
        payload: &ToolPayload,
    ) -> bool {
        self.tool(name)
            .is_some_and(|tool| tool.permits_shared_workspace_observation(payload))
    }

    pub(crate) fn is_workspace_independent(&self, name: &ToolName) -> bool {
        self.tool(name)
            .is_some_and(|tool| tool.is_workspace_independent())
    }

    pub(crate) fn delegates_workspace_admission(
        &self,
        name: &ToolName,
        payload: &ToolPayload,
    ) -> bool {
        self.tool(name).is_some_and(|tool| {
            tool.delegates_workspace_admission() || tool.controls_process(payload)
                || tool.waits_for_workspace_changes(payload)
        })
    }

    pub(crate) fn native_addition_paths(
        &self,
        name: &ToolName,
        payload: &ToolPayload,
    ) -> Option<Vec<std::path::PathBuf>> {
        self.tool(name)?.native_addition_paths(payload)
    }

    pub(crate) fn cancellation_cleanup_deadline(&self, name: &ToolName) -> std::time::Duration {
        self.tool(name)
            .map(|tool| tool.cancellation_cleanup_deadline())
            .unwrap_or(crate::tools::parallel::TOOL_RUNTIME_CLEANUP_DEADLINE)
            .clamp(
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(120),
            )
    }

    pub(crate) fn cancellation_recovery(
        &self,
        name: &ToolName,
        result: Option<&Value>,
        error: Option<&str>,
    ) -> crate::tools::context::ToolEffectRecovery {
        self.tool(name).map_or_else(
            || crate::tools::context::ToolEffectRecovery::unknown(result, error),
            |runtime| runtime.cancellation_recovery(result, error),
        )
    }

    pub(crate) fn owns_unified_exec_processes(&self, name: &ToolName) -> Option<bool> {
        let tool = self.tool(name)?;
        Some(tool.owns_unified_exec_processes())
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::tools) enum ToolUnavailableReason {
    ToolNotRegistered,
    NetworkPolicyAmendment,
}
