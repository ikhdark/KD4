//! Last accepted remote installed-plugin set, partitioned by account.
//!
//! `PluginsManager` publishes remote installed state only after `/installed`
//! answers, so a turn that loads plugins first would otherwise see no remote
//! installed plugins. Until this process publishes its first observation, the
//! startup account's last accepted set stands in for it. The network result
//! stays authoritative and replaces the seed as soon as it is accepted.

use super::REMOTE_PLUGIN_CACHE_LABEL;
use super::RemoteInstalledPlugin;
use super::ensure_chatgpt_auth;
use crate::chatgpt_account_scope;
use codex_connectors::account_snapshot::AccountSnapshotKind;
use codex_connectors::account_snapshot::SnapshotContents;
use codex_connectors::account_snapshot::SnapshotFileName;
use codex_connectors::account_snapshot::SnapshotReadError;
use codex_login::CodexAuth;
use serde::Deserialize;
use serde::Serialize;
use std::path::Path;
use std::path::PathBuf;
use tracing::warn;

const INSTALLED_SEED_SNAPSHOT: AccountSnapshotKind = AccountSnapshotKind {
    directory: "cache/remote_installed_plugins",
    schema_version: 2,
    file_name: SnapshotFileName::Fnv64,
    label: REMOTE_PLUGIN_CACHE_LABEL,
};

/// The fields of a remote installed plugin that decide its effective local config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RemoteInstalledPluginSeedEntry {
    pub(crate) marketplace_name: String,
    pub(crate) name: String,
    pub(crate) id: String,
    pub(crate) enabled: bool,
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

impl SnapshotContents for RemoteInstalledPluginsSeedFile {
    fn schema_version(&self) -> u8 {
        self.schema_version
    }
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
    let scope = chatgpt_account_scope(chatgpt_base_url, Some(auth));
    scope.account_id.as_deref().filter(|account_id| !account_id.is_empty())?;
    Some(INSTALLED_SEED_SNAPSHOT.path(codex_home, &scope))
}

/// Reads a seed file. Missing, unreadable, malformed, or other-schema files
/// yield `None`; the caller then behaves as if no seed existed.
pub(crate) fn load_remote_installed_plugins_seed(
    path: &Path,
) -> Option<Vec<RemoteInstalledPluginSeedEntry>> {
    match INSTALLED_SEED_SNAPSHOT.read::<RemoteInstalledPluginsSeedFile>(path) {
        Ok(seed) => seed.map(|seed| seed.plugins),
        Err(SnapshotReadError::Read(err)) => {
            warn!(
                seed_path = %path.display(),
                "failed to read remote installed plugins seed: {err}"
            );
            None
        }
        Err(SnapshotReadError::Parse(err)) => {
            warn!(
                seed_path = %path.display(),
                "failed to parse remote installed plugins seed: {err}"
            );
            None
        }
    }
}

pub(crate) fn write_remote_installed_plugins_seed(
    path: &Path,
    plugins: &[RemoteInstalledPluginSeedEntry],
) -> std::io::Result<()> {
    INSTALLED_SEED_SNAPSHOT.write(
        path,
        &RemoteInstalledPluginsSeedFileRef {
            schema_version: INSTALLED_SEED_SNAPSHOT.schema_version,
            plugins,
        },
    )
}
