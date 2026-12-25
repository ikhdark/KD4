//! Owns the layout rules of an edit: which tables it creates or converts, and which comments it carries over.

use toml_edit::InlineTable;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;
use toml_edit::Value as TomlValue;

/// How an edit treats a parent that exists but is not an explicit `[table]`.
#[derive(Clone, Copy)]
pub(super) enum TablePolicy {
    /// Rewrite an inline table as an explicit one and replace any other value.
    /// An array of tables stays, so the edit finds no table there.
    ExplicitTable,
    /// Leave an inline table inline and replace everything else, also an array of tables.
    KeepInlineReplaceOther,
    /// Leave an inline table inline and everything else alone, for the edit to refuse.
    KeepInlineKeepOther,
}

/// Create a missing table and convert an existing item as far as the policy allows.
/// The caller still checks which kind of item is there.
pub(super) fn coerce_to_table(item: &mut TomlItem, policy: TablePolicy) {
    let table = match (&*item, policy) {
        (TomlItem::Table(_), _) => return,
        (TomlItem::None, _) => new_implicit_table(),
        (TomlItem::Value(TomlValue::InlineTable(inline)), TablePolicy::ExplicitTable) => {
            table_from_inline(inline)
        }
        (TomlItem::Value(TomlValue::InlineTable(_)), _)
        | (_, TablePolicy::KeepInlineKeepOther)
        | (TomlItem::ArrayOfTables(_), TablePolicy::ExplicitTable) => return,
        (TomlItem::Value(_), TablePolicy::ExplicitTable)
        | (_, TablePolicy::KeepInlineReplaceOther) => new_implicit_table(),
    };
    *item = TomlItem::Table(table);
}

/// Group child settings without rendering an empty parent table header.
pub(super) fn new_implicit_table() -> TomlTable {
    let mut table = TomlTable::new();
    table.set_implicit(true);
    table
}

fn table_from_inline(inline: &InlineTable) -> TomlTable {
    let mut table = new_implicit_table();
    for (key, value) in inline.iter() {
        let mut value = value.clone();
        let decor = value.decor_mut();
        decor.set_suffix("");
        table.insert(key, TomlItem::Value(value));
    }
    table
}

/// Carry comments and spacing over from the item a replacement takes the place of.
pub(super) fn preserve_decor(existing: &TomlItem, replacement: &mut TomlItem) {
    match (existing, replacement) {
        (TomlItem::Table(existing_table), TomlItem::Table(replacement_table)) => {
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
        (TomlItem::Value(existing_value), TomlItem::Value(replacement_value)) => {
            replacement_value
                .decor_mut()
                .clone_from(existing_value.decor());
        }
        _ => {}
    }
}
