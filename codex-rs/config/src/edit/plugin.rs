//! Owns the enabled flag and the entry of one configured plugin, with the rollback of an install.

use std::fmt;
use std::path::Path;
use std::path::PathBuf;

use codex_file_system::atomic_write_error_was_published;
use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;
use toml_edit::value;

use crate::CONFIG_TOML_FILE;
use super::layout::TablePolicy;
use super::layout::coerce_to_table;
use super::layout::new_implicit_table;
use super::layout::preserve_decor;
use super::locked_file::Edited;
use super::locked_file::LockedConfigFile;
use super::locked_file::edit_user_config;
use super::locked_file::stage_edit;

/// Clear one plugin while the caller owns the uninstall transaction.
pub fn clear_user_plugin_config_blocking(
    codex_home: &Path,
    plugin_key: &str,
) -> std::io::Result<()> {
    edit_user_config(codex_home, |doc| {
        Ok(Edited {
            changed: clear_plugin(doc, plugin_key)?,
            outcome: (),
        })
    })
}

/// The prior user config state and resolved config lock for one plugin write.
/// Drop after committing the enclosing transaction or pass to
/// [`restore_user_plugin_enabled_blocking`] to roll back before unlocking.
pub struct PluginEnabledRestore {
    config_path: PathBuf,
    file: LockedConfigFile,
    plugin_key: String,
    enabled: bool,
    previous: Option<TomlItem>,
    created_entry: bool,
}

impl fmt::Debug for PluginEnabledRestore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PluginEnabledRestore")
            .field("plugin_key", &self.plugin_key)
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

/// Set a plugin's `enabled` value from a blocking context and return what is
/// needed to undo it if the caller's larger transaction later fails. Returns
/// `None` when the config already had that value. The caller must commit or
/// restore before attempting any other edit of the same config, since other
/// cooperating writers wait while the restore token holds the config lock.
pub fn set_user_plugin_enabled_blocking_with_restore(
    codex_home: &Path,
    plugin_key: String,
    enabled: bool,
) -> std::io::Result<Option<PluginEnabledRestore>> {
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    let file = LockedConfigFile::acquire(&config_path)?;
    let ((previous, created_entry), updated) = stage_edit(&file.read()?, |doc| {
        let existing_entry = doc
            .get("plugins")
            .and_then(TomlItem::as_table_like)
            .and_then(|plugins| plugins.get(&plugin_key));
        let created_entry = existing_entry.is_none();
        let previous = existing_entry
            .and_then(TomlItem::as_table_like)
            .and_then(|plugin| plugin.get("enabled"))
            .cloned();
        std::io::Result::Ok(Edited {
            changed: set_plugin_enabled(doc, &plugin_key, enabled)?,
            outcome: (previous, created_entry),
        })
    })?;
    let Some(updated) = updated else {
        return Ok(None);
    };
    let restore = PluginEnabledRestore {
        config_path,
        file,
        plugin_key,
        enabled,
        previous,
        created_entry,
    };
    if let Err(error) = restore.file.publish(&updated) {
        // Rename already installed the value on a late durability error.
        // Recover before dropping config custody and the caller's file install.
        if atomic_write_error_was_published(&error)
            && let Err(restore_error) = restore_plugin_enabled_locked(restore)
        {
            return Err(std::io::Error::new(
                error.kind(),
                format!("{error}; restoring plugin configuration also failed: {restore_error}"),
            ));
        }
        return Err(error);
    }
    Ok(Some(restore))
}

/// Undo a write made by [`set_user_plugin_enabled_blocking_with_restore`] while
/// still holding the original target lock. Do not follow a retargeted alias or
/// overwrite a different value written by an editor that ignored the lock.
pub fn restore_user_plugin_enabled_blocking(
    codex_home: &Path,
    restore: PluginEnabledRestore,
) -> std::io::Result<()> {
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    if config_path != restore.config_path
        && std::fs::canonicalize(&config_path)? != std::fs::canonicalize(restore.file.path())?
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "plugin rollback must use the original config target",
        ));
    }
    restore_plugin_enabled_locked(restore)
}

fn restore_plugin_enabled_locked(restore: PluginEnabledRestore) -> std::io::Result<()> {
    let ((), updated) = stage_edit(&restore.file.read()?, |doc| {
        std::io::Result::Ok(Edited {
            changed: restore_plugin_entry(doc, &restore),
            outcome: (),
        })
    })?;
    match updated {
        Some(updated) => restore.file.publish(&updated),
        None => Ok(()),
    }
}

fn restore_plugin_entry(doc: &mut DocumentMut, restore: &PluginEnabledRestore) -> bool {
    let Some(plugins) = doc
        .get_mut("plugins")
        .and_then(TomlItem::as_table_like_mut)
    else {
        return false;
    };
    let Some(plugin) = plugins
        .get_mut(&restore.plugin_key)
        .and_then(TomlItem::as_table_like_mut)
    else {
        return false;
    };
    if plugin.get("enabled").and_then(TomlItem::as_bool) != Some(restore.enabled) {
        return false;
    }
    match &restore.previous {
        Some(previous) => {
            plugin.insert("enabled", previous.clone());
        }
        None if restore.created_entry && plugin.len() == 1 => {
            plugins.remove(&restore.plugin_key);
        }
        None => {
            plugin.remove("enabled");
        }
    }
    true
}

fn set_plugin_enabled(
    doc: &mut DocumentMut,
    plugin_key: &str,
    enabled: bool,
) -> std::io::Result<bool> {
    let inline = doc.get("plugins").is_some_and(TomlItem::is_inline_table);
    let plugins = plugin_table(&mut doc["plugins"])?;
    let plugin = plugin_table(plugins.entry(plugin_key).or_insert_with(|| {
        if inline {
            TomlItem::Value(toml_edit::InlineTable::new().into())
        } else {
            TomlItem::Table(new_implicit_table())
        }
    }))?;
    let mut replacement = value(enabled);
    if let Some(existing) = plugin.get("enabled") {
        if existing.as_bool() == Some(enabled) {
            return Ok(false);
        }
        preserve_decor(existing, &mut replacement);
    }
    plugin.insert("enabled", replacement);
    Ok(true)
}

fn clear_plugin(doc: &mut DocumentMut, plugin_key: &str) -> std::io::Result<bool> {
    let root = doc.as_table_mut();
    let Some(plugins_item) = root.get_mut("plugins") else {
        return Ok(false);
    };
    let plugins = plugin_table(plugins_item)?;
    let Some(plugin) = plugins.get(plugin_key) else {
        return Ok(false);
    };
    if plugin.as_table_like().is_none() {
        return Err(invalid_plugin_table());
    }
    Ok(plugins.remove(plugin_key).is_some())
}

fn plugin_table(item: &mut TomlItem) -> std::io::Result<&mut dyn toml_edit::TableLike> {
    coerce_to_table(item, TablePolicy::KeepInlineKeepOther);
    item.as_table_like_mut().ok_or_else(invalid_plugin_table)
}

fn invalid_plugin_table() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "plugins and plugin entries must be tables or inline tables",
    )
}
