//! Shared installation profile for the built-in runtime extensions.

use std::sync::Arc;

use codex_runtime_config::Config;
use codex_exec_server::EnvironmentManager;
use codex_extension_api::ExtensionRegistryBuilder;

/// Host capabilities used by the common built-in extension profile.
pub struct BuiltinExtensionDependencies {
    pub auth_manager: Arc<codex_login::AuthManager>,
    pub environment_manager: Arc<EnvironmentManager>,
}

/// Installs every built-in extension supported by the core runtime.
///
/// Hosts supply capabilities and their own event sink, but do not maintain
/// independent lists of built-in extensions.
pub fn install_builtin_extensions(
    builder: &mut ExtensionRegistryBuilder<Config>,
    dependencies: BuiltinExtensionDependencies,
) {
    let BuiltinExtensionDependencies {
        auth_manager,
        environment_manager,
    } = dependencies;

    codex_mcp_extension::install_executor_plugins(builder, environment_manager);
    codex_web_search_extension::install(builder, Arc::clone(&auth_manager));

    codex_image_generation_extension::install(builder, auth_manager, |config: &Config| {
        Some(config.codex_home.clone())
    });
}
