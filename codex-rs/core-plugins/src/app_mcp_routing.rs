use codex_plugin::AppDeclaration;
use codex_protocol::auth::AuthMode;
use std::collections::HashMap;
use std::collections::HashSet;

pub fn apps_route_available(auth_mode: Option<AuthMode>) -> bool {
    auth_mode.is_some()
}

pub(crate) fn apply_app_mcp_routing_policy<M>(
    apps: &mut Vec<AppDeclaration>,
    mcp_servers: &mut HashMap<String, M>,
    auth_mode: Option<AuthMode>,
    plugin_active: bool,
) {
    if !apps_route_available(auth_mode) {
        apps.clear();
        return;
    }

    if plugin_active && !apps.is_empty() {
        let app_declaration_names = apps
            .iter()
            .map(|app| app.name.as_str())
            .collect::<HashSet<_>>();
        mcp_servers.retain(|name, _| !app_declaration_names.contains(name.as_str()));
    }
}

/// Metadata keeps declarations when auth is unknown, unlike active plugin loading.
/// Apply the active routing policy only when we know the auth mode.
pub(crate) fn projected_mcp_server_names<M>(
    apps: &mut Vec<AppDeclaration>,
    mut mcp_servers: HashMap<String, M>,
    auth_mode: Option<AuthMode>,
) -> Vec<String> {
    if auth_mode.is_some() {
        apply_app_mcp_routing_policy(apps, &mut mcp_servers, auth_mode, /*plugin_active*/ true);
    }
    let mut names = mcp_servers.into_keys().collect::<Vec<_>>();
    names.sort_unstable();
    names
}
