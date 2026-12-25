//! Owns finding the project boundary from the layers that rank outside the project.

use toml::Value as TomlValue;
use codex_file_system::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use crate::CONFIG_TOML_FILE;
use crate::diagnostics::ConfigPathSegment;
use crate::diagnostics::config_error_for_layered_path;
use crate::diagnostics::deserialize_layered_config;
use crate::diagnostics::io_error_from_config_error;
use crate::loader::project::load_project_layers;
use crate::loader::project::project_trust_context;
use crate::project_root_markers::default_project_root_markers;
use crate::project_root_markers::project_root_markers_from_config;
use crate::state::ConfigLayerEntry;
use crate::state::ProjectDiscoveryContext;
use std::io;
use std::path::Path;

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

#[allow(clippy::too_many_arguments)]
pub(in crate::loader) async fn discover_project_layers(
    fs: &dyn ExecutorFileSystem,
    codex_home: &Path,
    cwd: Option<AbsolutePathBuf>,
    strict_config: bool,
    layers: &mut Vec<ConfigLayerEntry>,
    active_user_file: AbsolutePathBuf,
    cli_layer: &Option<ConfigLayerEntry>,
    managed_layer: &Option<ConfigLayerEntry>,
) -> Result<(Option<Vec<String>>, Option<ProjectDiscoveryContext>), io::Error> {
    let mut startup_warnings = None;
    let mut project_discovery = None;
    if let Some(cwd) = cwd {
        let mut merged_so_far = TomlValue::Table(toml::map::Map::new());
        let discovery_layers = || layers.iter().chain(cli_layer.iter()).chain(managed_layer.iter());
        for layer in discovery_layers().filter(|layer| !layer.is_disabled()) {
            merge_project_discovery_layer(&mut merged_so_far, &layer.config);
        }

        let project_root_markers = project_root_markers_from_config(&merged_so_far)
            .map_err(|err| {
                let mut path = vec![ConfigPathSegment::Key("project_root_markers")];
                if let Some(entries) = merged_so_far
                    .get("project_root_markers")
                    .and_then(TomlValue::as_array)
                    && let Some(index) = entries.iter().position(|entry| !entry.is_str())
                {
                    path.push(ConfigPathSegment::Index(index));
                }
                match config_error_for_layered_path(
                    discovery_layers().rev(),
                    None,
                    &path,
                    crate::project_root_markers::INVALID_PROJECT_ROOT_MARKERS,
                    CONFIG_TOML_FILE,
                ) {
                    Some(diagnostic) => io_error_from_config_error(
                        io::ErrorKind::InvalidData,
                        diagnostic,
                        /*source*/ None,
                    ),
                    None => err,
                }
            })?
            .unwrap_or_else(default_project_root_markers);
        let projects = {
            let _guard = AbsolutePathBufGuard::new(codex_home);
            merged_so_far
                .get("projects")
                .cloned()
                .map(|value| {
                    deserialize_layered_config(
                        value,
                        || discovery_layers().rev(),
                        Some("projects"),
                        None,
                    )
                })
                .transpose()?
                .unwrap_or_default()
        };
        let project_trust_context = project_trust_context(
            fs,
            projects,
            &cwd,
            &project_root_markers,
            &active_user_file,
        )
        .await?;
        let project_layers = load_project_layers(
            fs,
            &cwd,
            &project_trust_context.project_root,
            &project_trust_context,
            codex_home,
            strict_config,
        )
        .await?;
        let active_project_lookup_keys =
            project_trust_context.active_project_lookup_keys_for_cwd(&cwd);
        project_discovery = Some(
            ProjectDiscoveryContext::new(
                cwd.clone(),
                project_trust_context.project_root.clone(),
                project_root_markers,
                project_trust_context.checkout_root.clone(),
                project_trust_context.repo_root.clone(),
                fs,
            )
            .with_active_project_lookup_keys(active_project_lookup_keys)
            .with_project_root_marker(project_trust_context.has_project_root_marker),
        );
        layers.extend(project_layers.layers);
        startup_warnings = Some(project_layers.startup_warnings);
    }
    Ok((startup_warnings, project_discovery))
}
