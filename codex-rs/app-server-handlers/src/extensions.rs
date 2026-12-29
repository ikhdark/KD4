//! Owns the registry of builtin extensions that app-server threads run with.

use std::sync::Arc;

use codex_builtin_extensions::install_builtin_extensions;
use codex_core::config::Config;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::ExtensionRegistryBuilder;

pub(crate) fn thread_extensions(
    auth_manager: Arc<codex_login::AuthManager>,
) -> Arc<ExtensionRegistry<Config>> {
    let mut builder = ExtensionRegistryBuilder::<Config>::new();
    install_builtin_extensions(&mut builder, auth_manager);
    Arc::new(builder.build())
}
