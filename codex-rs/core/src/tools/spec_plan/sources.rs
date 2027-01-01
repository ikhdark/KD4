//! Collects the native tools that a turn can offer.

use crate::agent::task_capabilities::TypedToolClass;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::ApplyPatchHandler;
use crate::tools::handlers::ChecksumFileHandler;
use crate::tools::handlers::CodeGraphHandler;
use crate::tools::handlers::code_graph::Operation;
use crate::tools::handlers::DynamicToolHandler;
use crate::tools::handlers::ExecCommandHandler;
use crate::tools::handlers::ExecCommandHandlerOptions;
use crate::tools::handlers::ArchitectureHandler;
use crate::tools::handlers::GitBlameHandler;
use crate::tools::handlers::GitInspectionHandler;
use crate::tools::handlers::ListFilesHandler;
use crate::tools::handlers::ListMcpResourcesHandler;
use crate::tools::handlers::McpHandler;
use crate::tools::handlers::PlanHandler;
use crate::tools::handlers::ReadFileHandler;
use crate::tools::handlers::ReadMcpResourceHandler;
use crate::tools::handlers::ReadToolOutputHandler;
use crate::tools::handlers::RequestUserInputHandler;
use crate::tools::handlers::ViewImageHandler;
use crate::tools::handlers::WaitForEnvironmentHandler;
use crate::tools::handlers::WriteStdinHandler;
use crate::tools::handlers::extension_tools::ExtensionToolAdapter;
use codex_tools::builtin_specs::ViewImageToolOptions;
use crate::tools::registry::ToolExposure;
use codex_mcp::ToolInfo;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::openai_models::InputModality;
use codex_protocol::protocol::AskForApproval;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::can_request_original_image_detail;
use std::sync::Arc;
use tracing::instrument;
use tracing::warn;

use super::collaboration::add_collaboration_tools;
use super::CoreToolPlanContext;
use super::PlannedTools;
use super::restrict_worker_tool_exposure;
use super::search_tool_enabled;
use codex_login::AuthManager;

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
pub(super) fn add_tool_sources(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) -> Result<(), String> {
    add_unified_exec_tools(context, planned_tools);
    add_mcp_resource_tools(context, planned_tools);
    add_core_utility_tools(context, planned_tools);
    add_collaboration_tools(context, planned_tools);
    // Only operations available under the worker's authority enter its groups.
    restrict_worker_tool_exposure(
        context.step_context.turn.as_ref(),
        &mut planned_tools.runtimes,
        context.exposure_identity.worker_patch_exposed,
    );
    crate::tools::handlers::native_tools::consolidate_native_tools(
        &mut planned_tools.runtimes,
        search_tool_enabled(context.step_context.turn.as_ref()),
    )?;
    add_mcp_runtime_tools(context, planned_tools);
    add_extension_tools(context, planned_tools);
    add_dynamic_tools(context, planned_tools);
    Ok(())
}

/// The current approval policy determines whether command approval hints are advertised.
pub(crate) fn shell_approval_surface(turn_context: &TurnContext) -> bool {
    match turn_context.approval_policy.value() {
        AskForApproval::OnRequest => true,
        AskForApproval::Granular(config) => config.allows_sandbox_approval(),
        // Untrusted mode classifies commands by itself, without hints from the model.
        AskForApproval::UnlessTrusted | AskForApproval::Never => false,
    }
}

fn searchable_exposure(turn_context: &TurnContext) -> ToolExposure {
    if search_tool_enabled(turn_context) {
        ToolExposure::Deferred
    } else {
        ToolExposure::Direct
    }
}

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
fn add_unified_exec_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let turn_context = context.step_context.turn.as_ref();
    if context.step_context.environments.primary().is_none() {
        return;
    }

    let offer_approval_hints = shell_approval_surface(turn_context);
    planned_tools.add_with_authorization_class(
        ExecCommandHandler::new(ExecCommandHandlerOptions {
            allow_login_shell: turn_context.config.permissions.allow_login_shell,
            offer_approval_hints,
        }),
        TypedToolClass::Shell,
    );
    planned_tools.add_with_authorization_class(
        WriteStdinHandler::default(),
        TypedToolClass::Shell,
    );
    planned_tools.add_with_authorization_class(
        crate::tools::handlers::WaitProcessesHandler,
        TypedToolClass::Shell,
    );
    planned_tools.add_with_exposure_and_authorization_class(
        crate::tools::handlers::FailedCheckHandler,
        searchable_exposure(turn_context),
        TypedToolClass::Shell,
    );
}

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
fn add_mcp_resource_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    if context.mcp_tools.is_some() && context.exposure_identity.mcp_resources_available {
        let exposure = searchable_exposure(context.step_context.turn.as_ref());
        planned_tools.add_with_exposure_and_authorization_class(
            ListMcpResourcesHandler,
            exposure,
            TypedToolClass::DynamicExternal,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            ReadMcpResourceHandler,
            exposure,
            TypedToolClass::DynamicExternal,
        );
    }
}

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
fn add_core_utility_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let turn_context = context.step_context.turn.as_ref();
    let environments = &context.step_context.environments;
    let local_ready = environments.primary().is_some();
    let searchable = searchable_exposure(turn_context);
    planned_tools.add_with_authorization_class(ReadToolOutputHandler, TypedToolClass::ReadSearch);
    // Host context locators remain readable even when no execution environment exists.
    // The handler still requires an environment for ordinary filesystem paths.
    planned_tools.add_with_authorization_class(ReadFileHandler, TypedToolClass::ReadSearch);
    if local_ready || environments.starting().is_some() {
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::StructuredQueryHandler,
            searchable,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::RustGraphHandler,
            searchable,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::verification::Handler,
            searchable,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            ChecksumFileHandler,
            searchable,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::CheckSnapshotFreshnessHandler,
            searchable,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::ProjectHistoryHandler,
            searchable,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::WaitForFileHandler,
            searchable,
            TypedToolClass::ReadSearch,
        );
    }
    if local_ready {
        planned_tools.add_with_authorization_class(ListFilesHandler, TypedToolClass::ReadSearch);
        if crate::tools::handlers::FileSearchHandler::bundled_rg().is_ok() {
            planned_tools.add_with_authorization_class(
                crate::tools::handlers::FileSearchHandler,
                TypedToolClass::ReadSearch,
            );
        }
        for operation in Operation::ALL {
            planned_tools.add_with_exposure_and_authorization_class(
                CodeGraphHandler(operation),
                searchable,
                TypedToolClass::ReadSearch,
            );
        }
        planned_tools.add_with_exposure_and_authorization_class(
            GitBlameHandler,
            searchable,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            GitInspectionHandler,
            searchable,
            TypedToolClass::ReadSearch,
        );
        for operation in ArchitectureHandler::ALL {
            planned_tools.add_with_exposure_and_authorization_class(operation, searchable, TypedToolClass::ReadSearch);
        }
    }

    let is_worker = turn_context.session_source.is_non_root_agent();
    planned_tools.add_with_authorization_class(
        PlanHandler::for_role(is_worker),
        TypedToolClass::OwnTask,
    );

    if environments.starting().is_some() {
        planned_tools.add_with_authorization_class(
            WaitForEnvironmentHandler,
            TypedToolClass::CodeModeControl,
        );
    }

    if context.exposure_identity.request_user_input_eligible {
        planned_tools.add_with_exposure_and_authorization_class(
            RequestUserInputHandler,
            ToolExposure::DirectModelOnly,
            TypedToolClass::OwnTask,
        );
    }

    // The sole native patch entrypoint is runtime-owned, not catalog-selected.
    if local_ready {
        planned_tools.add_with_authorization_class(
            ApplyPatchHandler,
            TypedToolClass::StructuredEdit,
        );
    }


    if local_ready
        && turn_context
            .model_info
            .input_modalities
            .contains(&InputModality::Image)
    {
        planned_tools.add_with_authorization_class(
            ViewImageHandler::new(ViewImageToolOptions {
                can_request_original_image_detail: can_request_original_image_detail(
                    &turn_context.model_info,
                ),
            }),
            TypedToolClass::ReadSearch,
        );
    }
}

#[instrument(target = "codex_core::tools::spec_plan",
    level = "trace",
    skip_all,
    fields(
        direct_mcp_tool_count = context.mcp_tools.map_or(0, <[ToolInfo]>::len),
        deferred_mcp_tool_count = context.deferred_mcp_tools.map_or(0, <[ToolInfo]>::len)
    )
)]
fn add_mcp_runtime_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let authority = |tool: &codex_mcp::ToolInfo| {
        // Share the exact provider inputs used by remembered approvals. Do not
        // expose its raw provider values in the model-visible revision.
        let inputs = context
            .step_context
            .mcp
            .manager()
            .approval_authority(&tool.server_name);
        let canonical = codex_config::schema::canonicalize(&serde_json::json!({
            "provider": inputs,
            "server": tool.server_name,
            "origin": "stdio",
            "connector": null,
            "annotations": tool.tool.annotations,
        }));
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(canonical.to_string().as_bytes()))
    };
    if let Some(mcp_tools) = context.mcp_tools {
        for tool in mcp_tools {
            match McpHandler::new(tool.clone()) {
                Ok(handler) => {
                    planned_tools.add_mcp_runtime(handler, ToolExposure::Direct, authority(tool))
                }
                Err(err) => planned_tools.reject_tool(&tool.canonical_tool_name(), &err),
            }
        }
    }

    if let Some(deferred_mcp_tools) = context.deferred_mcp_tools {
        for tool in deferred_mcp_tools {
            // Deferred exposure also defers compiling the input contract to the
            // tool's first call; admission limits are still enforced here.
            match McpHandler::deferred(tool.clone()) {
                Ok(handler) => {
                    planned_tools.add_mcp_runtime(handler, ToolExposure::Deferred, authority(tool))
                }
                Err(err) => planned_tools.reject_tool(&tool.canonical_tool_name(), &err),
            }
        }
    }
}

#[instrument(target = "codex_core::tools::spec_plan",
    level = "trace",
    skip_all,
    fields(dynamic_tool_count = context.dynamic_tools.len())
)]
fn add_dynamic_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    for spec in context.dynamic_tools {
        match spec {
            DynamicToolSpec::Function(tool) => {
                let handler = match DynamicToolHandler::new(tool) {
                    Ok(handler) => handler,
                    Err(err) => {
                        planned_tools.reject_tool(&ToolName::plain(&tool.name), &err);
                        continue;
                    }
                };
                planned_tools
                    .add_with_authorization_class(handler, TypedToolClass::DynamicExternal);
            }
            DynamicToolSpec::Namespace(namespace) => {
                for tool in &namespace.tools {
                    let DynamicToolNamespaceTool::Function(tool) = tool;
                    let handler = match DynamicToolHandler::new_in_namespace(namespace, tool) {
                        Ok(handler) => handler,
                        Err(err) => {
                            planned_tools.reject_tool(
                                &ToolName::namespaced(&namespace.name, &tool.name),
                                &err,
                            );
                            continue;
                        }
                    };
                    planned_tools
                        .add_with_authorization_class(handler, TypedToolClass::DynamicExternal);
                }
            }
        }
    }
}

#[instrument(target = "codex_core::tools::spec_plan",
    level = "trace",
    skip_all,
    fields(extension_tool_executor_count = context.extension_tool_executors.len())
)]
fn add_extension_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    // Extension ToolContributor implementations are resolved into executors
    // before planning. Core only adapts those executors into its runtime set.
    append_extension_tool_executors(
        context.step_context.turn.as_ref(),
        context.extension_tool_executors,
        planned_tools,
    );
}

fn append_extension_tool_executors(
    turn_context: &TurnContext,
    executors: &[Arc<dyn ToolExecutor<ExtensionToolCall>>],
    planned_tools: &mut PlannedTools,
) {
    if executors.is_empty() {
        return;
    }

    for executor in executors.iter().cloned() {
        let tool_name = executor.tool_name();
        if tool_name == ToolName::namespaced(IMAGE_GEN_NAMESPACE, IMAGEGEN_TOOL_NAME)
            && !standalone_image_generation_model_visible(turn_context)
        {
            continue;
        }
        let spec = executor.spec();
        let Some(spec_tool_name) = spec.sole_callable_tool_name() else {
            let warning = format!(
                "Tool `{tool_name}` was not loaded because its specification must declare exactly one callable tool."
            );
            warn!(target: "codex_core::tools::spec_plan", "{warning}");
            planned_tools.warnings.push(warning);
            continue;
        };
        if spec_tool_name != tool_name {
            let warning = format!(
                "Tool `{tool_name}` was not loaded because its specification declares `{spec_tool_name}`."
            );
            warn!(target: "codex_core::tools::spec_plan", "{warning}");
            planned_tools.warnings.push(warning);
            continue;
        }
        // Top-level model tools are a fixed core-owned set; an extension
        // cannot add one. Its tools run only inside Code Mode.
        // Register the exact exposure checked here, even for a stateful contributor.
        let exposure = executor.exposure();
        if exposure == ToolExposure::DirectModelOnly {
            planned_tools.reject_tool(
                &tool_name,
                &"extension tools run only inside Code Mode `exec` and cannot be top-level model tools",
            );
            continue;
        }
        planned_tools.add_with_exposure_and_authorization_class(
            ExtensionToolAdapter::with_registered_spec(executor, spec),
            exposure,
            TypedToolClass::DynamicExternal,
        );
    }
}

pub(super) const IMAGE_GEN_NAMESPACE: &str = "image_gen";

pub(super) const IMAGEGEN_TOOL_NAME: &str = "imagegen";

pub(super) fn standalone_image_generation_model_visible(turn_context: &TurnContext) -> bool {
    turn_context
        .auth_manager
        .as_deref()
        .is_some_and(AuthManager::has_auth)
        && turn_context
            .model_info
            .input_modalities
            .contains(&InputModality::Image)
}
