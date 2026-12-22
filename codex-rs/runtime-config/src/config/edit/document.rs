use codex_config::new_implicit_table;
use codex_config::types::ToolSuggestDisabledTool;
use codex_protocol::config_types::ServiceTier;
use std::collections::HashSet;
use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;
use toml_edit::value;

use super::ConfigEdit;
use super::toml_values;

const NOTICE_TABLE_KEY: &str = "notice";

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
            ConfigEdit::SetModel { model, effort } => Ok({
                let mut mutated = false;
                mutated |= self.write_optional_value(
                    &["model"],
                    model.as_ref().map(|model_value| value(model_value.clone())),
                );
                mutated |= self.write_optional_value(
                    &["model_reasoning_effort"],
                    effort.as_ref().map(|effort| value(effort.to_string())),
                );
                mutated
            }),
            ConfigEdit::SetServiceTier { service_tier } => Ok(self.write_optional_value(
                &["service_tier"],
                service_tier.as_ref().map(|service_tier| {
                    let config_value = match ServiceTier::from_request_value(service_tier) {
                        Some(ServiceTier::Fast) => "priority",
                        Some(ServiceTier::Flex) => "flex",
                        None => service_tier.as_str(),
                    };
                    value(config_value)
                }),
            )),
            ConfigEdit::SetModelPersonality { personality } => Ok(self.write_optional_value(
                &["personality"],
                personality.map(|personality| value(personality.to_string())),
            )),
            ConfigEdit::SetNoticeHideWorldWritableWarning(acknowledged) => Ok(self.write_value(
                &[NOTICE_TABLE_KEY, "hide_world_writable_warning"],
                value(*acknowledged),
            )),
            ConfigEdit::SetNoticeHideRateLimitModelNudge(acknowledged) => Ok(self.write_value(
                &[NOTICE_TABLE_KEY, "hide_rate_limit_model_nudge"],
                value(*acknowledged),
            )),
            ConfigEdit::RecordModelMigrationSeen { from, to } => Ok(self.write_value(
                &[NOTICE_TABLE_KEY, "model_migrations", from.as_str()],
                value(to.clone()),
            )),
            ConfigEdit::ReplaceMcpServers(servers) => {
                Ok(codex_config::replace_mcp_servers(&mut self.doc, servers)?)
            }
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

    fn write_optional_value(&mut self, segments: &[&str], value: Option<TomlItem>) -> bool {
        match value {
            Some(item) => self.write_value(segments, item),
            None => self.clear(segments),
        }
    }

    fn write_value(&mut self, segments: &[&str], value: TomlItem) -> bool {
        let resolved = segments
            .iter()
            .map(|segment| (*segment).to_string())
            .collect::<Vec<_>>();
        self.insert(&resolved, value)
    }

    fn clear(&mut self, segments: &[&str]) -> bool {
        let resolved = segments
            .iter()
            .map(|segment| (*segment).to_string())
            .collect::<Vec<_>>();
        self.remove(&resolved)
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
