use anyhow::Context;
use codex_config::CONFIG_TOML_FILE;
use codex_config::config_toml::ConfigToml;
use codex_config::is_multi_agent_v2_feature_path;
use codex_config::serialize_mcp_server;
use codex_config::serialize_mcp_server_for_edit;
use codex_config::types::McpServerConfig;
use codex_config::types::SessionPickerViewMode;
use codex_config::types::ToolSuggestDisabledTool;
use codex_config::version_for_toml;
use codex_file_system::acquire_resolved_atomic_write_lock;
use codex_file_system::write_atomically;
use codex_model_provider_info::LEGACY_OLLAMA_CHAT_PROVIDER_ID;
use codex_model_provider_info::OLLAMA_CHAT_PROVIDER_REMOVED_ERROR;
use codex_model_provider_info::built_in_model_providers;
use codex_model_provider_info::merge_configured_model_providers;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use tokio::task;
use toml_edit::ArrayOfTables;
use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;
use toml_edit::Table as TomlTable;
use toml_edit::value;

const NOTICE_TABLE_KEY: &str = "notice";

mod document_helpers;

/// Provider selections in persisted edits must resolve against the same catalog
/// as runtime startup, after merging the active layers and the whole edit batch.
pub fn validate_effective_model_provider(config: ConfigToml) -> Result<(), String> {
    let providers = merge_configured_model_providers(
        built_in_model_providers(config.openai_base_url.filter(|url| !url.is_empty())),
        config.model_providers,
    )?;
    if let Some(id) = config.model_provider
        && !providers.contains_key(&id)
    {
        return Err(if id == LEGACY_OLLAMA_CHAT_PROVIDER_ID {
            OLLAMA_CHAT_PROVIDER_REMOVED_ERROR.to_string()
        } else {
            format!("Model provider `{id}` not found")
        });
    }
    Ok(())
}

/// Discrete config mutations supported by the persistence engine.
#[derive(Clone, Debug)]
pub enum ConfigEdit {
    /// Update the active (or default) model selection and optional reasoning effort.
    SetModel {
        model: Option<String>,
        effort: Option<ReasoningEffort>,
    },
    /// Update the service tier preference for future turns.
    SetServiceTier { service_tier: Option<String> },
    /// Update the active (or default) model personality.
    SetModelPersonality { personality: Option<Personality> },
    /// Toggle the Windows world-writable directories warning acknowledgement flag.
    SetNoticeHideWorldWritableWarning(bool),
    /// Toggle the rate limit model nudge acknowledgement flag.
    SetNoticeHideRateLimitModelNudge(bool),
    /// Record that a migration prompt was shown for an old->new model mapping.
    RecordModelMigrationSeen { from: String, to: String },
    /// Replace the entire `[mcp_servers]` table.
    ReplaceMcpServers(BTreeMap<String, McpServerConfig>),
    /// Add a disabled tool suggestion under `[tool_suggest].disabled_tools`.
    AddToolSuggestDisabledTool(ToolSuggestDisabledTool),
    /// Set or clear a skill config entry under `[[skills.config]]` by path.
    SetSkillConfig { path: PathBuf, enabled: bool },
    /// Set or clear a skill config entry under `[[skills.config]]` by name.
    SetSkillConfigByName { name: String, enabled: bool },
    /// Set trust_level under `[projects."<path>"]`,
    /// migrating inline tables to explicit tables.
    SetProjectTrustLevel { path: PathBuf, level: TrustLevel },
    /// Toggle a feature without replacing its structured configuration.
    SetFeatureEnabled { key: String, enabled: bool },
    /// Set the value stored at the exact dotted path. Mixed multi-agent v2
    /// representations preserve the enabled member and independent settings.
    SetPath {
        segments: Vec<String>,
        value: TomlItem,
    },
    /// Remove the value stored at the exact dotted path.
    ClearPath { segments: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SkillConfigSelector {
    Name(String),
    Path(PathBuf),
}

/// Produces a config edit that sets `[tui].theme = "<name>"`.
pub fn syntax_theme_edit(name: &str) -> ConfigEdit {
    ConfigEdit::SetPath {
        segments: vec!["tui".to_string(), "theme".to_string()],
        value: value(name.to_string()),
    }
}

/// Produces a config edit that sets [tui].pet = "<name>".
pub fn tui_pet_edit(name: &str) -> ConfigEdit {
    ConfigEdit::SetPath {
        segments: vec!["tui".to_string(), "pet".to_string()],
        value: value(name.to_string()),
    }
}

/// Produces a config edit that sets `[tui].session_picker_view = "<mode>"`.
pub fn session_picker_view_edit(mode: SessionPickerViewMode) -> ConfigEdit {
    ConfigEdit::SetPath {
        segments: vec!["tui".to_string(), "session_picker_view".to_string()],
        value: value(mode.to_string()),
    }
}

/// Produces a config edit that sets `[tui].status_line` to an explicit ordered list.
///
/// The array is written even when it is empty so "hide the status line" stays
/// distinct from "unset, so use defaults".
pub fn status_line_items_edit(items: &[String]) -> ConfigEdit {
    let array = items.iter().cloned().collect::<toml_edit::Array>();

    ConfigEdit::SetPath {
        segments: vec!["tui".to_string(), "status_line".to_string()],
        value: TomlItem::Value(array.into()),
    }
}

/// Produces a config edit that sets `[tui].status_line_use_colors`.
pub fn status_line_use_colors_edit(enabled: bool) -> ConfigEdit {
    ConfigEdit::SetPath {
        segments: vec!["tui".to_string(), "status_line_use_colors".to_string()],
        value: value(enabled),
    }
}

/// Produces a config edit that sets `[tui].terminal_title` to an explicit ordered list.
///
/// The array is written even when it is empty so "disabled title updates" stays
/// distinct from "unset, so use defaults".
pub fn terminal_title_items_edit(items: &[String]) -> ConfigEdit {
    let array = items.iter().cloned().collect::<toml_edit::Array>();

    ConfigEdit::SetPath {
        segments: vec!["tui".to_string(), "terminal_title".to_string()],
        value: TomlItem::Value(array.into()),
    }
}

fn keymap_binding_value(keys: &[String]) -> TomlItem {
    if let [key] = keys {
        value(key.to_string())
    } else {
        let array = keys.iter().cloned().collect::<toml_edit::Array>();
        TomlItem::Value(array.into())
    }
}

/// Produces a config edit that replaces one root-level TUI keymap binding list.
pub fn keymap_bindings_edit(context: &str, action: &str, keys: &[String]) -> ConfigEdit {
    ConfigEdit::SetPath {
        segments: vec![
            "tui".to_string(),
            "keymap".to_string(),
            context.to_string(),
            action.to_string(),
        ],
        value: keymap_binding_value(keys),
    }
}

/// Produces a config edit that replaces one root-level TUI keymap binding.
pub fn keymap_binding_edit(context: &str, action: &str, key: &str) -> ConfigEdit {
    keymap_bindings_edit(context, action, &[key.to_string()])
}

/// Produces a config edit that removes one root-level TUI keymap binding.
pub fn keymap_binding_clear_edit(context: &str, action: &str) -> ConfigEdit {
    ConfigEdit::ClearPath {
        segments: vec![
            "tui".to_string(),
            "keymap".to_string(),
            context.to_string(),
            action.to_string(),
        ],
    }
}

pub fn model_availability_nux_count_edits(shown_count: &HashMap<String, u32>) -> Vec<ConfigEdit> {
    let mut shown_count_entries: Vec<_> = shown_count.iter().collect();
    shown_count_entries.sort_unstable_by_key(|(left, _)| *left);

    let mut edits = vec![ConfigEdit::ClearPath {
        segments: vec!["tui".to_string(), "model_availability_nux".to_string()],
    }];
    for (model_slug, count) in shown_count_entries {
        edits.push(ConfigEdit::SetPath {
            segments: vec![
                "tui".to_string(),
                "model_availability_nux".to_string(),
                model_slug.clone(),
            ],
            value: value(i64::from(*count)),
        });
    }

    edits
}

struct ConfigDocument<'a> {
    doc: DocumentMut,
    skill_paths: SkillConfigPaths<'a>,
}

#[derive(Copy, Clone)]
enum TraversalMode {
    Create,
    Existing,
}

impl<'a> ConfigDocument<'a> {
    fn new(doc: DocumentMut, config_path: &'a Path) -> Self {
        Self {
            doc,
            skill_paths: SkillConfigPaths {
                config_path,
                base_dir: None,
                normalized: HashMap::new(),
            },
        }
    }

    fn apply(&mut self, edit: &ConfigEdit) -> anyhow::Result<bool> {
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
                codex_config::validate_mcp_replacement(&self.doc)?;
                Ok(self.replace_mcp_servers(servers))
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
                let mut segments = vec!["features".to_string(), key.clone()];
                if self
                    .doc
                    .get("features")
                    .and_then(TomlItem::as_table_like)
                    .and_then(|features| features.get(key))
                    .is_some_and(|feature| feature.as_table_like().is_some())
                {
                    segments.push("enabled".to_string());
                }
                Ok(self.insert(&segments, value(*enabled)))
            }
            ConfigEdit::SetPath { segments, value } => {
                let mut value = value.clone();
                if let Some((field, parents)) = segments.split_last()
                    && field == "enabled"
                    && is_multi_agent_v2_feature_path(parents)
                    && value.as_bool().is_some()
                    && self
                        .doc
                        .get("features")
                        .and_then(TomlItem::as_table_like)
                        .and_then(|features| features.get("multi_agent_v2"))
                        .is_some_and(|feature| feature.as_bool().is_some())
                {
                    return Ok(self.insert(parents, value));
                }
                if is_multi_agent_v2_feature_path(segments) {
                    let existing = self
                        .doc
                        .get("features")
                        .and_then(TomlItem::as_table_like)
                        .and_then(|features| features.get("multi_agent_v2"));
                    if value.as_bool().is_some()
                        && existing.is_some_and(|feature| feature.as_table_like().is_some())
                    {
                        let mut enabled_segments = segments.clone();
                        enabled_segments.push("enabled".to_string());
                        return Ok(self.insert(&enabled_segments, value));
                    }
                    if let Some(existing) = existing.filter(|feature| feature.as_bool().is_some())
                        && let Some(feature) = value.as_table_like_mut()
                    {
                        if let Some(enabled) = feature.get_mut("enabled") {
                            Self::preserve_decor(existing, enabled);
                        } else {
                            feature.insert("enabled", existing.clone());
                        }
                    }
                }
                Ok(self.insert(segments, value))
            }
            ConfigEdit::ClearPath { segments } => Ok(self.remove(segments)),
            ConfigEdit::SetProjectTrustLevel { path, level } => {
                // Delegate to the existing, tested logic in config.rs to
                // ensure tables are explicit and migration is preserved.
                crate::config::set_project_trust_level_inner(
                    &mut self.doc,
                    path.as_path(),
                    *level,
                )?;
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

    // Compare normalized typed IDs without cleaning up or reformatting any stored entry.
    fn has_tool_suggest_disabled_tool(&self, disabled_tool: &ToolSuggestDisabledTool) -> bool {
        let item = self
            .doc
            .get("tool_suggest")
            .and_then(TomlItem::as_table_like)
            .and_then(|table| table.get("disabled_tools"));
        let is_duplicate = |existing: ToolSuggestDisabledTool| {
            existing.normalized().as_ref() == Some(disabled_tool)
        };
        match item {
            Some(TomlItem::Value(toml_edit::Value::Array(array))) => array
                .iter()
                .filter_map(document_helpers::parse_tool_suggest_disabled_tool)
                .any(is_duplicate),
            Some(TomlItem::ArrayOfTables(tables)) => tables
                .iter()
                .filter_map(document_helpers::parse_tool_suggest_disabled_tool_table)
                .any(is_duplicate),
            _ => false,
        }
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
            return self.write_value(&["tool_suggest", "disabled_tools"], new_items);
        };

        match parent.get_mut("disabled_tools") {
            Some(TomlItem::Value(toml_edit::Value::Array(array))) => {
                let entry = new_items
                    .as_array_mut()
                    .expect("disabled tools serialize to an array")
                    .remove(0);
                array.push(entry);
            }
            Some(TomlItem::ArrayOfTables(tables)) => {
                let mut entry = new_items
                    .into_array_of_tables()
                    .expect("disabled tools serialize to an array of inline tables")
                    .remove(0);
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
        true
    }

    fn replace_mcp_servers(&mut self, servers: &BTreeMap<String, McpServerConfig>) -> bool {
        if servers.is_empty() {
            return self.clear(&["mcp_servers"]);
        }

        let root = self.doc.as_table_mut();
        if !root.contains_key("mcp_servers") {
            root.insert(
                "mcp_servers",
                TomlItem::Table(document_helpers::new_implicit_table()),
            );
        }

        let Some(item) = root.get_mut("mcp_servers") else {
            return false;
        };

        if document_helpers::ensure_table_for_write(item).is_none() {
            *item = TomlItem::Table(document_helpers::new_implicit_table());
        }

        let Some(table) = item.as_table_mut() else {
            return false;
        };

        let keys_to_remove: Vec<String> = table
            .iter()
            .map(|(key, _)| key.to_string())
            .filter(|key| !servers.contains_key(key.as_str()))
            .collect();

        for key in keys_to_remove {
            table.remove(&key);
        }

        for (name, config) in servers {
            if let Some(existing) = table.get_mut(name.as_str()) {
                let replacement = serialize_mcp_server_for_edit(config, Some(existing));
                if let Some(inline) = existing.as_inline_table_mut()
                    && let Some(replacement) = replacement.as_inline_table()
                {
                    document_helpers::merge_inline_table(inline, replacement.clone());
                } else {
                    *existing = replacement;
                }
            } else {
                table.insert(name, serialize_mcp_server(config));
            }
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
        let mut remove_skills_table = false;
        let mut mutated = false;

        {
            let root = self.doc.as_table_mut();
            let skills_item = match root.get_mut("skills") {
                Some(item) => item,
                None => {
                    if enabled {
                        return Ok(false);
                    }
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
                if enabled {
                    return Ok(false);
                }
                *skills_item = TomlItem::Table(document_helpers::new_implicit_table());
            }
            let Some(skills_table) = skills_item.as_table_mut() else {
                return Ok(false);
            };

            let config_item = match skills_table.get_mut("config") {
                Some(item) => item,
                None => {
                    if enabled {
                        return Ok(false);
                    }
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

            let mut existing_indices = Vec::new();
            for (index, table) in overrides.iter().enumerate() {
                if skill_config_selector_matches(table, &selector, &mut self.skill_paths)? {
                    existing_indices.push(index);
                }
            }

            if enabled {
                if !existing_indices.is_empty() {
                    for index in existing_indices.into_iter().rev() {
                        // The entry also owns the user's catalog text. Enabling
                        // must not delete it along with the disabled flag.
                        match overrides.get_mut(index) {
                            Some(table) if table.contains_key("description_override") => {
                                table["enabled"] = value(true);
                            }
                            _ => {
                                overrides.remove(index);
                            }
                        }
                    }
                    mutated = true;
                    if overrides.is_empty() {
                        skills_table.remove("config");
                        if skills_table.is_empty() {
                            remove_skills_table = true;
                        }
                    }
                }
            } else if !existing_indices.is_empty() {
                for index in existing_indices {
                    if let Some(table) = overrides.get_mut(index) {
                        write_skill_config_selector(table, &selector);
                        table["enabled"] = value(false);
                        mutated = true;
                    }
                }
            } else {
                let mut entry = TomlTable::new();
                entry.set_implicit(false);
                write_skill_config_selector(&mut entry, &selector);
                entry["enabled"] = value(false);
                overrides.push(entry);
                mutated = true;
            }
        }

        if remove_skills_table {
            let root = self.doc.as_table_mut();
            root.remove("skills");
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

        if last == "enabled"
            && is_multi_agent_v2_feature_path(parents)
            && self
                .doc
                .get("features")
                .and_then(TomlItem::as_table_like)
                .and_then(|features| features.get("multi_agent_v2"))
                .is_some_and(|feature| feature.as_bool().is_some())
        {
            return self.remove(parents);
        }

        let Some(parent) = self.descend(parents, TraversalMode::Existing) else {
            return false;
        };

        parent.remove(last).is_some()
    }

    fn descend(&mut self, segments: &[String], mode: TraversalMode) -> Option<&mut TomlTable> {
        let mut current = self.doc.as_table_mut();

        for (index, segment) in segments.iter().enumerate() {
            match mode {
                TraversalMode::Create => {
                    if !current.contains_key(segment.as_str()) {
                        current.insert(
                            segment.as_str(),
                            TomlItem::Table(document_helpers::new_implicit_table()),
                        );
                    }

                    let item = current.get_mut(segment.as_str())?;
                    if is_multi_agent_v2_feature_path(&segments[..=index])
                        && item.as_bool().is_some()
                    {
                        let mut feature = document_helpers::new_implicit_table();
                        feature.insert("enabled", item.clone());
                        *item = TomlItem::Table(feature);
                    }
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

fn config_base_dir(config_path: &Path) -> anyhow::Result<AbsolutePathBuf> {
    AbsolutePathBuf::relative_to_current_dir(config_path)?
        .parent()
        .context("config path has no parent")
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

fn skill_config_selector_matches(
    table: &TomlTable,
    selector: &SkillConfigSelector,
    paths: &mut SkillConfigPaths<'_>,
) -> anyhow::Result<bool> {
    let path = table.get("path").and_then(TomlItem::as_str);
    let name = table
        .get("name")
        .and_then(TomlItem::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());

    match (path, name, selector) {
        (Some(path), None, SkillConfigSelector::Path(selected)) => {
            Ok(paths.normalize(Path::new(path))? == selected.as_path())
        }
        (None, Some(name), SkillConfigSelector::Name(selected)) => Ok(name == selected.as_str()),
        _ => Ok(false),
    }
}

fn write_skill_config_selector(table: &mut TomlTable, selector: &SkillConfigSelector) {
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
                table["path"] = value(path.to_string_lossy().into_owned());
            }
        }
    }
}

/// Persist edits using a blocking strategy.
pub fn apply_blocking(codex_home: &Path, edits: &[ConfigEdit]) -> anyhow::Result<()> {
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    apply_blocking_to_resolved_file(&config_path, edits, None).map(|_| ())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConfigApplyOutcome {
    Applied,
    VersionConflict,
}

impl ConfigApplyOutcome {
    fn require_applied(self) -> anyhow::Result<()> {
        match self {
            Self::Applied => Ok(()),
            Self::VersionConflict => {
                anyhow::bail!(
                    "configuration was modified since last read; fetch the latest version and retry"
                )
            }
        }
    }
}

fn apply_blocking_to_resolved_file(
    resolved_config_file: &Path,
    edits: &[ConfigEdit],
    expected_version: Option<&str>,
) -> anyhow::Result<ConfigApplyOutcome> {
    prepare_blocking_to_resolved_file_with_snapshot(
        resolved_config_file, edits, expected_version, |_, _| Ok(()),
    )?.commit().map(|receipt| match receipt {
        Some(()) => ConfigApplyOutcome::Applied,
        None => ConfigApplyOutcome::VersionConflict,
    })
}

struct PreparedConfigWrite<T> {
    _lock: codex_file_system::AtomicWriteLock,
    write_path: PathBuf,
    contents: Option<String>,
    receipt: Option<T>,
}

impl<T> PreparedConfigWrite<T> {
    fn commit(self) -> anyhow::Result<Option<T>> {
        if let Some(contents) = self.contents {
            write_atomically(&self.write_path, &contents).with_context(|| {
                format!("failed to persist config at {}", self.write_path.display())
            })?;
        }
        Ok(self.receipt)
    }
}

fn prepare_blocking_to_resolved_file_with_snapshot<T>(
    resolved_config_file: &Path,
    edits: &[ConfigEdit],
    expected_version: Option<&str>,
    snapshot: impl FnOnce(&str, Option<toml::Value>) -> anyhow::Result<T>,
) -> anyhow::Result<PreparedConfigWrite<T>> {
    let (write_paths, lock) = acquire_resolved_atomic_write_lock(resolved_config_file)
        .with_context(|| {
            format!(
                "failed to lock config at {}",
                resolved_config_file.display()
            )
        })?;

    let prepare = |receipt, contents| PreparedConfigWrite {
        _lock: lock,
        write_path: write_paths.write_path,
        contents,
        receipt,
    };
    let serialized = match write_paths.read_path {
        Some(path) => match std::fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(err) => return Err(err.into()),
        },
        None => String::new(),
    };

    let versioned_value = if let Some(expected_version) = expected_version {
        let value = toml::from_str(&serialized)?;
        if version_for_toml(&value) != expected_version {
            return Ok(prepare(None, None));
        }
        Some(value)
    } else {
        None
    };

    if edits.is_empty() {
        return Ok(prepare(Some(snapshot(&serialized, versioned_value)?), None));
    }

    let mut doc = if serialized.is_empty() {
        DocumentMut::new()
    } else {
        serialized.parse::<DocumentMut>()?
    };

    // The semantic paths above refer to migrated configuration. Canonicalize
    // under this same writer lock so clearing one cannot resurrect a raw alias.
    let original = match versioned_value {
        Some(value) => value,
        None => toml::from_str(&serialized)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?,
    };
    let migrated = codex_config::loader::migrate_config_document_from_value(
        &mut doc,
        &original,
        resolved_config_file,
    )?;
    let mut document = ConfigDocument::new(doc, resolved_config_file);
    let mut mutated = false;

    for edit in edits {
        mutated |= document.apply(edit)?;
    }

    // An already-persisted preference is a byte-level no-op even if the
    // loaded document needed an unrelated in-memory migration.
    if !mutated
        && (!migrated
            || edits.iter().all(|edit| match edit {
                ConfigEdit::AddToolSuggestDisabledTool(disabled_tool) => disabled_tool
                    .normalized()
                    .is_some_and(|entry| document.has_tool_suggest_disabled_tool(&entry)),
                _ => false,
            }))
    {
        return Ok(prepare(Some(snapshot(&serialized, Some(original))?), None));
    }

    let updated = document.doc.to_string();
    // The edit steps can report a change even when the final bytes are identical.
    if updated == serialized {
        return Ok(prepare(Some(snapshot(&serialized, Some(original))?), None));
    }
    // Construct any fallible receipt from the exact buffer before committing,
    // while the same lock still excludes independent writers.
    Ok(prepare(Some(snapshot(&updated, None)?), Some(updated)))
}

/// Persist edits asynchronously by offloading the blocking writer.
///
pub async fn apply(codex_home: &Path, edits: Vec<ConfigEdit>) -> anyhow::Result<()> {
    let codex_home = codex_home.to_path_buf();
    let config_path = codex_home.join(CONFIG_TOML_FILE);
    task::spawn_blocking(move || apply_blocking_to_resolved_file(&config_path, &edits, None))
        .await
        .context("config persistence task panicked")??;
    Ok(())
}

/// Fluent builder to batch config edits and apply them atomically.
#[derive(Default)]
pub struct ConfigEditsBuilder {
    config_path: PathBuf,
    edits: Vec<ConfigEdit>,
    expected_version: Option<String>,
}

impl ConfigEditsBuilder {
    pub fn new(codex_home: &Path) -> Self {
        Self::for_config_path(&codex_home.join(CONFIG_TOML_FILE))
    }

    pub fn for_config(config: &crate::config::Config) -> Self {
        let config_path = config
            .config_layer_stack
            .get_user_config_file()
            .map(codex_utils_absolute_path::AbsolutePathBuf::to_path_buf)
            .unwrap_or_else(|| config.codex_home.join(CONFIG_TOML_FILE).to_path_buf());
        Self::for_config_path(&config_path)
    }

    pub fn for_config_path(config_path: &Path) -> Self {
        Self {
            config_path: config_path.to_path_buf(),
            edits: Vec::new(),
            expected_version: None,
        }
    }

    pub fn set_model(mut self, model: Option<&str>, effort: Option<ReasoningEffort>) -> Self {
        self.edits.push(ConfigEdit::SetModel {
            model: model.map(ToOwned::to_owned),
            effort,
        });
        self
    }

    pub fn set_service_tier(mut self, service_tier: Option<String>) -> Self {
        self.edits.push(ConfigEdit::SetServiceTier { service_tier });
        self
    }

    pub fn set_personality(mut self, personality: Option<Personality>) -> Self {
        self.edits
            .push(ConfigEdit::SetModelPersonality { personality });
        self
    }

    pub fn set_hide_world_writable_warning(mut self, acknowledged: bool) -> Self {
        self.edits
            .push(ConfigEdit::SetNoticeHideWorldWritableWarning(acknowledged));
        self
    }

    pub fn set_hide_rate_limit_model_nudge(mut self, acknowledged: bool) -> Self {
        self.edits
            .push(ConfigEdit::SetNoticeHideRateLimitModelNudge(acknowledged));
        self
    }

    pub fn record_model_migration_seen(mut self, from: &str, to: &str) -> Self {
        self.edits.push(ConfigEdit::RecordModelMigrationSeen {
            from: from.to_string(),
            to: to.to_string(),
        });
        self
    }

    pub fn set_model_availability_nux_count(mut self, shown_count: &HashMap<String, u32>) -> Self {
        self.edits
            .extend(model_availability_nux_count_edits(shown_count));
        self
    }

    /// Refuses to overwrite or remove an undecodable server entry. Repair it before retrying.
    pub fn replace_mcp_servers(mut self, servers: &BTreeMap<String, McpServerConfig>) -> Self {
        self.edits
            .push(ConfigEdit::ReplaceMcpServers(servers.clone()));
        self
    }

    pub fn set_project_trust_level<P: Into<PathBuf>>(
        mut self,
        project_path: P,
        trust_level: TrustLevel,
    ) -> Self {
        self.edits.push(ConfigEdit::SetProjectTrustLevel {
            path: project_path.into(),
            level: trust_level,
        });
        self
    }

    /// Enable or disable a feature flag by key under the `[features]` table.
    ///
    /// Persist an explicit value even when it matches the default, so a
    /// lower-precedence config layer cannot undo the requested toggle.
    pub fn set_feature_enabled(mut self, key: &str, enabled: bool) -> Self {
        self.edits.push(ConfigEdit::SetFeatureEnabled {
            key: key.to_string(),
            enabled,
        });
        self
    }

    pub fn set_windows_sandbox_mode(mut self, mode: &str) -> Self {
        self.edits.push(ConfigEdit::SetPath {
            segments: vec!["windows".to_string(), "sandbox".to_string()],
            value: value(mode),
        });
        self
    }

    pub fn clear_legacy_windows_sandbox_keys(mut self) -> Self {
        for key in [
            "experimental_windows_sandbox",
            "elevated_windows_sandbox",
            "enable_experimental_windows_sandbox",
        ] {
            let segments = vec!["features".to_string(), key.to_string()];
            self.edits.push(ConfigEdit::ClearPath { segments });
        }
        self
    }

    pub fn set_session_picker_view(mut self, mode: SessionPickerViewMode) -> Self {
        self.edits.push(ConfigEdit::SetPath {
            segments: vec!["tui".to_string(), "session_picker_view".to_string()],
            value: value(mode.to_string()),
        });
        self
    }

    pub fn with_edits<I>(mut self, edits: I) -> Self
    where
        I: IntoIterator<Item = ConfigEdit>,
    {
        self.edits.extend(edits);
        self
    }

    pub fn with_expected_version(mut self, expected_version: Option<String>) -> Self {
        self.expected_version = expected_version;
        self
    }

    /// Apply edits on a blocking thread, returning an error on version conflict.
    pub fn apply_blocking(self) -> anyhow::Result<()> {
        self.apply_blocking_with_outcome()?.require_applied()
    }

    pub fn apply_blocking_with_outcome(self) -> anyhow::Result<ConfigApplyOutcome> {
        apply_blocking_to_resolved_file(
            &self.config_path,
            &self.edits,
            self.expected_version.as_deref(),
        )
    }

    /// Return the loader-canonical semantic document of this commit (or None
    /// on version conflict), including a no-op's locked current document.
    /// Read-time migration does not rewrite a no-op, and all fallible receipt
    /// construction completes before persistence.
    pub fn apply_blocking_with_config(self) -> anyhow::Result<Option<toml::Value>> {
        self.prepare_blocking_with_config()?()
    }

    /// Stage the receipt and bytes under the writer lock. The returned operation
    /// retains that lock; dropping it without calling it leaves config untouched.
    pub fn prepare_blocking_with_config(
        self,
    ) -> anyhow::Result<impl FnOnce() -> anyhow::Result<Option<toml::Value>>> {
        let prepared = prepare_blocking_to_resolved_file_with_snapshot(
            &self.config_path,
            &self.edits,
            self.expected_version.as_deref(),
            |serialized, parsed| {
                let value = match parsed {
                    Some(value) => value,
                    None => toml::from_str(serialized)?,
                };
                // A generic edit can reintroduce an old field or change
                // config_version; the receipt should still match loader semantics.
                let config = codex_config::loader::migrate_config_toml(value, &self.config_path)?;
                let base_dir = config_base_dir(&self.config_path)?;
                Ok(codex_config::loader::resolve_relative_paths_in_config_toml(
                    config, base_dir.as_path(),
                )?)
            },
        )?;
        Ok(move || prepared.commit())
    }

    /// Apply edits asynchronously via a blocking offload, returning an error on version conflict.
    pub async fn apply(self) -> anyhow::Result<()> {
        self.apply_with_outcome().await?.require_applied()
    }

    pub async fn apply_with_outcome(self) -> anyhow::Result<ConfigApplyOutcome> {
        task::spawn_blocking(move || {
            apply_blocking_to_resolved_file(
                &self.config_path,
                &self.edits,
                self.expected_version.as_deref(),
            )
        })
        .await
        .context("config persistence task panicked")?
    }
}

