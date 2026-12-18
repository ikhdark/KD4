use crate::config_toml::ConfigToml;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use std::io;
use std::path::Path;
use toml::Value as TomlValue;

/// Takes a `toml::Value` parsed from a config.toml file and walks through it,
/// resolving any `AbsolutePathBuf` fields against `base_dir`, returning a new
/// `toml::Value` with the same shape but with paths resolved.
///
/// This ensures that multiple config layers can be merged together correctly
/// even if they were loaded from different directories.
#[doc(hidden)]
pub fn resolve_relative_paths_in_config_toml(
    value_from_config_toml: TomlValue,
    base_dir: &Path,
) -> io::Result<TomlValue> {
    // Use the serialize/deserialize round-trip to convert the
    // `toml::Value` into a `ConfigToml` with `AbsolutePath
    let _guard = AbsolutePathBufGuard::new(base_dir);
    let Ok(resolved) = value_from_config_toml.clone().try_into::<ConfigToml>() else {
        // Lower-layer errors can be overridden later. Resolve independent
        // fields now so their surviving paths retain this layer's base directory.
        let mut partial = value_from_config_toml;
        if let Some(table) = partial.as_table_mut() {
            for (key, value) in table {
                let field =
                    TomlValue::Table(toml::map::Map::from_iter([(key.clone(), value.clone())]));
                if let Ok(resolved) = field.try_into::<ConfigToml>() {
                    let resolved = TomlValue::try_from(resolved).map_err(io::Error::other)?;
                    if let Some(resolved) = resolved.get(key) {
                        *value = copy_shape_from_original(value, resolved);
                    }
                }
            }
        }
        resolve_nested_path_fields(&mut partial)?;
        return Ok(partial);
    };
    drop(_guard);

    let resolved_value = TomlValue::try_from(resolved).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Failed to serialize resolved config: {e}"),
        )
    })?;

    Ok(copy_shape_from_original(
        &value_from_config_toml,
        &resolved_value,
    ))
}

// Recover schema-declared nested paths even when a sibling prevents the typed
// round trip. Keep invalid path values intact for the later validation boundary.
fn resolve_nested_path_fields(value: &mut TomlValue) -> io::Result<()> {
    fn path(value: &mut TomlValue) -> io::Result<()> {
        if let Ok(resolved) = value.clone().try_into::<AbsolutePathBuf>() {
            *value = TomlValue::try_from(resolved).map_err(io::Error::other)?;
        }
        Ok(())
    }
    if let Some(lock) = value
        .get_mut("debug")
        .and_then(|debug| debug.get_mut("config_lockfile"))
    {
        for key in ["export_dir", "load_path"] {
            if let Some(value) = lock.get_mut(key) {
                path(value)?;
            }
        }
    }
    if let Some(agents) = value.get_mut("agents").and_then(TomlValue::as_table_mut) {
        for (_, role) in agents.iter_mut() {
            if let Some(value) = role.get_mut("config_file") {
                path(value)?;
            }
        }
    }
    if let Some(profiles) = value.get_mut("profiles").and_then(TomlValue::as_table_mut) {
        for (_, profile) in profiles.iter_mut() {
            if let Some(value) = profile.get_mut("model_instructions_file") {
                path(value)?;
            }
        }
    }
    Ok(())
}

/// Ensure that every field in `original` is present in the returned
/// `toml::Value`, taking the value from `resolved` where possible. This ensures
/// the fields that we "removed" during the serialize/deserialize round-trip in
/// `resolve_config_paths` are preserved, out of an abundance of caution.
fn copy_shape_from_original(original: &TomlValue, resolved: &TomlValue) -> TomlValue {
    match (original, resolved) {
        (TomlValue::Table(original_table), TomlValue::Table(resolved_table)) => {
            let mut table = toml::map::Map::new();
            for (key, original_value) in original_table {
                let resolved_value = resolved_table.get(key).unwrap_or(original_value);
                table.insert(
                    key.clone(),
                    copy_shape_from_original(original_value, resolved_value),
                );
            }
            TomlValue::Table(table)
        }
        (TomlValue::Array(original_array), TomlValue::Array(resolved_array)) => {
            let mut items = Vec::new();
            for (index, original_value) in original_array.iter().enumerate() {
                let resolved_value = resolved_array.get(index).unwrap_or(original_value);
                items.push(copy_shape_from_original(original_value, resolved_value));
            }
            TomlValue::Array(items)
        }
        (_, resolved_value) => resolved_value.clone(),
    }
}
