//! Owns the plugin manifest built from catalog metadata when the plugin has none.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use serde_json::Map as JsonMap;
use serde_json::Value as JsonValue;

use crate::manifest::parse_plugin_manifest_value;

#[derive(Debug, Clone)]
pub struct MarketplacePluginManifestFallback(Arc<MarketplacePluginManifestFallbackData>);

#[derive(Debug)]
struct MarketplacePluginManifestFallbackData {
    manifest: JsonValue,
    contents: OnceLock<String>,
    has_metadata: bool,
}

impl PartialEq for MarketplacePluginManifestFallback {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
            || (self.0.has_metadata == other.0.has_metadata && self.contents() == other.contents())
    }
}

impl Eq for MarketplacePluginManifestFallback {}

impl MarketplacePluginManifestFallback {
    pub fn contents(&self) -> &str {
        self.0.contents.get_or_init(|| {
            serde_json::to_string_pretty(&self.0.manifest).unwrap_or_else(|_| {
                let name = self
                    .0
                    .manifest
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default();
                format!(r#"{{"name":"{name}"}}"#)
            })
        })
    }

    pub(super) fn has_metadata(&self) -> bool {
        self.0.has_metadata
    }

    pub(crate) fn contents_if_has_metadata(&self) -> Option<&str> {
        self.has_metadata().then(|| self.contents())
    }

    pub(crate) fn parse_for_plugin_root(
        &self,
        plugin_root: &Path,
    ) -> Option<crate::manifest::PluginManifest> {
        parse_plugin_manifest_value(
            plugin_root,
            &fallback_plugin_manifest_path(plugin_root),
            &self.0.manifest,
        )
        .ok()
    }

    pub(super) fn parse_for_listing(&self) -> Option<crate::manifest::PluginManifest> {
        // Materialized sources have no plugin root before install. Interpret the parsed catalog
        // metadata against a host-native synthetic root, then omit path-bearing fields.
        let plugin_root = Path::new(if cfg!(windows) { r"C:\" } else { "/" });
        let mut manifest = self.parse_for_plugin_root(plugin_root)?;
        manifest.paths = crate::manifest::PluginManifestPaths {
            mcp_servers: None,
            apps: None,
            hooks: None,
            warnings: manifest.paths.warnings,
        };
        if let Some(interface) = manifest.interface.as_mut() {
            interface.composer_icon = None;
            interface.logo = None;
            interface.logo_dark = None;
            interface.screenshots.clear();
        }
        Some(manifest)
    }
}

fn fallback_plugin_manifest_path(plugin_root: &Path) -> PathBuf {
    plugin_root.join(".codex-plugin/plugin.json")
}

pub(super) fn marketplace_plugin_manifest_fallback(
    name: &str,
    category: Option<&str>,
    mut manifest: JsonMap<String, JsonValue>,
) -> MarketplacePluginManifestFallback {
    let has_metadata = !manifest.is_empty() || category.is_some();
    let interface = plugin_manifest_interface(&manifest, category);
    manifest.insert("name".to_string(), JsonValue::String(name.to_string()));
    if let Some(category) = category {
        manifest.insert(
            "category".to_string(),
            JsonValue::String(category.to_string()),
        );
    }
    if let Some(interface) = interface {
        manifest.insert("interface".to_string(), interface);
    }

    MarketplacePluginManifestFallback(Arc::new(MarketplacePluginManifestFallbackData {
        manifest: JsonValue::Object(manifest),
        contents: OnceLock::new(),
        has_metadata,
    }))
}

fn plugin_manifest_interface(
    fields: &JsonMap<String, JsonValue>,
    category: Option<&str>,
) -> Option<JsonValue> {
    let mut interface = fields
        .get("interface")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();

    if !interface.contains_key("displayName")
        && let Some(display_name) = fields.get("displayName").and_then(JsonValue::as_str)
    {
        interface.insert(
            "displayName".to_string(),
            JsonValue::String(display_name.to_string()),
        );
    }
    if !interface.contains_key("developerName")
        && let Some(author_name) = fields
            .get("author")
            .and_then(|author| author.get("name"))
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        interface.insert(
            "developerName".to_string(),
            JsonValue::String(author_name.to_string()),
        );
    }
    if !interface.contains_key("websiteURL")
        && let Some(homepage) = fields.get("homepage").and_then(JsonValue::as_str)
    {
        interface.insert(
            "websiteURL".to_string(),
            JsonValue::String(homepage.to_string()),
        );
    }
    if let Some(category) = category.map(str::trim).filter(|value| !value.is_empty()) {
        interface.insert(
            "category".to_string(),
            JsonValue::String(category.to_string()),
        );
    }

    (!interface.is_empty()).then_some(JsonValue::Object(interface))
}
