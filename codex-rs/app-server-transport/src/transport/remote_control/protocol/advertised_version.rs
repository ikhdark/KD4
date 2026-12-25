//! Owns the app-server version advertised to remote clients.

// Desktop rejects the workspace's 0.0.0 development marker for remote control.
// Remote clients also gate project discovery on 0.148.0-alpha.21. The project
// APIs are implemented here; advertising the older v3 floor hides them. Keep
// this below the paginated-history floor and do not relabel local/model traffic.
const DEVELOPMENT_COMPATIBILITY_VERSION: &str = "0.148.0-alpha.21+kd4.remote-control-v3";

pub(in crate::transport::remote_control) fn remote_control_app_server_version() -> &'static str {
    match codex_utils_build_info::CODEX_VERSION {
        "0.0.0" => DEVELOPMENT_COMPATIBILITY_VERSION,
        version => version,
    }
}

/// Keep enrollment, relay headers, and remote initialize replies on one version.
pub fn remote_control_user_agent() -> String {
    codex_login::default_client::get_codex_user_agent_with_version(
        remote_control_app_server_version(),
    )
}
