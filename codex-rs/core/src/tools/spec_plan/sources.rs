use crate::agent::task_capabilities::TypedToolClass;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::ApplyPatchHandler;
use crate::tools::handlers::CanonicalPathsHandler;
use crate::tools::handlers::CargoWorkspaceHandler;
use crate::tools::handlers::ChecksumFileHandler;
use crate::tools::handlers::ClassifyPathsHandler;
use crate::tools::handlers::CompareArtifactsHandler;
use crate::tools::handlers::DynamicToolHandler;
use crate::tools::handlers::ExecCommandHandler;
use crate::tools::handlers::ExecCommandHandlerOptions;
use crate::tools::handlers::GitBlameHandler;
use crate::tools::handlers::LineEndingDiagnosticsHandler;
use crate::tools::handlers::LineMapHandler;
use crate::tools::handlers::ListAvailablePluginsToInstallHandler;
use crate::tools::handlers::ListFilesHandler;
use crate::tools::handlers::ListMcpResourcesHandler;
use crate::tools::handlers::LookupExecutableHandler;
use crate::tools::handlers::McpHandler;
use crate::tools::handlers::PlanHandler;
use crate::tools::handlers::ReadFileHandler;
use crate::tools::handlers::ReadMcpResourceHandler;
use crate::tools::handlers::ReadToolOutputHandler;
use crate::tools::handlers::RequestPluginInstallHandler;
use crate::tools::handlers::RequestUserInputHandler;
use crate::tools::handlers::ViewImageHandler;
use crate::tools::handlers::WaitForEnvironmentHandler;
use crate::tools::handlers::WriteStdinHandler;
use crate::tools::handlers::allows_inline_sandbox_approval;
use crate::tools::handlers::extension_tools::ExtensionToolAdapter;
use codex_tools::builtin_specs::ViewImageToolOptions;
use crate::tools::registry::ToolExposure;
use codex_mcp::ToolInfo;
use codex_protocol::dynamic_tools::DynamicToolNamespaceTool;
use codex_protocol::dynamic_tools::DynamicToolSpec;
use codex_protocol::openai_models::InputModality;
use codex_tools::ToolCall as ExtensionToolCall;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::can_request_original_image_detail;
use codex_tools::collect_request_plugin_install_entries;
use std::sync::Arc;
use tracing::instrument;
use tracing::warn;

use super::collaboration::add_collaboration_tools;
use super::CoreToolPlanContext;
use super::IMAGE_GEN_NAMESPACE;
use super::IMAGEGEN_TOOL_NAME;
use super::PlannedTools;
use super::restrict_worker_tool_exposure;
use super::search_tool_enabled;
use super::standalone_image_generation_model_visible;

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
pub(super) fn add_tool_sources(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) -> Result<(), String> {
    // Build the benchmark catalog from scratch, before Code Mode records
    // nested capabilities. No shell, process aliases, edits, agents, plugins,
    // recovery readers, or caller-supplied tools enter this registry.
    if codex_sandboxing::retrieval_fixture().is_some() {
        planned_tools.add_with_authorization_class(ReadFileHandler, TypedToolClass::ReadSearch);
        planned_tools.add_with_authorization_class(ListFilesHandler, TypedToolClass::ReadSearch);
        crate::tools::handlers::FileSearchHandler::bundled_rg()
            .map_err(|e| format!("retrieval fixture requires trusted bundled ripgrep: {e}"))?;
        planned_tools.add_with_authorization_class(
            crate::tools::handlers::FileSearchHandler, TypedToolClass::ReadSearch,
        );
        return crate::tools::handlers::native_tools::consolidate_native_tools(
            &mut planned_tools.runtimes, search_tool_enabled(context.step_context.turn.as_ref()),
        );
    }
    add_unified_exec_tools(context, planned_tools);
    if !cfg!(windows) {
        for runtime in &mut planned_tools.runtimes {
            crate::tools::handlers::shell_spec::omit_windows_shell_guidance(runtime.spec_mut());
        }
    }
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
    allows_inline_sandbox_approval(turn_context.approval_policy.value())
}

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
fn add_unified_exec_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let turn_context = context.step_context.turn.as_ref();
    if context.step_context.environments.primary().is_none() {
        return;
    }

    let allow_escalated_sandbox_permissions = shell_approval_surface(turn_context);
    planned_tools.add_with_authorization_class(
        ExecCommandHandler::new(ExecCommandHandlerOptions {
            allow_login_shell: turn_context.config.permissions.allow_login_shell,
            allow_escalated_sandbox_permissions,
        }),
        TypedToolClass::Shell,
    );
    planned_tools.add_with_exposure_and_authorization_class(
        CargoWorkspaceHandler,
        if search_tool_enabled(turn_context) {
            ToolExposure::Deferred
        } else {
            ToolExposure::Direct
        },
        TypedToolClass::Shell,
    );
    let terminal_timeout = turn_context.config.background_terminal_max_timeout;
    planned_tools.add_with_authorization_class(
        WriteStdinHandler::new(terminal_timeout),
        TypedToolClass::Shell,
    );
    planned_tools.add_with_authorization_class(
        crate::tools::handlers::WaitProcessesHandler::new(terminal_timeout),
        TypedToolClass::Shell,
    );
}

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
fn add_mcp_resource_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    if context.mcp_tools.is_some() && context.exposure_identity.mcp_resources_available {
        let exposure = if search_tool_enabled(context.step_context.turn.as_ref()) {
            ToolExposure::Deferred
        } else {
            ToolExposure::Direct
        };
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
    planned_tools.add_with_authorization_class(ReadToolOutputHandler, TypedToolClass::ReadSearch);
    planned_tools.add_with_exposure_and_authorization_class(
        CompareArtifactsHandler,
        if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
        TypedToolClass::ReadSearch,
    );
    planned_tools.add_with_exposure_and_authorization_class(
        LineMapHandler,
        if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
        TypedToolClass::ReadSearch,
    );
    // Host skill locators remain readable even when no execution environment exists.
    // The handler still requires an environment for ordinary filesystem paths.
    planned_tools.add_with_authorization_class(ReadFileHandler, TypedToolClass::ReadSearch);
    if local_ready || environments.starting().is_some() {
        planned_tools.add_with_exposure_and_authorization_class(
            LookupExecutableHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::BackendCapabilitiesHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            CanonicalPathsHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::StructuredQueryHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            ChecksumFileHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            LineEndingDiagnosticsHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::CheckSnapshotFreshnessHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_authorization_class(
            crate::tools::handlers::ReadStatusHandler,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::WaitForFileHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
            TypedToolClass::ReadSearch,
        );
    }
    if local_ready {
        planned_tools.add_with_authorization_class(ListFilesHandler, TypedToolClass::ReadSearch);
        // Native Git tools require full disk read access.
        if turn_context
            .file_system_sandbox_policy()
            .has_full_disk_read_access()
        {
            if crate::tools::handlers::FileSearchHandler::bundled_rg().is_ok() {
                planned_tools.add_with_authorization_class(
                    crate::tools::handlers::FileSearchHandler,
                    TypedToolClass::ReadSearch,
                );
            }
            planned_tools.add_with_exposure_and_authorization_class(
                crate::tools::handlers::GitInspectionHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            planned_tools.add_with_exposure_and_authorization_class(
                crate::tools::handlers::GitStatusHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            planned_tools.add_with_exposure_and_authorization_class(
                crate::tools::handlers::GitConflictsHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            planned_tools.add_with_exposure_and_authorization_class(
                ClassifyPathsHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            planned_tools.add_with_exposure_and_authorization_class(
                GitBlameHandler,
                if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                TypedToolClass::ReadSearch,
            );
            // Host-side readers, gated like Git: they read local files or
            // processes directly rather than through the environment.
            if cfg!(windows) {
                planned_tools.add_with_exposure_and_authorization_class(
                    crate::tools::handlers::ListProcessesHandler,
                    if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
                    TypedToolClass::ReadSearch,
                );
            }
        }
        planned_tools.add_with_authorization_class(
            crate::tools::handlers::SaveTurnDiffHandler,
            TypedToolClass::StructuredEdit,
        );
    }

    planned_tools.add_with_authorization_class(
        PlanHandler,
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

    // KD4 has no sandbox: commands and file tools already run with full access,
    // so the legacy `request_permissions` tool is not offered.

    let plugin_install_exposure = if search_tool_enabled(turn_context) {
        ToolExposure::Deferred
    } else {
        ToolExposure::Direct
    };
    if let Some(candidates) = context
            .tool_suggest_candidates
            .filter(|candidates| !candidates.tools.is_empty())
    {
        if candidates.presentation == crate::tools::router::ToolSuggestPresentation::ListTool {
            planned_tools.add_with_exposure_and_authorization_class(
                ListAvailablePluginsToInstallHandler::new(collect_request_plugin_install_entries(
                    &candidates.tools,
                )),
                plugin_install_exposure,
                TypedToolClass::ReadSearch,
            );
        }
        planned_tools.add_with_exposure_and_authorization_class(
            RequestPluginInstallHandler::new(candidates.tools.clone(), candidates.presentation),
            plugin_install_exposure,
            TypedToolClass::DynamicExternal,
        );
    } else if context.tool_suggest_candidates.is_none() {
        planned_tools.add_with_exposure_and_authorization_class(
            ListAvailablePluginsToInstallHandler::on_demand(),
            plugin_install_exposure,
            TypedToolClass::ReadSearch,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            RequestPluginInstallHandler::on_demand(),
            plugin_install_exposure,
            TypedToolClass::DynamicExternal,
        );
    }

    // The sole native patch entrypoint is runtime-owned, not catalog-selected.
    if local_ready {
        planned_tools.add_with_authorization_class(
            ApplyPatchHandler,
            TypedToolClass::StructuredEdit,
        );
        planned_tools.add_with_exposure_and_authorization_class(
            crate::tools::handlers::workspace::WorkspaceHandler,
            if search_tool_enabled(turn_context) { ToolExposure::Deferred } else { ToolExposure::Direct },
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
        if executor.exposure() == ToolExposure::DirectModelOnly {
            planned_tools.reject_tool(
                &tool_name,
                &"extension tools run only inside Code Mode `exec` and cannot be top-level model tools",
            );
            continue;
        }
        planned_tools.add_with_authorization_class(
            ExtensionToolAdapter::with_registered_spec(executor, spec),
            TypedToolClass::DynamicExternal,
        );
    }
}
