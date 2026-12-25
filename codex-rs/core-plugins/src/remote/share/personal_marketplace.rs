//! Owns listing a checked-out plugin in the user's personal marketplace file.

use std::io;
use std::path::Component;
use std::path::Path;

use codex_app_server_protocol_types::PluginAuthPolicy;
use codex_app_server_protocol_types::PluginInstallPolicy;
use codex_file_system::write_atomically;
use codex_plugin::validate_plugin_segment;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Value as JsonValue;
use serde_json::json;

use crate::remote::RemotePluginCatalogError;

const PERSONAL_MARKETPLACE_NAME: &str = "codex-curated";

const PERSONAL_MARKETPLACE_DISPLAY_NAME: &str = "Personal";

const PERSONAL_MARKETPLACE_RELATIVE_PATH: &str = ".agents/plugins/marketplace.json";

pub(super) fn ensure_path_can_be_listed_in_personal_marketplace(
    home: &AbsolutePathBuf,
    path: &AbsolutePathBuf,
) -> Result<(), RemotePluginCatalogError> {
    personal_marketplace_relative_plugin_path(home, path).map(|_| ())
}

pub(super) struct PersonalMarketplaceUpdate {
    pub(super) name: String,
    pub(super) path: AbsolutePathBuf,
}

pub(super) fn update_personal_marketplace(
    home: &AbsolutePathBuf,
    plugin_name: &str,
    local_plugin_path: &AbsolutePathBuf,
    install_policy: PluginInstallPolicy,
    auth_policy: PluginAuthPolicy,
    category: Option<String>,
) -> Result<PersonalMarketplaceUpdate, RemotePluginCatalogError> {
    let marketplace_path = home.join(PERSONAL_MARKETPLACE_RELATIVE_PATH);
    let relative_plugin_path = personal_marketplace_relative_plugin_path(home, local_plugin_path)?;
    let _guard = codex_file_system::acquire_atomic_write_lock(marketplace_path.as_path()).map_err(
        |err| {
            invalid_marketplace_file(
                marketplace_path.as_path(),
                &format!("failed to lock personal marketplace: {err}"),
            )
        },
    )?;
    let mut marketplace = read_or_create_personal_marketplace(marketplace_path.as_path())?;
    let original_marketplace = marketplace.clone();
    let PersonalMarketplaceEntry {
        marketplace_name,
        plugins,
        existing_index,
    } = prepare_personal_marketplace_entry(
        &mut marketplace,
        marketplace_path.as_path(),
        plugin_name,
        &relative_plugin_path,
    )?;

    let new_entry = personal_marketplace_plugin_entry(
        plugin_name,
        &relative_plugin_path,
        install_policy,
        auth_policy,
        category,
    );

    if let Some(index) = existing_index {
        let existing_entry = &mut plugins[index];
        // Checkout owns these fields; preserve local extensions, including nested ones.
        existing_entry["name"] = new_entry["name"].clone();
        for (object, fields) in [
            ("source", &["source", "path"][..]),
            ("policy", &["installation", "authentication"][..]),
        ] {
            if !existing_entry[object].is_object() {
                existing_entry[object] = json!({});
            }
            for field in fields {
                existing_entry[object][*field] = new_entry[object][*field].clone();
            }
        }
        if let Some(category) = new_entry.get("category") {
            existing_entry["category"] = category.clone();
        } else if let Some(existing_entry) = existing_entry.as_object_mut() {
            existing_entry.remove("category");
        }
    } else {
        plugins.push(new_entry);
    }

    if marketplace == original_marketplace && marketplace_path.as_path().is_file() {
        return Ok(PersonalMarketplaceUpdate {
            name: marketplace_name,
            path: marketplace_path,
        });
    }
    let contents = serde_json::to_string_pretty(&marketplace)
        .map_err(|err| RemotePluginCatalogError::UnexpectedResponse(err.to_string()))?;
    write_atomically(marketplace_path.as_path(), &format!("{contents}\n")).map_err(|err| {
        RemotePluginCatalogError::UnexpectedResponse(format!(
            "failed to update personal plugin marketplace: {err}"
        ))
    })?;

    Ok(PersonalMarketplaceUpdate {
        name: marketplace_name,
        path: marketplace_path,
    })
}

pub(super) fn preflight_personal_marketplace(
    home: &AbsolutePathBuf,
    plugin_name: &str,
    local_plugin_path: &AbsolutePathBuf,
) -> Result<(), RemotePluginCatalogError> {
    let marketplace_path = home.join(PERSONAL_MARKETPLACE_RELATIVE_PATH);
    let relative_plugin_path = personal_marketplace_relative_plugin_path(home, local_plugin_path)?;
    let mut marketplace = read_or_create_personal_marketplace(marketplace_path.as_path())?;
    prepare_personal_marketplace_entry(
        &mut marketplace,
        marketplace_path.as_path(),
        plugin_name,
        &relative_plugin_path,
    )?;
    Ok(())
}

struct PersonalMarketplaceEntry<'a> {
    marketplace_name: String,
    plugins: &'a mut Vec<JsonValue>,
    existing_index: Option<usize>,
}

// Preflight and locked publication validate the same shape and source identity.
fn prepare_personal_marketplace_entry<'a>(
    marketplace: &'a mut JsonValue,
    marketplace_path: &Path,
    plugin_name: &str,
    relative_plugin_path: &str,
) -> Result<PersonalMarketplaceEntry<'a>, RemotePluginCatalogError> {
    let Some(marketplace_object) = marketplace.as_object_mut() else {
        return Err(invalid_marketplace_file(
            marketplace_path,
            "personal marketplace file must contain a JSON object",
        ));
    };
    let marketplace_name = marketplace_object
        .entry("name")
        .or_insert_with(|| json!(PERSONAL_MARKETPLACE_NAME))
        .as_str()
        .ok_or_else(|| {
            invalid_marketplace_file(
                marketplace_path,
                "marketplace name must be a string",
            )
        })?
        .to_string();
    validate_plugin_segment(&marketplace_name, "marketplace name").map_err(|reason| {
        invalid_marketplace_file(
            marketplace_path,
            &format!("marketplace name is invalid: {reason}"),
        )
    })?;

    let plugins = marketplace_object
        .entry("plugins")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| {
            invalid_marketplace_file(
                marketplace_path,
                "marketplace plugins must be an array",
            )
        })?;

    let existing_index = plugins
        .iter()
        .position(|entry| entry.get("name").and_then(JsonValue::as_str) == Some(plugin_name));
    if let Some(index) = existing_index {
        let existing_entry = &plugins[index];
        let existing_source = existing_entry.get("source");
        let is_same_local_source = existing_source.is_some_and(|source| {
            source.as_str() == Some(relative_plugin_path)
                || (source.get("source").and_then(JsonValue::as_str) == Some("local")
                    && source.get("path").and_then(JsonValue::as_str) == Some(relative_plugin_path))
        });
        if !is_same_local_source {
            return Err(invalid_marketplace_file(
                marketplace_path,
                &format!(
                    "marketplace already contains plugin `{plugin_name}` with a different source"
                ),
            ));
        }
    }
    Ok(PersonalMarketplaceEntry {
        marketplace_name,
        plugins,
        existing_index,
    })
}

fn read_or_create_personal_marketplace(
    marketplace_path: &Path,
) -> Result<JsonValue, RemotePluginCatalogError> {
    match std::fs::read_to_string(marketplace_path) {
        Ok(contents) => serde_json::from_str(&contents).map_err(|err| {
            invalid_marketplace_file(
                marketplace_path,
                &format!("failed to parse personal marketplace file: {err}"),
            )
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(json!({
            "name": PERSONAL_MARKETPLACE_NAME,
            "interface": {
                "displayName": PERSONAL_MARKETPLACE_DISPLAY_NAME,
            },
            "plugins": [],
        })),
        Err(err) => Err(RemotePluginCatalogError::UnexpectedResponse(format!(
            "failed to read personal plugin marketplace: {err}"
        ))),
    }
}

fn personal_marketplace_plugin_entry(
    plugin_name: &str,
    relative_plugin_path: &str,
    install_policy: PluginInstallPolicy,
    auth_policy: PluginAuthPolicy,
    category: Option<String>,
) -> JsonValue {
    let mut entry = json!({
        "name": plugin_name,
        "source": {
            "source": "local",
            "path": relative_plugin_path,
        },
        "policy": {
            "installation": plugin_install_policy_value(install_policy),
            "authentication": plugin_auth_policy_value(auth_policy),
        },
    });
    if let Some(category) = category
        && !category.trim().is_empty()
        && let Some(object) = entry.as_object_mut()
    {
        object.insert("category".to_string(), json!(category));
    }
    entry
}

fn plugin_install_policy_value(policy: PluginInstallPolicy) -> &'static str {
    match policy {
        PluginInstallPolicy::NotAvailable => "NOT_AVAILABLE",
        PluginInstallPolicy::Available => "AVAILABLE",
        PluginInstallPolicy::InstalledByDefault => "INSTALLED_BY_DEFAULT",
    }
}

fn plugin_auth_policy_value(policy: PluginAuthPolicy) -> &'static str {
    match policy {
        PluginAuthPolicy::OnInstall => "ON_INSTALL",
        PluginAuthPolicy::OnUse => "ON_USE",
    }
}

fn personal_marketplace_relative_plugin_path(
    home: &AbsolutePathBuf,
    local_plugin_path: &AbsolutePathBuf,
) -> Result<String, RemotePluginCatalogError> {
    let relative = local_plugin_path
        .as_path()
        .strip_prefix(home.as_path())
        .map_err(|_| RemotePluginCatalogError::InvalidPluginPath {
            path: local_plugin_path.to_path_buf(),
            reason: "local plugin path must be inside the home directory to be listed in the personal marketplace".to_string(),
        })?;
    let mut segments = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(segment) => {
                let segment = segment.to_str().ok_or_else(|| {
                    RemotePluginCatalogError::InvalidPluginPath {
                        path: local_plugin_path.to_path_buf(),
                        reason: "local plugin path contains non-UTF-8 segments".to_string(),
                    }
                })?;
                segments.push(segment.to_string());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RemotePluginCatalogError::InvalidPluginPath {
                    path: local_plugin_path.to_path_buf(),
                    reason:
                        "local plugin path cannot be represented as a personal marketplace path"
                            .to_string(),
                });
            }
        }
    }
    if segments.is_empty() {
        return Err(RemotePluginCatalogError::InvalidPluginPath {
            path: local_plugin_path.to_path_buf(),
            reason: "local plugin path must not be the home directory".to_string(),
        });
    }
    Ok(format!("./{}", segments.join("/")))
}

fn invalid_marketplace_file(path: &Path, message: &str) -> RemotePluginCatalogError {
    RemotePluginCatalogError::InvalidPluginPath {
        path: path.to_path_buf(),
        reason: message.to_string(),
    }
}
