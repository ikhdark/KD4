//! Loading the .codex layers between the project root and cwd in precedence order.

mod boundary;
mod denied_keys;
mod discovery;
mod trust;
mod worktree_hooks;

use self::discovery::discovery_metadata;
use super::layer_io::validate_config_toml_strictly;
use super::resolve_relative_paths_in_config_toml;
use crate::CONFIG_TOML_FILE;
use crate::ConfigLayerSource;
use crate::state::ConfigLayerEntry;
use codex_file_system::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use std::io;
use std::path::Path;
use toml::Value as TomlValue;
pub use trust::project_trust_key;
pub(super) use boundary::merge_project_discovery_layer;
pub(super) use trust::ProjectTrustContext;
pub(super) use trust::project_trust_context;
use denied_keys::project_ignored_config_keys_warning;
use denied_keys::sanitize_project_config;
use worktree_hooks::merge_root_checkout_project_hooks;

fn project_layer_entry(
    dot_codex_folder: &AbsolutePathBuf,
    config: TomlValue,
    disabled_reason: Option<String>,
    hooks_config_folder_override: Option<AbsolutePathBuf>,
) -> ConfigLayerEntry {
    let source = ConfigLayerSource::Project {
        dot_codex_folder: dot_codex_folder.clone(),
    };

    let entry = if let Some(reason) = disabled_reason {
        ConfigLayerEntry::new_disabled(source, config, reason)
    } else {
        ConfigLayerEntry::new(source, config)
    };
    entry.with_hooks_config_folder_override(hooks_config_folder_override)
}

pub(super) struct LoadedProjectLayers {
    pub(super) layers: Vec<ConfigLayerEntry>,
    pub(super) startup_warnings: Vec<String>,
}

/// Return the appropriate list of layers (each with
/// [ConfigLayerSource::Project] as the source) between `cwd` and
/// `project_root`, inclusive. The list is ordered in _increasing_ precdence,
/// starting from folders closest to `project_root` (which is the lowest
/// precedence) to those closest to `cwd` (which is the highest precedence).
/// Any warnings are stack-level startup messages, not additional config layers.
pub(super) async fn load_project_layers(
    fs: &dyn ExecutorFileSystem,
    cwd: &AbsolutePathBuf,
    project_root: &AbsolutePathBuf,
    trust_context: &ProjectTrustContext,
    codex_home: &Path,
    strict_config: bool,
) -> io::Result<LoadedProjectLayers> {
    use futures::StreamExt;

    let codex_home_abs = AbsolutePathBuf::from_absolute_path(codex_home)?;
    let codex_home_normalized = fs
        .canonicalize(&PathUri::from_abs_path(&codex_home_abs), None)
        .await
        .unwrap_or_else(|_| PathUri::from_abs_path(&codex_home_abs));
    let mut dirs = cwd
        .ancestors()
        .scan(false, |done, a| {
            if *done {
                None
            } else {
                if &a == project_root {
                    *done = true;
                }
                Some(a)
            }
        })
        .collect::<Vec<_>>();
    dirs.reverse();

    // Each directory's layer depends only on its own trust decision and its own
    // files, so read-only acquisition overlaps across directories. Outcomes are
    // taken root-to-cwd, which keeps layer precedence, warning order and the
    // first reported error exactly as in a one-directory-at-a-time walk.
    let mut dirs = dirs.into_iter();
    let mut in_flight = futures::stream::FuturesOrdered::new();
    let mut layers = Vec::new();
    let mut startup_warnings = Vec::new();
    loop {
        while in_flight.len() < MAX_CONCURRENT_PROJECT_LAYER_LOADS {
            let Some(dir) = dirs.next() else {
                break;
            };
            in_flight.push_back(load_project_layer(
                fs,
                dir,
                trust_context,
                &codex_home_abs,
                &codex_home_normalized,
                strict_config,
            ));
        }
        let Some(outcome) = in_flight.next().await else {
            break;
        };
        if let Some((layer, startup_warning)) = outcome? {
            layers.push(layer);
            startup_warnings.extend(startup_warning);
        }
    }

    Ok(LoadedProjectLayers {
        layers,
        startup_warnings,
    })
}

// Directories between the project root and cwd acquired at once. Unmeasured;
// each slot is a few metadata requests and at most two small file reads.
const MAX_CONCURRENT_PROJECT_LAYER_LOADS: usize = 4;

/// Loads the project layer of one directory: `None` when it contributes no
/// layer, otherwise the layer and its startup warning, if any.
async fn load_project_layer(
    fs: &dyn ExecutorFileSystem,
    dir: AbsolutePathBuf,
    trust_context: &ProjectTrustContext,
    codex_home_abs: &AbsolutePathBuf,
    codex_home_normalized: &PathUri,
    strict_config: bool,
) -> io::Result<Option<(ConfigLayerEntry, Option<String>)>> {
    let decision = trust_context.decision_for_dir(&dir);
    let disabled_reason = trust_context.disabled_reason_for_decision(&decision);
    let dot_codex_abs = dir.join(".codex");
    let hooks_config_folder_override = trust_context.root_checkout_hooks_folder_for_dir(&dir);
    let dot_codex_uri = PathUri::from_abs_path(&dot_codex_abs);
    let (local_exists, local_missing) = match fs.get_metadata(&dot_codex_uri, None).await {
        Ok(metadata) => (metadata.is_directory, false),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (false, true),
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => (false, false),
        // Keep a disabled placeholder for an inaccessible project, but
        // do not let irrelevant filesystem errors reject trusted layers.
        Err(_) if disabled_reason.is_some() => (true, false),
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!("Failed to inspect {}: {err}", dot_codex_abs.display()),
            ));
        }
    };
    let hooks_exist = if !local_exists {
        if let Some(folder) = &hooks_config_folder_override {
            match discovery_metadata(fs, folder).await {
                Ok(metadata) => metadata.is_some_and(|metadata| metadata.is_directory),
                Err(_) if disabled_reason.is_some() => true,
                Err(error) => return Err(error),
            }
        } else {
            false
        }
    } else {
        false
    };
    if !local_exists && !hooks_exist {
        return Ok(None);
    }

    // A missing worktree-local directory cannot alias CODEX_HOME or
    // contain config.toml. Keep probing present or non-directory paths
    // so symlink and read-error behavior is unchanged for those cases.
    let dot_codex_normalized = if local_missing {
        dot_codex_uri
    } else {
        fs.canonicalize(&dot_codex_uri, None)
            .await
            .unwrap_or(dot_codex_uri)
    };
    if dot_codex_abs == *codex_home_abs || dot_codex_normalized == *codex_home_normalized {
        return Ok(None);
    }
    if disabled_reason.is_some() {
        return Ok(Some((
            project_layer_entry(
                &dot_codex_abs,
                TomlValue::Table(toml::map::Map::new()),
                disabled_reason,
                hooks_config_folder_override,
            ),
            None,
        )));
    }
    let config_file = dot_codex_abs.join(CONFIG_TOML_FILE);
    let contents = if local_missing {
        None
    } else {
        let config_file_uri = PathUri::from_abs_path(&config_file);
        match fs.read_file_text(&config_file_uri, /*sandbox*/ None).await {
            Ok(contents) => Some(contents),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                let config_file_display = config_file.as_path().display();
                return Err(io::Error::new(
                    err.kind(),
                    format!("Failed to read project config file {config_file_display}: {err}"),
                ));
            }
        }
    };
    match contents {
        Some(contents) => {
            let config: TomlValue = match toml::from_str(&contents) {
                Ok(config) => config,
                Err(e) => {
                    if decision.is_trusted() {
                        let config_file_display = config_file.as_path().display();
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "Error parsing project config file {config_file_display}: {e}"
                            ),
                        ));
                    }
                    return Ok(Some((
                        project_layer_entry(
                            &dot_codex_abs,
                            TomlValue::Table(toml::map::Map::new()),
                            disabled_reason.clone(),
                            hooks_config_folder_override.clone(),
                        ),
                        None,
                    )));
                }
            };
            let mut config = config;
            let ignored_project_config_keys = sanitize_project_config(&mut config);
            // Linked worktrees never use their local hooks. The effective
            // root-checkout subtree is validated against its own source.
            if decision.is_trusted() && hooks_config_folder_override.is_some()
                && let Some(table) = config.as_table_mut()
            {
                table.remove("hooks");
            }
            if disabled_reason.is_none() && strict_config {
                validate_config_toml_strictly(
                    config_file.as_path(),
                    &contents,
                    &config,
                    dot_codex_abs.as_path(),
                )?;
            }
            let config =
                resolve_relative_paths_in_config_toml(config, dot_codex_abs.as_path())?;
            let config = merge_root_checkout_project_hooks(
                fs,
                config,
                hooks_config_folder_override.as_ref(),
                decision.is_trusted(),
                strict_config,
            )
            .await?;
            let startup_warning = (disabled_reason.is_none()
                && !ignored_project_config_keys.is_empty())
            .then(|| {
                project_ignored_config_keys_warning(&dot_codex_abs, &ignored_project_config_keys)
            });
            let entry = project_layer_entry(
                &dot_codex_abs,
                config,
                disabled_reason.clone(),
                hooks_config_folder_override.clone(),
            );
            Ok(Some((
                entry.with_raw_toml(contents, dot_codex_abs.clone()),
                startup_warning,
            )))
        }
        None => {
            // With no config.toml, keep the project layer for inherited
            // hooks and any subfolders significant to the ConfigLayerStack.
            let config = merge_root_checkout_project_hooks(
                fs,
                TomlValue::Table(toml::map::Map::new()),
                hooks_config_folder_override.as_ref(),
                decision.is_trusted(),
                strict_config,
            )
            .await?;
            Ok(Some((
                project_layer_entry(
                    &dot_codex_abs,
                    config,
                    disabled_reason,
                    hooks_config_folder_override,
                ),
                None,
            )))
        }
    }
}
