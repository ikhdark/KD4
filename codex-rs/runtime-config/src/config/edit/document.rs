use codex_config::new_implicit_table;
use codex_config::types::ToolSuggestDisabledTool;
use std::collections::HashSet;
use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;
use toml_edit::value;

use super::ConfigEdit;
use super::toml_values;

pub(super) struct ConfigDocument {
    pub(super) doc: DocumentMut,
    disabled_tool_index: Option<HashSet<ToolSuggestDisabledTool>>,
}

#[derive(Copy, Clone)]
enum TraversalMode {
    Create,
    Existing,
}

impl ConfigDocument {
    pub(super) fn new(doc: DocumentMut) -> Self {
        Self {
            doc,
            disabled_tool_index: None,
        }
    }

    pub(super) fn apply(&mut self, edit: &ConfigEdit) -> anyhow::Result<bool> {
        if !matches!(edit, ConfigEdit::AddToolSuggestDisabledTool(_)) {
            self.disabled_tool_index = None;
        }
        match edit {
            ConfigEdit::AddToolSuggestDisabledTool(disabled_tool) => {
                Ok(self.add_tool_suggest_disabled_tool(disabled_tool))
            }
            ConfigEdit::SetFeatureEnabled { key, enabled } => {
                let segments = ["features".to_string(), key.clone()];
                Ok(self.insert(&segments, value(*enabled)))
            }
            ConfigEdit::SetPath { segments, value } => Ok(self.insert(segments, value.clone())),
            ConfigEdit::ClearPath { segments } => Ok(self.remove(segments)),
            ConfigEdit::SetProjectTrustLevel { path, level } => {
                toml_values::set_project_trust_level(&mut self.doc, path.as_path(), *level)?;
                Ok(true)
            }
        }
    }

    fn write_value(&mut self, segments: &[&str], value: TomlItem) -> bool {
        let resolved = segments
            .iter()
            .map(|segment| (*segment).to_string())
            .collect::<Vec<_>>();
        self.insert(&resolved, value)
    }

    // Index the current batch's normalized IDs without rewriting stored entries.
    fn has_tool_suggest_disabled_tool(&mut self, disabled_tool: &ToolSuggestDisabledTool) -> bool {
        if self.disabled_tool_index.is_none() {
            let item = self.doc.get("tool_suggest").and_then(TomlItem::as_table_like)
                .and_then(|table| table.get("disabled_tools"));
            let entries = match item {
                Some(TomlItem::Value(toml_edit::Value::Array(array))) => array
                    .iter()
                    .filter_map(toml_edit::Value::as_inline_table)
                    .filter_map(toml_values::parse_tool_suggest_disabled_tool)
                    .collect(),
                Some(TomlItem::ArrayOfTables(tables)) => tables
                    .iter()
                    .filter_map(toml_values::parse_tool_suggest_disabled_tool)
                    .collect(),
                _ => HashSet::new(),
            };
            self.disabled_tool_index = Some(entries);
        }
        self.disabled_tool_index.as_ref().is_some_and(|index| index.contains(disabled_tool))
    }

    fn add_tool_suggest_disabled_tool(&mut self, disabled_tool: &ToolSuggestDisabledTool) -> bool {
        let Some(disabled_tool) = disabled_tool.normalized() else {
            return false;
        };
        if self.has_tool_suggest_disabled_tool(&disabled_tool) {
            return false;
        }

        let mut new_items = toml_values::tool_suggest_disabled_tools_value(
            std::slice::from_ref(&disabled_tool),
        );
        let Some(parent) = self
            .doc
            .get_mut("tool_suggest")
            .and_then(TomlItem::as_table_like_mut)
        else {
            // Retain the usual creation and malformed-parent handling.
            let changed = self.write_value(&["tool_suggest", "disabled_tools"], new_items);
            if changed && let Some(index) = self.disabled_tool_index.as_mut() {
                index.insert(disabled_tool);
            }
            return changed;
        };

        match parent.get_mut("disabled_tools") {
            Some(TomlItem::Value(toml_edit::Value::Array(array))) => {
                let Some(items) = new_items.as_array_mut() else {
                    return false;
                };
                let entry = items.remove(0);
                array.push(entry);
            }
            Some(TomlItem::ArrayOfTables(tables)) => {
                let Ok(mut items) = new_items.into_array_of_tables() else {
                    return false;
                };
                let mut entry = items.remove(0);
                // Emit after all parsed tables, including interleaved child tables
                // of the preceding records, so none attach to the new record.
                entry.set_position(Some(isize::MAX));
                tables.push(entry);
            }
            Some(existing) => {
                Self::preserve_decor(existing, &mut new_items);
                *existing = new_items;
            }
            None => {
                parent.insert("disabled_tools", new_items);
            }
        }
        if let Some(index) = self.disabled_tool_index.as_mut() {
            index.insert(disabled_tool);
        }
        true
    }

    fn insert(&mut self, segments: &[String], value: TomlItem) -> bool {
        let Some((last, parents)) = segments.split_last() else {
            return false;
        };

        let Some(parent) = self.descend(parents, TraversalMode::Create) else {
            return false;
        };

        let mut value = value;
        if let Some(existing) = parent.get(last) {
            Self::preserve_decor(existing, &mut value);
        }
        parent[last] = value;
        true
    }

    fn remove(&mut self, segments: &[String]) -> bool {
        let Some((last, parents)) = segments.split_last() else {
            return false;
        };

        let Some(parent) = self.descend(parents, TraversalMode::Existing) else {
            return false;
        };

        parent.remove(last).is_some()
    }

    fn descend(&mut self, segments: &[String], mode: TraversalMode) -> Option<&mut TomlTable> {
        let mut current = self.doc.as_table_mut();

        for segment in segments {
            match mode {
                TraversalMode::Create => {
                    if !current.contains_key(segment.as_str()) {
                        current.insert(segment.as_str(), TomlItem::Table(new_implicit_table()));
                    }

                    let item = current.get_mut(segment.as_str())?;
                    current = toml_values::ensure_table_for_write(item)?;
                }
                TraversalMode::Existing => {
                    let item = current.get_mut(segment.as_str())?;
                    current = toml_values::ensure_table_for_read(item)?;
                }
            }
        }

        Some(current)
    }

    fn preserve_decor(existing: &TomlItem, replacement: &mut TomlItem) {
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
                        Self::preserve_decor(existing_item, replacement_item);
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
}
