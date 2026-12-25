//! Owns reading the manifest of a plugin that is about to be installed.

use std::path::Path;

use codex_plugin::find_plugin_manifest_path;
use serde::Deserialize;
use serde_json::Value as JsonValue;

use crate::manifest::PluginManifest;
use crate::manifest::parse_plugin_manifest;
use super::PluginStoreError;
use super::plugin_version::DEFAULT_PLUGIN_VERSION;
use super::plugin_version::validate_plugin_version_segment;

const MANIFEST_MISSING: &str = "missing plugin.json";
const MANIFEST_UNREADABLE: &str = "failed to read plugin.json";

#[derive(Clone, Copy)]
pub(super) enum InstallManifest<'a> {
    OnDisk,
    Fallback(&'a str),
}

pub fn plugin_version_for_source(source_path: &Path) -> Result<String, PluginStoreError> {
    plugin_version_for_install_manifest(source_path, InstallManifest::OnDisk)
}

pub(crate) fn plugin_version_for_source_with_fallback_manifest(
    source_path: &Path,
    manifest_contents: &str,
) -> Result<String, PluginStoreError> {
    let manifest =
        resolve_install_manifest(source_path, InstallManifest::Fallback(manifest_contents));
    plugin_version_for_install_manifest(source_path, manifest)
}

pub(super) fn resolve_install_manifest<'a>(
    source_path: &Path,
    manifest: InstallManifest<'a>,
) -> InstallManifest<'a> {
    // A real plugin manifest always wins. The fallback only fills the gap for marketplace
    // sources that cannot be changed in place because they may be user-owned directories.
    match manifest {
        InstallManifest::Fallback(_) if find_plugin_manifest_path(source_path).is_some() => {
            InstallManifest::OnDisk
        }
        manifest => manifest,
    }
}

pub(super) fn plugin_version_for_install_manifest(
    source_path: &Path,
    manifest: InstallManifest<'_>,
) -> Result<String, PluginStoreError> {
    let plugin_version = plugin_manifest_version_for_source(source_path, manifest)?
        .unwrap_or_else(|| DEFAULT_PLUGIN_VERSION.to_string());
    validate_plugin_version_segment(&plugin_version).map_err(PluginStoreError::Invalid)?;
    Ok(plugin_version)
}

pub(super) fn plugin_manifest_for_source_at(
    source_path: &Path,
    canonical_source: &Path,
    manifest: InstallManifest<'_>,
) -> Result<PluginManifest, PluginStoreError> {
    let (path, contents) = match manifest {
        InstallManifest::OnDisk => {
            let path = find_plugin_manifest_path(canonical_source)
                .ok_or_else(|| PluginStoreError::Invalid(MANIFEST_MISSING.to_string()))?;
            let contents = crate::manifest::read_manifest_text(&path)
                .map_err(|err| PluginStoreError::io(MANIFEST_UNREADABLE, err))?;
            (path, contents)
        }
        InstallManifest::Fallback(contents) => {
            if contents.len() > crate::manifest::MAX_MANIFEST_BYTES {
                return Err(PluginStoreError::Invalid("fallback plugin manifest exceeds size limit".to_string()));
            }
            (canonical_source.join(".codex-plugin/plugin.json"), contents.to_string())
        }
    };
    parse_plugin_manifest(source_path, &path, &contents)
        .map_err(manifest_unparsable)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPluginManifestVersion {
    #[serde(default)]
    version: Option<JsonValue>,
}

fn plugin_manifest_version_for_source(
    source_path: &Path,
    manifest: InstallManifest<'_>,
) -> Result<Option<String>, PluginStoreError> {
    let contents = match manifest {
        InstallManifest::OnDisk => {
            let manifest_path = find_plugin_manifest_path(source_path)
                .ok_or_else(|| PluginStoreError::Invalid(MANIFEST_MISSING.to_string()))?;
            crate::manifest::read_manifest_text(&manifest_path)
                .map_err(|err| PluginStoreError::io(MANIFEST_UNREADABLE, err))?
        }
        InstallManifest::Fallback(contents) => contents.to_string(),
    };
    plugin_manifest_version_from_text(&contents)
}

pub(super) fn plugin_manifest_version_from_text(contents: &str) -> Result<Option<String>, PluginStoreError> {
    let manifest: RawPluginManifestVersion = serde_json::from_str(contents)
        .map_err(manifest_unparsable)?;
    let Some(version) = manifest.version else {
        return Ok(None);
    };
    let Some(version) = version.as_str() else {
        return Err(PluginStoreError::Invalid(
            "invalid plugin version in plugin.json: expected string".to_string(),
        ));
    };
    let version = version.trim();
    if version.is_empty() {
        return Err(PluginStoreError::Invalid(
            "invalid plugin version in plugin.json: must not be blank".to_string(),
        ));
    }
    Ok(Some(version.to_string()))
}

fn manifest_unparsable(err: serde_json::Error) -> PluginStoreError {
    PluginStoreError::Invalid(format!("failed to parse plugin.json: {err}"))
}
