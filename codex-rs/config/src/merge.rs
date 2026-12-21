use codex_features::MULTI_AGENT_V2_CONFIG_KEY;
use toml::Value as TomlValue;

/// Merge config `overlay` into `base`, giving `overlay` precedence.
pub fn merge_toml_values(base: &mut TomlValue, overlay: &TomlValue) {
    merge_owned_config_values(base, overlay.clone());
}

/// Merge an owned complete config layer without cloning its nested values.
pub fn merge_owned_config_values(base: &mut TomlValue, overlay: TomlValue) {
    merge_owned_toml_values(base, overlay);
}

/// Structural merge for owned values, including arbitrary configuration subtrees.
///
/// Moving overlay values avoids re-copying every nested subtree.
pub fn merge_owned_toml_values(base: &mut TomlValue, overlay: TomlValue) {
    let (base_table, overlay_table) = match (base, overlay) {
        (TomlValue::Table(base_table), TomlValue::Table(overlay_table)) => {
            (base_table, overlay_table)
        }
        (base, overlay) => {
            *base = overlay;
            return;
        }
    };


    for (key, value) in overlay_table {
        if let Some(existing) = base_table.get_mut(&key) {
            merge_owned_toml_values(existing, value);
        } else {
            base_table.insert(key, value);
        }
    }
}

/// The supported structured feature path in both base and profile-v2 files.
pub fn is_multi_agent_v2_feature_path<S: AsRef<str>>(path: &[S]) -> bool {
    match path {
        [features, feature] => {
            features.as_ref() == "features" && feature.as_ref() == MULTI_AGENT_V2_CONFIG_KEY
        }
        _ => false,
    }
}

