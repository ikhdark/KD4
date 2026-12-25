//! Owns the planned tools with their unique names.

use std::collections::HashSet;
use std::sync::Arc;

use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use tracing::warn;

use crate::agent::task_capabilities::TypedToolClass;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::CodeModeWaitHandler;
use crate::tools::handlers::McpHandler;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::RegisteredTool;
use crate::tools::registry::ToolExposure;
use super::tool_search::search_tool_enabled;

const REPAIR_INSTALLED_CONTRACT: &str =
    "Repair the installed contract; repeated discovery will not make it callable.";
const NAME_CONFLICT_ADVICE: &str = "Rename or disable the conflicting tool.";

pub(in crate::tools) const REJECTED_TOOL_WARNING_PREFIX: &str = "Tool registration rejected (not callable): ";

#[derive(Default)]
pub(super) struct PlannedTools {
    pub(super) runtimes: Vec<RegisteredTool>,
    pub(super) warnings: Vec<String>,
}

impl PlannedTools {
    pub(super) fn reject_tool(&mut self, name: &ToolName, error: &dyn std::fmt::Display) {
        warn!(target: super::LOG_TARGET, %name, %error, "tool registration rejected");
        // Diagnostic metadata only: never register a permissive replacement.
        let count = self
            .warnings
            .iter()
            .filter(|warning| warning.starts_with(REJECTED_TOOL_WARNING_PREFIX))
            .count();
        if count > 16 {
            return;
        }
        let warning = if count == 16 {
            format!(
                "{REJECTED_TOOL_WARNING_PREFIX}additional rejected tools omitted; see host logs."
            )
        } else {
            let bounded = |text: String, limit| {
                if text.len() <= limit {
                    text
                } else {
                    format!("{}…", &text[..text.floor_char_boundary(limit)])
                }
            };
            format!(
                "{REJECTED_TOOL_WARNING_PREFIX}{}: {}. {REPAIR_INSTALLED_CONTRACT}",
                bounded(name.to_string(), 256),
                bounded(error.to_string(), 384)
            )
        };
        self.warnings.push(warning);
    }

    pub(super) fn add_with_authorization_class<T>(&mut self, handler: T, class: TypedToolClass)
    where
        T: CoreToolRuntime + 'static,
    {
        self.runtimes
            .push(RegisteredTool::new(Arc::new(handler), class));
    }

    pub(super) fn add_arc_with_exposure_and_authorization_class(
        &mut self,
        runtime: Arc<dyn CoreToolRuntime>,
        exposure: ToolExposure,
        class: TypedToolClass,
    ) {
        self.runtimes
            .push(RegisteredTool::with_exposure(runtime, exposure, class));
    }

    pub(super) fn add_with_exposure_and_authorization_class<T>(
        &mut self,
        handler: T,
        exposure: ToolExposure,
        class: TypedToolClass,
    ) where
        T: CoreToolRuntime + 'static,
    {
        self.runtimes.push(RegisteredTool::with_exposure(
            Arc::new(handler),
            exposure,
            class,
        ));
    }

    pub(super) fn add_mcp_runtime(&mut self, handler: McpHandler, exposure: ToolExposure, authority: String) {
        self.runtimes.push(
            RegisteredTool::with_exposure(
                Arc::new(handler),
                exposure,
                TypedToolClass::DynamicExternal,
            )
            .with_provider_authority(authority),
        );
    }

    pub(super) fn runtimes(&self) -> &[RegisteredTool] {
        &self.runtimes
    }
}

fn retain_unique_tool_name(
    seen_tool_names: &mut HashSet<ToolName>,
    tool_name: ToolName,
    warnings: &mut Vec<String>,
) -> bool {
    if seen_tool_names.insert(tool_name.clone()) {
        return true;
    }

    let warning = format!(
        "Tool `{tool_name}` was not loaded because that name is already registered. {NAME_CONFLICT_ADVICE}"
    );
    warn!(target: super::LOG_TARGET, "{warning}");
    warnings.push(warning);
    false
}

pub(super) fn retain_unique_planned_tool_names(planned_tools: &mut PlannedTools) {
    let PlannedTools {
        runtimes,
        warnings,
    } = planned_tools;
    let mut seen_tool_names = HashSet::new();
    runtimes.retain(|runtime| {
        retain_unique_tool_name(&mut seen_tool_names, runtime.tool_name().clone(), warnings)
    });
}

pub(super) fn reserve_generated_control_names(turn_context: &TurnContext, planned_tools: &mut PlannedTools) {
    let mut reserved = HashSet::from([
        ToolName::plain(codex_code_mode::PUBLIC_TOOL_NAME),
        CodeModeWaitHandler.tool_name(),
    ]);
    // Resolve code-mode collisions first: a displaced deferred tool must not
    // cause tool search to capture a contract absent from the final registry.
    let has_searchable_tools = planned_tools.runtimes.iter().any(|tool| {
        !reserved.contains(tool.tool_name())
            && tool.exposure() == ToolExposure::Deferred
            && tool.search_info_ref().is_some()
    });
    if search_tool_enabled(turn_context) && has_searchable_tools {
        reserved.insert(ToolName::plain(codex_tools::TOOL_SEARCH_TOOL_NAME));
    }
    let PlannedTools {
        runtimes, warnings, ..
    } = planned_tools;
    runtimes.retain(|tool| {
        retain_unique_tool_name(&mut reserved, tool.tool_name().clone(), warnings)
    });
}
