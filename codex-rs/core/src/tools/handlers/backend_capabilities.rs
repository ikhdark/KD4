//! The backend_capabilities tool.

mod configuration_identity;

use std::collections::BTreeMap;

use codex_exec_server::CapabilityQuery;
use codex_exec_server::CapabilitySupport;
use codex_tools::JsonSchema;
use codex_tools::JsonToolOutput;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolName;
use codex_tools::ToolSpec;
use serde::Deserialize;
use serde_json::json;

use crate::FunctionCallError;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::wait_for_tool_environment;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
pub(crate) use configuration_identity::configuration_identity;
pub(crate) use configuration_identity::effective_snapshot;
pub(crate) use configuration_identity::shell_environment_policy_identity;
pub(crate) use configuration_identity::turn_configuration;

pub(crate) struct BackendCapabilitiesHandler;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default)]
    operations: Vec<String>,
    #[serde(default)]
    preflight: bool,
}

impl ToolExecutor<ToolInvocation> for BackendCapabilitiesHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("backend_capabilities")
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "backend_capabilities".into(),
            description: "Refresh versioned, advisory operation support for the local execution backend and configuration. Optional operations are exact method IDs (for example process/startOwned, fs/readFileRange, fs/mutateFileIfMatches), not tool names. Returns supported, unsupported or unknown; an incomplete native inventory cannot establish lack of support. Omit operations to enumerate known methods. Backend manifest binds incarnation, version and runtime configuration; configuration_revision additionally binds the selected cwd and execution configuration. Support is method-level, not a guarantee for particular arguments, resources or callers. It never grants permission, approves a command, changes policy or replaces execution-time validation. Capabilities may change immediately; execute through the normal owning tool, which revalidates support and permissions. Stale revisions require fresh discovery and reconsideration, never automatic replay. Does not probe by executing operations or fall back to the host.".into(),
            strict: false,
            defer_loading: None,
            parameters: JsonSchema::object(BTreeMap::from([
                ("operations".into(), JsonSchema::array(JsonSchema::string(None), Some("At most 64 exact operation IDs, each 1-128 UTF-8 bytes without control characters. Empty enumerates known methods.".into()))),
                ("preflight".into(), JsonSchema::boolean(Some("Also verify workspace directory availability through the selected backend under inherited permissions. Returns effective model/restriction configuration identity. This is an observation, not launch permission; startup and generation recheck sensitive conditions.".into()))),
            ]), None, Some(false.into())),
            output_schema: Some(json!({
                "type":"object",
                "properties":{
                    "environment_id":{"type":"string"}, "cwd":{"type":"string"},
                    "configuration_revision":{"type":"string"}, "advisory_only":{"const":true},
                    "effective_configuration":{"type":"object"}, "workspace_checked":{"type":"boolean"},
                    "capabilities":{"type":"object","properties":{
                        "schemaVersion":{"type":"integer"}, "manifest":{"type":["object","null"]},
                        "inventoryComplete":{"type":"boolean"},
                        "operations":{"type":"object","additionalProperties":{"enum":[
                            CapabilitySupport::Supported, CapabilitySupport::Unsupported, CapabilitySupport::Unknown,
                        ]}}
                    },"required":["schemaVersion","manifest","inventoryComplete","operations"]}
                },
                "required":["environment_id","cwd","configuration_revision","advisory_only","capabilities"]
            }).into()),
        })
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        let discovered = async move {
            let ToolPayload::Function { ref arguments } = invocation.payload else {
                return Err(FunctionCallError::RespondToModel(
                    "backend_capabilities requires function arguments".into(),
                ));
            };
            let args: Arguments = parse_arguments(arguments)?;
            let query = CapabilityQuery {
                methods: args.operations,
            };
            query
                .validate()
                .map_err(|error| FunctionCallError::RespondToModel(error.into()))?;
            let environment = wait_for_tool_environment(
                &invocation.step_context.environments,
                &invocation.cancellation_token,
            )
            .await?
            .ok_or_else(|| {
                FunctionCallError::RespondToModel(
                    "backend_capabilities requires a selected execution environment".into(),
                )
            })?;
            let turn = &invocation.step_context.turn;
            let mut configuration = turn_configuration(turn)?;
            // The configured preference can change after turn creation. Use
            // the sampling and transport rules without emitting their warnings.
            let configured_tier = invocation.session.configured_service_tier().await;
            let service_tier = crate::session::get_service_tier(
                configured_tier.clone(),
                turn.config.features.enabled(codex_features::Feature::FastMode),
                &turn.model_info,
            );
            configuration["configured_service_tier"] = json!(configured_tier);
            configuration["catalog_default_service_tier"] = json!(turn.model_info.default_service_tier);
            configuration["service_tier"] = json!(turn.model_info.service_tier_for_request(service_tier));
            let value = effective_snapshot(
                &environment, environment.cwd(),
                codex_file_system::FileSystemSandboxContext::default(),
                configuration, query, args.preflight,
                &invocation.cancellation_token,
            ).await?;
            // The operations map already enumerates known methods or answers
            // the requested IDs. Keep the complete manifest for native consumers.
            let mut model_value = value.clone();
            let output = if let Some(manifest) = model_value
                .pointer_mut("/capabilities/manifest")
                .and_then(serde_json::Value::as_object_mut)
            {
                manifest.remove("methods");
                JsonToolOutput::new(value).with_model_value(model_value)
            } else {
                JsonToolOutput::new(value)
            };
            crate::tools::context::ensure_exact_model_delivery(&output, &invocation)?;
            Ok(boxed_tool_output(output))
        };
        // Discovery never probes by executing operations; a legacy failure
        // leaves no effects to recover. `effective_snapshot` callers keep theirs.
        Box::pin(async move {
            discovered
                .await
                .map_err(super::read_tool_output::settled_recovery_failure)
        })
    }
}

impl CoreToolRuntime for BackendCapabilitiesHandler {
    fn cancellation_cleanup_policy(&self) -> crate::tools::registry::ToolCleanupPolicy {
        crate::tools::registry::ToolCleanupPolicy::InterruptibleRead
    }
}
