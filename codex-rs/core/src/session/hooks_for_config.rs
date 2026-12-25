//! Owns which hooks a session runs for a configuration.

use std::sync::Arc;

use arc_swap::ArcSwapOption;
use codex_hooks::HooksConfig;

use crate::hook_mcp_executor::CoreHookMcpExecutor;
use crate::session::*;

/// The hooks found for a configuration. They run only once bound to the
/// session's MCP runtime, which at startup exists later than the hooks do.
pub(in crate::session) struct DiscoveredHooks(Hooks);

impl DiscoveredHooks {
    pub(in crate::session) fn startup_warnings(&self) -> &[String] {
        self.0.startup_warnings()
    }

    pub(in crate::session) fn bind_mcp_runtime(
        self,
        runtime: Arc<ArcSwapOption<McpRuntimeSnapshot>>,
        thread_id: ThreadId,
    ) -> Hooks {
        self.0.with_mcp_executor(Arc::new(CoreHookMcpExecutor { runtime, thread_id }))
    }
}

/// Builds the hook engine for one config snapshot, including any enabled plugin hooks.
pub(in crate::session) async fn build_hooks_for_config(
    config: &Config,
    plugins_manager: &PluginsManager,
    shell: Arc<dyn codex_hooks::HookShell>,
    session_source: &SessionSource,
) -> std::result::Result<DiscoveredHooks, tokio::task::JoinError> {
    // Hooks can launch commands independently of the tool registry.
    if codex_sandboxing::retrieval_fixture().is_some() {
        return Ok(DiscoveredHooks(Hooks::new(HooksConfig::default())));
    }
    // Opaque command/MCP hooks cannot enforce a worker's source-write contract.
    // Apply at construction AND refresh, including unbound/CSV subagents.
    if matches!(session_source, SessionSource::SubAgent(_)) {
        tracing::debug!(target: "codex_core::session", "subagent hooks are root-owned; no opaque worker hooks admitted");
        return Ok(DiscoveredHooks(Hooks::new(HooksConfig::default())));
    }
    let plugins_input = config.plugins_config_input();
    let plugin_outcome = plugins_manager.plugins_for_config(&plugins_input).await;
    let plugin_hook_sources = plugin_outcome.effective_plugin_hook_sources();
    let plugin_hook_load_warnings = plugin_outcome.effective_plugin_hook_warnings();
    let hooks_config = HooksConfig {
        bypass_hook_trust: config.bypass_hook_trust,
        config_layer_stack: Some(config.config_layer_stack.as_ref().clone()),
        plugin_hook_sources,
        plugin_hook_load_warnings,
        shell: Some(shell),
    };
    let access = plugins_manager.workspace_access();
    tokio::task::spawn_blocking(move || {
        DiscoveredHooks(
            Hooks::new(hooks_config).with_workspace_access(access).with_host_managed_output(),
        )
    }).await
}
