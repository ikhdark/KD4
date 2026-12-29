//! Shared installation profile for the built-in runtime extensions.

use std::sync::Arc;

use codex_runtime_config::Config;
use codex_extension_api::ExtensionRegistryBuilder;

/// Installs every built-in extension supported by the core runtime.
///
/// Hosts do not maintain independent lists of built-in extensions.
pub fn install_builtin_extensions(
    builder: &mut ExtensionRegistryBuilder<Config>,
    auth_manager: Arc<codex_login::AuthManager>,
) {
    codex_web_search_extension::install(builder, Arc::clone(&auth_manager));

    codex_image_generation_extension::install(builder, auth_manager, |config: &Config| {
        Some(config.codex_home.clone())
    });
}
