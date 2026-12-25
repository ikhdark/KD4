//! User configuration edits hold the resolved target lock from read through publication.

use codex_file_system::acquire_resolved_atomic_write_lock;
use codex_file_system::write_atomically;
use std::path::Path;
use toml_edit::DocumentMut;

use crate::CONFIG_TOML_FILE;

pub(super) mod marketplace;
pub(super) mod mcp;
pub(super) mod plugin;

/// Group child settings without rendering an empty parent table header.
pub fn new_implicit_table() -> toml_edit::Table {
    let mut table = toml_edit::Table::new();
    table.set_implicit(true);
    table
}

/// Carry comments and spacing over from the item a replacement takes the place of.
pub fn preserve_decor(existing: &toml_edit::Item, replacement: &mut toml_edit::Item) {
    match (existing, replacement) {
        (toml_edit::Item::Table(existing_table), toml_edit::Item::Table(replacement_table)) => {
            replacement_table
                .decor_mut()
                .clone_from(existing_table.decor());
            for (key, existing_item) in existing_table.iter() {
                if let (Some(existing_key), Some(mut replacement_key)) =
                    (existing_table.key(key), replacement_table.key_mut(key))
                {
                    replacement_key
                        .leaf_decor_mut()
                        .clone_from(existing_key.leaf_decor());
                    replacement_key
                        .dotted_decor_mut()
                        .clone_from(existing_key.dotted_decor());
                }
                if let Some(replacement_item) = replacement_table.get_mut(key) {
                    preserve_decor(existing_item, replacement_item);
                }
            }
        }
        (toml_edit::Item::Value(existing_value), toml_edit::Item::Value(replacement_value)) => {
            replacement_value
                .decor_mut()
                .clone_from(existing_value.decor());
        }
        _ => {}
    }
}

enum ConfigEdit<T> {
    Unchanged(T),
    Write(T),
}

fn edit_user_config<T>(
    codex_home: &Path,
    edit: impl FnOnce(&mut DocumentMut) -> std::io::Result<ConfigEdit<T>>,
) -> std::io::Result<T> {
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    let (write_paths, _lock) = acquire_resolved_atomic_write_lock(&config_path)?;
    let mut doc = read_or_create_config_document(write_paths.read_path.as_deref())?;
    let outcome = match edit(&mut doc)? {
        ConfigEdit::Unchanged(outcome) => return Ok(outcome),
        ConfigEdit::Write(outcome) => outcome,
    };
    let contents = doc.to_string();
    write_atomically(&write_paths.write_path, &contents)?;
    Ok(outcome)
}

fn read_or_create_config_document(config_path: Option<&Path>) -> std::io::Result<DocumentMut> {
    let Some(config_path) = config_path else {
        return Ok(DocumentMut::new());
    };
    match std::fs::read_to_string(config_path) {
        Ok(raw) => raw
            .parse::<DocumentMut>()
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(err) => Err(err),
    }
}
