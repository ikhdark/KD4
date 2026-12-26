//! Parsing plugin.json and resolving its paths.

pub(crate) mod starter_prompts;

use codex_config::HooksFile;
use codex_plugin::find_plugin_manifest_path;
use codex_plugin::manifest::PluginManifestDiscoveryWarnings;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::fs;
use std::path::Path;
use starter_prompts::RawPluginManifestDefaultPrompt;
use starter_prompts::resolve_default_prompts;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(crate) const PLUGIN_ROOT_MISSING: &str = "path does not exist or is not a directory";
pub(crate) const PLUGIN_MANIFEST_UNUSABLE: &str = "missing or invalid plugin.json";
pub(crate) const PLUGIN_MANIFEST_READ_FAILED: &str = "failed to read plugin manifest";
pub(crate) const PLUGIN_MANIFEST_PARSE_FAILED: &str = "failed to parse plugin manifest";
const OUTSIDE_PLUGIN_ROOT: &str = "path must stay within the plugin root";

pub type PluginManifest = codex_plugin::manifest::PluginManifest<AbsolutePathBuf>;
pub type PluginManifestHooks = codex_plugin::manifest::PluginManifestHooks<AbsolutePathBuf>;
pub type PluginManifestInterface = codex_plugin::manifest::PluginManifestInterface<AbsolutePathBuf>;
pub type PluginManifestMcpServers =
    codex_plugin::manifest::PluginManifestMcpServers<AbsolutePathBuf>;
pub type PluginManifestPaths = codex_plugin::manifest::PluginManifestPaths<AbsolutePathBuf>;

pub(crate) type UriPluginManifest = codex_plugin::manifest::PluginManifest<PathUri>;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPluginManifest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    // Keep manifest paths as raw strings so we can validate the required `./...` syntax before
    // resolving them under the plugin root.
    #[serde(default)]
    mcp_servers: Option<RawPluginManifestMcpServers>,
    #[serde(default)]
    apps: Option<String>,
    #[serde(default)]
    hooks: Option<RawPluginManifestHooks>,
    #[serde(default)]
    interface: Option<RawPluginManifestInterface>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPluginManifestInterface {
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    short_description: Option<String>,
    #[serde(default)]
    long_description: Option<String>,
    #[serde(default)]
    developer_name: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    #[serde(rename = "websiteURL")]
    website_url: Option<String>,
    #[serde(default)]
    #[serde(rename = "privacyPolicyURL")]
    privacy_policy_url: Option<String>,
    #[serde(default)]
    #[serde(rename = "termsOfServiceURL")]
    terms_of_service_url: Option<String>,
    #[serde(default)]
    default_prompt: Option<RawPluginManifestDefaultPrompt>,
    #[serde(default)]
    brand_color: Option<String>,
    #[serde(default)]
    composer_icon: Option<String>,
    #[serde(default)]
    logo: Option<String>,
    #[serde(default)]
    logo_dark: Option<String>,
    #[serde(default)]
    screenshots: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawPluginManifestMcpServers {
    Path(String),
    Object(std::collections::BTreeMap<String, JsonValue>),
    Invalid(JsonValue),
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawPluginManifestHooks {
    Path(String),
    Paths(Vec<String>),
    Inline(Box<HooksFile>),
    InlineList(Vec<HooksFile>),
    Invalid(JsonValue),
}

// A generous ceiling shared by plugin manifests, marketplace catalogs, and package metadata.
pub(crate) const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

/// Limit the read itself, including when the file changes while open.
pub(crate) fn read_manifest_text(path: &Path) -> std::io::Result<String> {
    use std::io::Read;
    let mut contents = Vec::new();
    fs::File::open(path)?
        .take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut contents)?;
    if contents.len() > MAX_MANIFEST_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("metadata exceeds the {MAX_MANIFEST_BYTES}-byte limit"),
        ));
    }
    String::from_utf8(contents).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Loads a plugin manifest from the local host filesystem.
pub fn load_plugin_manifest(plugin_root: &Path) -> Option<PluginManifest> {
    let manifest_path = find_plugin_manifest_path(plugin_root)?;
    load_plugin_manifest_at_path(plugin_root, &manifest_path)
}

/// Loads a manifest at a path already selected by manifest discovery.
pub(crate) fn load_plugin_manifest_at_path(
    plugin_root: &Path,
    manifest_path: &Path,
) -> Option<PluginManifest> {
    let contents = match read_manifest_text(manifest_path) {
        Ok(contents) => contents,
        Err(err) => {
            tracing::warn!(path = %manifest_path.display(), "{PLUGIN_MANIFEST_READ_FAILED}: {err}");
            return None;
        }
    };
    match parse_plugin_manifest(plugin_root, manifest_path, &contents) {
        Ok(manifest) => Some(manifest),
        Err(err) => {
            tracing::warn!(
                path = %manifest_path.display(),
                "{PLUGIN_MANIFEST_PARSE_FAILED}: {err}"
            );
            None
        }
    }
}

pub(crate) fn parse_plugin_manifest(
    plugin_root: &Path,
    manifest_path: &Path,
    contents: &str,
) -> Result<PluginManifest, serde_json::Error> {
    parse_host_plugin_manifest(plugin_root, manifest_path, |root, path| {
        parse_plugin_manifest_uri(root, path, contents)
    })
}

pub(crate) fn parse_plugin_manifest_value(
    plugin_root: &Path,
    manifest_path: &Path,
    contents: &JsonValue,
) -> Result<PluginManifest, serde_json::Error> {
    parse_host_plugin_manifest(plugin_root, manifest_path, |root, path| {
        Ok(resolve_plugin_manifest_uri(
            root,
            path,
            RawPluginManifest::deserialize(contents)?,
        ))
    })
}

fn parse_host_plugin_manifest(
    plugin_root: &Path,
    manifest_path: &Path,
    parse: impl FnOnce(&PathUri, &PathUri) -> Result<UriPluginManifest, serde_json::Error>,
) -> Result<PluginManifest, serde_json::Error> {
    let plugin_root_uri =
        PathUri::from_host_native_path(plugin_root).map_err(serde_json::Error::io)?;
    let manifest_path_uri =
        PathUri::from_host_native_path(manifest_path).map_err(serde_json::Error::io)?;
    parse(&plugin_root_uri, &manifest_path_uri)?
        .try_map_resources(|path| path.to_abs_path().map_err(serde_json::Error::io))
}

pub(crate) fn parse_plugin_manifest_uri(
    plugin_root: &PathUri,
    manifest_path: &PathUri,
    contents: &str,
) -> Result<UriPluginManifest, serde_json::Error> {
    Ok(resolve_plugin_manifest_uri(
        plugin_root,
        manifest_path,
        serde_json::from_str(contents)?,
    ))
}

fn resolve_plugin_manifest_uri(
    plugin_root: &PathUri,
    manifest_path: &PathUri,
    manifest: RawPluginManifest,
) -> UriPluginManifest {
    let RawPluginManifest {
        name: raw_name,
        version,
        description,
        keywords,
        mcp_servers,
        apps,
        hooks,
        interface,
    } = manifest;
    let name = plugin_root
        .basename()
        .filter(|_| raw_name.trim().is_empty())
        .unwrap_or(raw_name);
    let manifest_path_for_warning = manifest_path.to_string();
    let version = version.and_then(|version| {
        let version = version.trim();
        (!version.is_empty()).then(|| version.to_string())
    });
    let interface = interface.and_then(|interface| {
        let RawPluginManifestInterface {
            display_name,
            short_description,
            long_description,
            developer_name,
            category,
            capabilities,
            website_url,
            privacy_policy_url,
            terms_of_service_url,
            default_prompt,
            brand_color,
            composer_icon,
            logo,
            logo_dark,
            screenshots,
        } = interface;

        let interface = codex_plugin::manifest::PluginManifestInterface {
            display_name,
            short_description,
            long_description,
            developer_name,
            category,
            capabilities,
            website_url,
            privacy_policy_url,
            terms_of_service_url,
            default_prompt: resolve_default_prompts(
                &manifest_path_for_warning,
                default_prompt.as_ref(),
            ),
            brand_color,
            composer_icon: resolve_interface_asset_path(
                plugin_root,
                "interface.composerIcon",
                composer_icon.as_deref(),
            ),
            logo: resolve_interface_asset_path(plugin_root, "interface.logo", logo.as_deref()),
            logo_dark: resolve_interface_asset_path(
                plugin_root,
                "interface.logoDark",
                logo_dark.as_deref(),
            ),
            screenshots: screenshots
                .iter()
                .filter_map(|screenshot| {
                    resolve_interface_asset_path(
                        plugin_root,
                        "interface.screenshots",
                        Some(screenshot),
                    )
                })
                .collect(),
        };

        let has_fields = interface.display_name.is_some()
            || interface.short_description.is_some()
            || interface.long_description.is_some()
            || interface.developer_name.is_some()
            || interface.category.is_some()
            || !interface.capabilities.is_empty()
            || interface.website_url.is_some()
            || interface.privacy_policy_url.is_some()
            || interface.terms_of_service_url.is_some()
            || interface.default_prompt.is_some()
            || interface.brand_color.is_some()
            || interface.composer_icon.is_some()
            || interface.logo.is_some()
            || interface.logo_dark.is_some()
            || !interface.screenshots.is_empty();

        has_fields.then_some(interface)
    });
    let mut warnings = PluginManifestDiscoveryWarnings::default();
    codex_plugin::manifest::PluginManifest {
        name,
        version,
        description,
        keywords,
        paths: codex_plugin::manifest::PluginManifestPaths {
            mcp_servers: resolve_manifest_mcp_servers(plugin_root, mcp_servers, &mut warnings.mcp_servers),
            apps: resolve_manifest_path(plugin_root, "apps", apps.as_deref(), Some(&mut warnings.apps)),
            hooks: resolve_manifest_hooks(plugin_root, hooks, &mut warnings.hooks),
            warnings,
        },
        interface,
    }
}

fn resolve_manifest_hooks(
    plugin_root: &PathUri,
    hooks: Option<RawPluginManifestHooks>,
    warnings: &mut Vec<String>,
) -> Option<codex_plugin::manifest::PluginManifestHooks<PathUri>> {
    match hooks? {
        RawPluginManifestHooks::Path(path) => {
            resolve_manifest_path(plugin_root, "hooks", Some(&path), Some(warnings))
                .map(|path| codex_plugin::manifest::PluginManifestHooks::Paths(vec![path]))
        }
        RawPluginManifestHooks::Paths(paths) => {
            if paths.is_empty() {
                return Some(codex_plugin::manifest::PluginManifestHooks::Paths(
                    Vec::new(),
                ));
            }
            let hooks = paths
                .iter()
                .filter_map(|path| resolve_manifest_path(plugin_root, "hooks", Some(path), Some(warnings)))
                .collect::<Vec<_>>();
            (!hooks.is_empty()).then_some(codex_plugin::manifest::PluginManifestHooks::Paths(hooks))
        }
        RawPluginManifestHooks::Inline(hooks) => {
            Some(codex_plugin::manifest::PluginManifestHooks::Inline(vec![
                *hooks,
            ]))
        }
        RawPluginManifestHooks::InlineList(hooks) => (!hooks.is_empty())
            .then_some(codex_plugin::manifest::PluginManifestHooks::Inline(hooks)),
        RawPluginManifestHooks::Invalid(value) => {
            record_manifest_warning(
                Some(warnings),
                "hooks",
                format!(
                    "expected a string, string array, object, or object array; found {}",
                    json_value_type(&value)
                ),
            );
            None
        }
    }
}

fn resolve_manifest_mcp_servers(
    plugin_root: &PathUri,
    mcp_servers: Option<RawPluginManifestMcpServers>,
    warnings: &mut Vec<String>,
) -> Option<codex_plugin::manifest::PluginManifestMcpServers<PathUri>> {
    match mcp_servers? {
        RawPluginManifestMcpServers::Path(path) => {
            resolve_manifest_path(plugin_root, "mcpServers", Some(&path), Some(warnings))
                .map(codex_plugin::manifest::PluginManifestMcpServers::Path)
        }
        RawPluginManifestMcpServers::Object(servers) => match serde_json::to_string(&servers) {
            Ok(servers) => Some(codex_plugin::manifest::PluginManifestMcpServers::Object(
                servers,
            )),
            Err(err) => {
                record_manifest_warning(
                    Some(warnings),
                    "mcpServers",
                    format!("failed to serialize object: {err}"),
                );
                None
            }
        },
        RawPluginManifestMcpServers::Invalid(value) => {
            record_manifest_warning(
                Some(warnings),
                "mcpServers",
                format!("expected a string or object; found {}", json_value_type(&value)),
            );
            None
        }
    }
}

fn resolve_interface_asset_path(
    plugin_root: &PathUri,
    field: &'static str,
    path: Option<&str>,
) -> Option<PathUri> {
    resolve_manifest_path(plugin_root, field, path, None)
}

fn json_value_type(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

fn resolve_manifest_path(
    plugin_root: &PathUri,
    field: &'static str,
    path: Option<&str>,
    warnings: Option<&mut Vec<String>>,
) -> Option<PathUri> {
    let path = path?;
    if path.is_empty() {
        return None;
    }
    let Some(relative_path) = path.strip_prefix("./") else {
        record_manifest_warning(warnings, field, "path must start with `./` relative to plugin root");
        return None;
    };
    if relative_path.is_empty() {
        record_manifest_warning(warnings, field, "path must not be `./`");
        return None;
    }

    let convention = plugin_root.infer_path_convention();
    let has_parent_component = match convention {
        Some(PathConvention::Windows) => relative_path
            .split(['/', '\\'])
            .any(|component| component == ".."),
        Some(PathConvention::Posix) | None => {
            relative_path.split('/').any(|component| component == "..")
        }
    };
    if has_parent_component {
        record_manifest_warning(warnings, field, "path must not contain '..'");
        return None;
    }

    let has_windows_root = convention == Some(PathConvention::Windows)
        && (relative_path.starts_with('\\')
            || matches!(relative_path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic()));
    if relative_path.starts_with('/') || has_windows_root {
        record_manifest_warning(warnings, field, OUTSIDE_PLUGIN_ROOT);
        return None;
    }

    let resolved = match plugin_root.join(relative_path) {
        Ok(resolved) => resolved,
        Err(err) => {
            record_manifest_warning(warnings, field, format!("path must resolve under plugin root: {err}"));
            return None;
        }
    };
    if !resolved.starts_with(plugin_root) {
        record_manifest_warning(warnings, field, OUTSIDE_PLUGIN_ROOT);
        return None;
    }
    Some(resolved)
}

fn record_manifest_warning(
    warnings: Option<&mut Vec<String>>,
    field: &'static str,
    reason: impl std::fmt::Display,
) {
    const IGNORED_MANIFEST_FIELD: &str = "ignoring plugin manifest field";
    tracing::warn!("ignoring {field}: {reason}");
    if let Some(warnings) = warnings {
        warnings.push(format!("{IGNORED_MANIFEST_FIELD} {field}: {reason}"));
    }
}
