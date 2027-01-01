//! Owns rejecting -c overrides that name a field this build does not know.

use std::io;
use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBufGuard;
use toml::Value as TomlValue;

use crate::ConfigLayerSource;
use crate::state::ConfigLayerStack;
use crate::strict_config::ignored_config_toml_value_field;
use crate::strict_config::unknown_feature_toml_value_field;
use crate::unknown_settings::unknown_top_level_setting;

pub(crate) fn cli_overrides_need_merged_validation(
    cli_overrides_layer: &TomlValue,
    base_dir: &Path,
) -> io::Result<bool> {
    if let Some(name) = unknown_top_level_setting(cli_overrides_layer) {
        return Err(unknown_cli_override_field(name));
    }
    let _guard = AbsolutePathBufGuard::new(base_dir);
    let ignored = ignored_config_toml_value_field(cli_overrides_layer.clone(), |_| true);
    let needs_merged_validation = ignored.is_err();
    if let Some(path) = ignored
        .ok()
        .flatten()
        .or_else(|| unknown_feature_toml_value_field(cli_overrides_layer))
    {
        return Err(unknown_cli_override_field(&path));
    }

    // A higher-priority layer may repair a known bad value. In that case,
    // retry unknown-field detection on the merged config, not the broken input.
    Ok(needs_merged_validation)
}

pub(crate) fn validate_surviving_cli_overrides(stack: &ConfigLayerStack) -> io::Result<()> {
    let layers = stack.layers_high_to_low();
    let Some(cli_index) = layers
        .iter()
        .rposition(|layer| matches!(layer.name, ConfigLayerSource::SessionFlags))
    else {
        return Ok(());
    };
    let cli = &layers[cli_index].config;
    let survives_cli = |path: &[String]| {
        let cli_value = path.iter().try_fold(cli, |value, segment| match value {
            TomlValue::Array(items) => segment.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => value.get(segment.as_str()),
        });
        cli_value.is_some_and(|cli_value| {
            !layers[..cli_index]
                .iter()
                .any(|layer| overlay_replaces_cli_path(&layer.config, path, cli_value))
        })
    };
    if let Ok(Some(path)) = ignored_config_toml_value_field(stack.effective_config(), survives_cli) {
        return Err(unknown_cli_override_field(&path));
    }
    // Keep the existing typed diagnostic if the merged value still fails.
    Ok(())
}

fn overlay_replaces_cli_path(
    mut overlay: &TomlValue,
    path: &[String],
    cli_value: &TomlValue,
) -> bool {
    for segment in path {
        if let Some(table) = overlay.as_table() {
            let Some(next) = table.get(segment) else {
                return false;
            };
            overlay = next;
        } else {
            // Non-table overlays replace their entire subtree.
            return true;
        }
    }
    // Two tables at the target key merge rather than replacing the CLI field.
    !(overlay.is_table() && cli_value.is_table())
}

fn unknown_cli_override_field(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("unknown configuration field `{path}` in -c/--config override"),
    )
}
