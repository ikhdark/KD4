//! Owns which hooks a session runs for a configuration.

use std::sync::Arc;

use codex_hooks::HooksConfig;

use crate::session::*;

/// Builds the hook engine for one config snapshot, including any enabled plugin hooks.
pub(in crate::session) async fn build_hooks_for_config(
    config: &Config,
    plugins_manager: &PluginsManager,
    shell: Arc<dyn codex_hooks::HookShell>,
    session_source: &SessionSource,
) -> std::result::Result<Hooks, tokio::task::JoinError> {
    // Hooks can launch commands independently of the tool registry.
    if codex_sandboxing::retrieval_fixture().is_some() {
        return Ok(Hooks::new(HooksConfig::default()));
    }
    // Opaque command/MCP hooks cannot enforce a worker's source-write contract.
    // Apply at construction AND refresh, including unbound/CSV subagents.
    if matches!(session_source, SessionSource::SubAgent(_)) {
        tracing::debug!(target: "codex_core::session", "subagent hooks are root-owned; no opaque worker hooks admitted");
        return Ok(Hooks::new(HooksConfig::default()));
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
        Hooks::new(hooks_config).with_workspace_access(access).with_host_managed_output()
    }).await
}
