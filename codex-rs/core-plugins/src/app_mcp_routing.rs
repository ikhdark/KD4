use codex_protocol::auth::AuthMode;
use std::collections::HashMap;

pub fn apps_route_available(auth_mode: Option<AuthMode>) -> bool {
    auth_mode.is_some()
}

/// App declarations are metadata, not callable replacements for stdio servers.
pub(crate) fn projected_mcp_server_names<M>(mcp_servers: &HashMap<String, M>) -> Vec<String> {
    let mut names = mcp_servers.keys().cloned().collect::<Vec<_>>();
    names.sort_unstable();
    names
}
