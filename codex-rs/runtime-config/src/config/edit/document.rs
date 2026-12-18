use anyhow::Context;
use codex_config::types::ToolSuggestDisabledTool;
use codex_protocol::config_types::ServiceTier;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use toml_edit::ArrayOfTables;
use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;
use toml_edit::value;

use super::ConfigEdit;
use super::config_base_dir;
use super::document_helpers;

const NOTICE_TABLE_KEY: &str = "notice";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SkillConfigSelector {
    Name(String),
    Path(PathBuf),
}

pub(super) struct ConfigDocument<'a> {
    pub(super) doc: DocumentMut,
    skill_paths: SkillConfigPaths<'a>,
    skill_index: Option<HashMap<SkillConfigSelector, Vec<usize>>>,
    disabled_tool_index: Option<HashSet<ToolSuggestDisabledTool>>,
}

#[derive(Copy, Clone)]
enum TraversalMode {
    Create,
    Existing,
}

impl<'a> ConfigDocument<'a> {
    pub(super) fn new(doc: DocumentMut, config_path: &'a Path) -> Self {
        Self {
            doc,
            skill_index: None,
            disabled_tool_index: None,
            skill_paths: SkillConfigPaths {
                config_path,
                base_dir: None,
                normalized: HashMap::new(),
            },
        }
    }

    pub(super) fn apply(&mut self, edit: &ConfigEdit) -> anyhow::Result<bool> {
        if !matches!(
            edit,
            ConfigEdit::AddToolSuggestDisabledTool(_)
                | ConfigEdit::SetSkillConfig { .. }
                | ConfigEdit::SetSkillConfigByName { .. }
        ) {
            self.skill_index = None;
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
            ConfigEdit::SetSkillConfig { path, enabled } => {
                self.set_skill_config(SkillConfigSelector::Path(path.clone()), *enabled)
            }
            ConfigEdit::SetSkillConfigByName { name, enabled } => {
                self.set_skill_config(SkillConfigSelector::Name(name.clone()), *enabled)
            }
            ConfigEdit::SetFeatureEnabled { key, enabled } => {
                let segments = ["features".to_string(), key.clone()];
                Ok(self.insert(&segments, value(*enabled)))
            }
            ConfigEdit::SetPath { segments, value } => Ok(self.insert(segments, value.clone())),
            ConfigEdit::ClearPath { segments } => Ok(self.remove(segments)),
            ConfigEdit::SetProjectTrustLevel { path, level } => {
                document_helpers::set_project_trust_level(&mut self.doc, path.as_path(), *level)?;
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
                Some(TomlItem::Value(toml_edit::Value::Array(array))) => array.iter()
                    .filter_map(document_helpers::parse_tool_suggest_disabled_tool)
                    .filter_map(|entry| entry.normalized())
                    .collect(),
                Some(TomlItem::ArrayOfTables(tables)) => tables.iter()
                    .filter_map(document_helpers::parse_tool_suggest_disabled_tool_table)
                    .filter_map(|entry| entry.normalized())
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

        let mut new_items = document_helpers::tool_suggest_disabled_tools_value(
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

    fn set_skill_config(
        &mut self,
        selector: SkillConfigSelector,
        enabled: bool,
    ) -> anyhow::Result<bool> {
        let selector = match selector {
            SkillConfigSelector::Name(name) => SkillConfigSelector::Name(name.trim().to_string()),
            SkillConfigSelector::Path(path) => {
                SkillConfigSelector::Path(self.skill_paths.normalize(&path)?.to_path_buf())
            }
        };
        if matches!(&selector, SkillConfigSelector::Name(name) if name.is_empty()) {
            return Ok(false);
        }
        let mut mutated = false;

        {
            let root = self.doc.as_table_mut();
            let skills_item = match root.get_mut("skills") {
                Some(item) => item,
                None => {
                    root.insert(
                        "skills",
                        TomlItem::Table(document_helpers::new_implicit_table()),
                    );
                    let Some(item) = root.get_mut("skills") else {
                        return Ok(false);
                    };
                    item
                }
            };

            if document_helpers::ensure_table_for_write(skills_item).is_none() {
                *skills_item = TomlItem::Table(document_helpers::new_implicit_table());
            }
            let Some(skills_table) = skills_item.as_table_mut() else {
                return Ok(false);
            };

            let config_item = match skills_table.get_mut("config") {
                Some(item) => item,
                None => {
                    skills_table.insert("config", TomlItem::ArrayOfTables(ArrayOfTables::new()));
                    let Some(item) = skills_table.get_mut("config") else {
                        return Ok(false);
                    };
                    item
                }
            };

            if !matches!(config_item, TomlItem::ArrayOfTables(_)) {
                // TOML also permits arrays of inline tables. Normalize that
                // representation without discarding unrelated skill entries.
                let Some(array) = config_item.as_array() else {
                    return Ok(false);
                };
                let mut tables = ArrayOfTables::new();
                for entry in array.iter() {
                    let Some(table) = entry.as_inline_table() else {
                        return Ok(false);
                    };
                    tables.push(table.clone().into_table());
                }
                *config_item = TomlItem::ArrayOfTables(tables);
            }

            let TomlItem::ArrayOfTables(overrides) = config_item else {
                return Ok(false);
            };

            let index = if let Some(index) = &mut self.skill_index {
                index
            } else {
                let mut index: HashMap<SkillConfigSelector, Vec<usize>> = HashMap::new();
                for (position, table) in overrides.iter().enumerate() {
                    if let Some(selector) = read_skill_config_selector(table, &mut self.skill_paths)? {
                        index.entry(selector).or_default().push(position);
                    }
                }
                self.skill_index.insert(index)
            };
            let existing_indices = index.entry(selector.clone()).or_default();

            if existing_indices.is_empty() {
                let mut entry = TomlTable::new();
                entry.set_implicit(false);
                write_skill_config_selector(&mut entry, &selector)?;
                entry["enabled"] = value(enabled);
                existing_indices.push(overrides.len());
                overrides.push(entry);
                mutated = true;
            } else {
                for &mut position in existing_indices {
                    if let Some(table) = overrides.get_mut(position)
                        && table.get("enabled").and_then(TomlItem::as_bool) != Some(enabled)
                    {
                        table["enabled"] = value(enabled);
                        mutated = true;
                    }
                }
            }
        }

        Ok(mutated)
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
                        current.insert(
                            segment.as_str(),
                            TomlItem::Table(document_helpers::new_implicit_table()),
                        );
                    }

                    let item = current.get_mut(segment.as_str())?;
                    current = document_helpers::ensure_table_for_write(item)?;
                }
                TraversalMode::Existing => {
                    let item = current.get_mut(segment.as_str())?;
                    current = document_helpers::ensure_table_for_read(item)?;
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

// A write batch may edit several skills. Cache filesystem normalization by
// spelling for the lifetime of this locked edit, never across writes.
struct SkillConfigPaths<'a> {
    config_path: &'a Path,
    base_dir: Option<AbsolutePathBuf>,
    normalized: HashMap<PathBuf, PathBuf>,
}

impl SkillConfigPaths<'_> {
    fn normalize(&mut self, path: &Path) -> anyhow::Result<&Path> {
        if !self.normalized.contains_key(path) {
            // Use the path by which the loader sees the config, not the writer's
            // symlink-resolved target. This also handles missing skill files.
            let base_dir = match &self.base_dir {
                Some(base_dir) => base_dir,
                None => self.base_dir.insert(config_base_dir(self.config_path)?),
            };
            let resolved = AbsolutePathBuf::resolve_path_against_base(path, base_dir);
            let normalized =
                dunce::canonicalize(resolved.as_path()).unwrap_or_else(|_| resolved.into_path_buf());
            self.normalized.insert(path.to_path_buf(), normalized);
        }
        Ok(&self.normalized[path])
    }
}

fn read_skill_config_selector(
    table: &TomlTable,
    paths: &mut SkillConfigPaths<'_>,
) -> anyhow::Result<Option<SkillConfigSelector>> {
    let path = table.get("path").and_then(TomlItem::as_str);
    let name = table
        .get("name")
        .and_then(TomlItem::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());

    match (path, name) {
        (Some(path), None) => Ok(Some(SkillConfigSelector::Path(
            paths.normalize(Path::new(path))?.to_owned(),
        ))),
        (None, Some(name)) => Ok(Some(SkillConfigSelector::Name(name.to_owned()))),
        _ => Ok(None),
    }
}

fn write_skill_config_selector(table: &mut TomlTable, selector: &SkillConfigSelector) -> anyhow::Result<()> {
    match selector {
        SkillConfigSelector::Name(name) => {
            table.remove("path");
            table["name"] = value(name.clone());
        }
        SkillConfigSelector::Path(path) => {
            table.remove("name");
            // Keep existing relative selectors portable with the config file.
            if !table
                .get("path")
                .and_then(TomlItem::as_str)
                .is_some_and(|stored| Path::new(stored).is_relative())
            {
                let path = path.to_str().context("skill path cannot be represented in TOML")?;
                table["path"] = value(path);
            }
        }
    }
    Ok(())
}
