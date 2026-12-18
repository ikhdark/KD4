use anyhow::Context;
use codex_config::CONFIG_TOML_FILE;
use codex_config::types::McpServerConfig;
use codex_config::types::SessionPickerViewMode;
use codex_config::types::ToolSuggestDisabledTool;
use codex_config::version_for_toml;
use codex_file_system::acquire_resolved_atomic_write_lock;
use codex_file_system::write_atomically;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::TrustLevel;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use tokio::task;
use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;
use toml_edit::value;

use document::ConfigDocument;

mod document;
mod document_helpers;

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
    /// Set the value at the exact dotted path. Address individual multi-agent v2
    /// settings to preserve their siblings.
    SetPath {
        segments: Vec<String>,
        value: TomlItem,
    },
    /// Remove the value stored at the exact dotted path.
    ClearPath { segments: Vec<String> },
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

fn config_base_dir(config_path: &Path) -> anyhow::Result<AbsolutePathBuf> {
    AbsolutePathBuf::relative_to_current_dir(config_path)?
        .parent()
        .context("config path has no parent")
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

    let doc = if serialized.is_empty() {
        DocumentMut::new()
    } else {
        serialized.parse::<DocumentMut>()?
    };

    let original = match versioned_value {
        Some(value) => value,
        None => toml::from_str(&serialized)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?,
    };
    let mut document = ConfigDocument::new(doc, resolved_config_file);
    let mut mutated = false;

    for edit in edits {
        mutated |= document.apply(edit)?;
    }

    // An already-persisted preference is a byte-level no-op.
    if !mutated {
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
            .writable_user_config_file()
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
    /// All fallible receipt construction completes before persistence.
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
                let base_dir = config_base_dir(&self.config_path)?;
                Ok(codex_config::loader::resolve_relative_paths_in_config_toml(
                    value, base_dir.as_path(),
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

