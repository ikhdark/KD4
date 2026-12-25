//! Owns appending a suppressed tool suggestion to the user's list without rewriting existing entries.

use std::collections::HashSet;

use codex_config::preserve_decor;
use codex_config::types::ToolSuggestDisabledTool;
use toml_edit::Item as TomlItem;

use crate::config::edit::document::ConfigDocument;
use crate::config::edit::toml_values;
use codex_config::types::ToolSuggestDiscoverableType;
use toml_edit::Array as TomlArray;
use toml_edit::InlineTable;

impl ConfigDocument {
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

    pub(super) fn add_tool_suggest_disabled_tool(&mut self, disabled_tool: &ToolSuggestDisabledTool) -> bool {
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
                preserve_decor(existing, &mut new_items);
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
}

pub(in crate::config::edit) fn parse_tool_suggest_disabled_tool(
    table: &impl toml_edit::TableLike,
) -> Option<ToolSuggestDisabledTool> {
    let kind = match table.get("type").and_then(TomlItem::as_str) {
        Some("connector") => ToolSuggestDiscoverableType::Connector,
        Some("plugin") => ToolSuggestDiscoverableType::Plugin,
        _ => return None,
    };
    let id = table.get("id").and_then(TomlItem::as_str)?;
    ToolSuggestDisabledTool {
        kind,
        id: id.to_string(),
    }
    .normalized()
}

pub(in crate::config::edit) fn tool_suggest_disabled_tools_value(
    disabled_tools: &[ToolSuggestDisabledTool],
) -> TomlItem {
    let mut array = TomlArray::new();
    for disabled_tool in disabled_tools {
        let mut table = InlineTable::new();
        table.insert(
            "type",
            match disabled_tool.kind {
                ToolSuggestDiscoverableType::Connector => "connector",
                ToolSuggestDiscoverableType::Plugin => "plugin",
            }
            .into(),
        );
        table.insert("id", disabled_tool.id.clone().into());
        array.push(table);
    }
    TomlItem::Value(array.into())
}
