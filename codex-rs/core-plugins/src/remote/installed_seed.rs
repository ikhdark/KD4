//! Last accepted remote installed-plugin set, partitioned by account.
//!
//! `PluginsManager` publishes remote installed state only after `/installed`
//! answers, so a turn that loads plugins first would otherwise see no remote
//! installed plugins. Until this process publishes its first observation, the
//! startup account's last accepted set stands in for it. The network result
//! stays authoritative and replaces the seed as soon as it is accepted.

use super::RemoteInstalledPlugin;
use super::ensure_chatgpt_auth;
use codex_login::CodexAuth;
use serde::Deserialize;
use serde::Serialize;
use std::path::Path;
use std::path::PathBuf;
use tracing::warn;

const REMOTE_INSTALLED_PLUGINS_SEED_SCHEMA_VERSION: u8 = 2;
const REMOTE_INSTALLED_PLUGINS_SEED_DIR: &str = "cache/remote_installed_plugins";

/// The fields of a remote installed plugin that decide its effective local config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RemoteInstalledPluginSeedEntry {
    pub(crate) marketplace_name: String,
    pub(crate) name: String,
    pub(crate) id: String,
    pub(crate) enabled: bool,
}

#[derive(Serialize)]
struct RemoteInstalledPluginsSeedKey<'a> {
    chatgpt_base_url: &'a str,
    account_id: String,
    chatgpt_user_id: Option<String>,
    is_workspace_account: bool,
}

#[derive(Serialize)]
struct RemoteInstalledPluginsSeedFileRef<'a> {
    schema_version: u8,
    plugins: &'a [RemoteInstalledPluginSeedEntry],
}

#[derive(Deserialize)]
struct RemoteInstalledPluginsSeedFile {
    schema_version: u8,
    plugins: Vec<RemoteInstalledPluginSeedEntry>,
}

pub(crate) fn remote_installed_plugins_seed_entries(
    plugins: &[RemoteInstalledPlugin],
) -> Vec<RemoteInstalledPluginSeedEntry> {
    plugins
        .iter()
        .map(|plugin| RemoteInstalledPluginSeedEntry {
            marketplace_name: plugin.marketplace_name.clone(),
            name: plugin.name.clone(),
            id: plugin.id.clone(),
            enabled: plugin.enabled
                && plugin.availability == codex_app_server_protocol_types::PluginAvailability::Available,
        })
        .collect()
}

/// The seed file for the account `auth` identifies, or `None` when that auth
/// cannot read remote installed state or names no account.
pub(crate) fn remote_installed_plugins_seed_path(
    codex_home: &Path,
    chatgpt_base_url: &str,
    auth: Option<&CodexAuth>,
) -> Option<PathBuf> {
    let auth = ensure_chatgpt_auth(auth).ok()?;
    let account_id = auth.get_account_id().filter(|account_id| !account_id.is_empty())?;
    let key = RemoteInstalledPluginsSeedKey {
        chatgpt_base_url,
        account_id,
        chatgpt_user_id: auth.get_chatgpt_user_id(),
        is_workspace_account: auth.is_workspace_account(),
    };
    let key_json = serde_json::to_vec(&key).ok()?;
    // Same partition naming as the remote catalog disk cache: no account
    // identifiers are written to disk.
    let mut key_hash = 0xcbf29ce484222325_u64;
    for byte in key_json {
        key_hash ^= u64::from(byte);
        key_hash = key_hash.wrapping_mul(0x100000001b3);
    }
    Some(
        codex_home
            .join(REMOTE_INSTALLED_PLUGINS_SEED_DIR)
            .join(format!("{key_hash:016x}.json")),
    )
}

/// Reads a seed file. Missing, unreadable, malformed, or other-schema files
/// yield `None`; the caller then behaves as if no seed existed.
pub(crate) fn load_remote_installed_plugins_seed(
    path: &Path,
) -> Option<Vec<RemoteInstalledPluginSeedEntry>> {
    let bytes = match super::cache_io::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(
                seed_path = %path.display(),
                "failed to read remote installed plugins seed: {err}"
            );
            return None;
        }
    };
    let seed: RemoteInstalledPluginsSeedFile = match serde_json::from_slice(&bytes) {
        Ok(seed) => seed,
        Err(err) => {
            warn!(
                seed_path = %path.display(),
                "failed to parse remote installed plugins seed: {err}"
            );
            return None;
        }
    };
    (seed.schema_version == REMOTE_INSTALLED_PLUGINS_SEED_SCHEMA_VERSION).then_some(seed.plugins)
}

pub(crate) fn write_remote_installed_plugins_seed(
    path: &Path,
    plugins: &[RemoteInstalledPluginSeedEntry],
) -> std::io::Result<()> {
    super::cache_io::write(
        path,
        &RemoteInstalledPluginsSeedFileRef {
            schema_version: REMOTE_INSTALLED_PLUGINS_SEED_SCHEMA_VERSION,
            plugins,
        },
        /*pretty*/ false,
    )
}
