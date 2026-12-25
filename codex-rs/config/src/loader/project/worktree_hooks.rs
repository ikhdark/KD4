//! Owns taking hook declarations for a linked worktree from the root checkout.

use std::io;

use codex_file_system::ExecutorFileSystem;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use toml::Value as TomlValue;

use crate::CONFIG_TOML_FILE;
use super::super::layer_io::validate_config_toml_strictly;
use super::super::resolve_relative_paths_in_config_toml;
use super::trust::ProjectTrustContext;

impl ProjectTrustContext {
    pub(super) fn root_checkout_hooks_folder_for_dir(&self, dir: &AbsolutePathBuf) -> Option<AbsolutePathBuf> {
        let checkout_root = self.checkout_root.as_ref()?;
        let repo_root = self.repo_root.as_ref()?;
        // Regular checkouts resolve both paths to the same root; linked worktrees do not.
        if checkout_root == repo_root {
            return None;
        }

        let relative_dir = dir.as_path().strip_prefix(checkout_root.as_path()).ok()?;
        Some(repo_root.join(relative_dir).join(".codex"))
    }
}

/// For linked worktrees, preserve ordinary worktree-local project config while
/// replacing only hook declarations with the matching root-checkout layer.
pub(super) async fn merge_root_checkout_project_hooks(
    fs: &dyn ExecutorFileSystem,
    mut config: TomlValue,
    hooks_config_folder_override: Option<&AbsolutePathBuf>,
    is_trusted: bool,
    strict_config: bool,
) -> io::Result<TomlValue> {
    if !is_trusted {
        return Ok(config);
    }
    let Some(hooks_config_folder) = hooks_config_folder_override else {
        return Ok(config);
    };
    let hooks_config_file = hooks_config_folder.join(CONFIG_TOML_FILE);
    let hooks_config_file_uri = PathUri::from_abs_path(&hooks_config_file);
    let root_hooks = match fs
        .read_file_text(&hooks_config_file_uri, /*sandbox*/ None)
        .await
    {
        Ok(contents) => {
            let mut parsed: TomlValue = toml::from_str(&contents).map_err(|err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Error parsing project hooks config file {}: {err}",
                        hooks_config_file.as_path().display()
                    ),
                )
            })?;
            if let Some(hooks) = parsed.as_table_mut().and_then(|table| table.remove("hooks")) {
                // Only hooks are imported. Check the original value before path
                // resolution, and use the root-checkout file for diagnostics.
                let hooks = TomlValue::Table(toml::map::Map::from_iter([("hooks".into(), hooks)]));
                if strict_config {
                    validate_config_toml_strictly(
                        hooks_config_file.as_path(),
                        &contents,
                        &hooks,
                        hooks_config_folder.as_path(),
                    )?;
                }
                let mut resolved =
                    resolve_relative_paths_in_config_toml(hooks, hooks_config_folder.as_path())?;
                resolved.as_table_mut().and_then(|table| table.remove("hooks"))
            } else {
                None
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(io::Error::new(
                err.kind(),
                format!(
                    "Failed to read project hooks config file {}: {err}",
                    hooks_config_file.as_path().display()
                ),
            ));
        }
    };

    let Some(config_table) = config.as_table_mut() else {
        return Ok(config);
    };
    config_table.remove("hooks");
    if let Some(hooks) = root_hooks {
        config_table.insert("hooks".to_string(), hooks);
    }
    Ok(config)
}
