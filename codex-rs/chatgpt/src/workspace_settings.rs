use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::Duration;

use codex_backend_client::backend_request_url;
use codex_backend_client::get_json_with_recovery;
use codex_core::config::Config;
use codex_http_client::ClientRouteClass;
use codex_login::CodexAuth;
use codex_login::default_client::create_client_pool;
use serde::Deserialize;

mod cache;

pub use cache::WorkspaceSettingsCache;

const WORKSPACE_SETTINGS_TIMEOUT: Duration = Duration::from_secs(10);
const CODEX_PLUGINS_BETA_SETTING: &str = "enable_plugins";

#[derive(Debug, Deserialize)]
struct WorkspaceSettingsResponse {
    #[serde(default)]
    beta_settings: HashMap<String, bool>,
}

pub async fn codex_plugins_enabled_for_workspace(
    config: &Config,
    auth: Option<&CodexAuth>,
    cache: Option<&WorkspaceSettingsCache>,
) -> anyhow::Result<bool> {
    let Some(auth) = auth else {
        return Ok(true);
    };
    if !auth.is_workspace_account() {
        return Ok(true);
    }

    let Some(account_id) = auth.get_account_id().filter(|id| !id.is_empty()) else {
        return Ok(true);
    };
    anyhow::ensure!(!matches!(account_id.as_str(), "." | ".."), "invalid workspace account ID");

    let Some(cache) = cache else {
        return fetch_codex_plugins_enabled(config, auth, &account_id).await;
    };
    cache.codex_plugins_enabled(config, auth, &account_id).await
}

async fn fetch_codex_plugins_enabled(
    config: &Config,
    auth: &CodexAuth,
    account_id: &str,
) -> anyhow::Result<bool> {
    let encoded_account_id = encode_path_segment(account_id);
    let http_clients = create_client_pool(config.http_client_factory(), ClientRouteClass::Api);
    let url = backend_request_url(
        &config.chatgpt_base_url,
        &format!("/accounts/{encoded_account_id}/settings"),
    )?;
    let settings: WorkspaceSettingsResponse = get_json_with_recovery(
        &url,
        auth,
        None,
        &http_clients,
        WORKSPACE_SETTINGS_TIMEOUT,
    )
    .await?;

    Ok(settings
        .beta_settings
        .get(CODEX_PLUGINS_BETA_SETTING)
        .copied()
        .unwrap_or(true))
}

/// Reads the workspace setting while preserving the product's fail-open behavior.
pub async fn codex_plugins_enabled_for_workspace_or_default(
    config: &Config,
    auth: Option<&CodexAuth>,
    cache: Option<&WorkspaceSettingsCache>,
) -> bool {
    workspace_setting_or_default(codex_plugins_enabled_for_workspace(config, auth, cache).await)
}

fn workspace_setting_or_default(result: anyhow::Result<bool>) -> bool {
    match result {
        Ok(enabled) => enabled,
        Err(err) => {
            tracing::warn!(
                "failed to fetch workspace Codex plugins setting; allowing Codex plugins: {err:#}"
            );
            true
        }
    }
}

pub(crate) fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

