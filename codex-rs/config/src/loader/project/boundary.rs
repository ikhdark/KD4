//! Owns finding the project boundary from the layers that rank outside the project.

use toml::Value as TomlValue;

// Discovery needs only these top-level values; full layers are retained for the final config.
pub(in crate::loader) fn merge_project_discovery_layer(base: &mut TomlValue, layer: &TomlValue) {
    let discovery = match layer {
        TomlValue::Table(table) => TomlValue::Table(
            ["project_root_markers", "projects"]
                .into_iter()
                .filter_map(|key| table.get(key).map(|value| (key.to_owned(), value.clone())))
                .collect(),
        ),
        value => value.clone(),
    };
    crate::merge::merge_owned_toml_values(base, discovery);
}
