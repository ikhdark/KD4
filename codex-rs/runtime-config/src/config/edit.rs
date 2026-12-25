use anyhow::Context;
use codex_config::CONFIG_TOML_FILE;
use codex_config::types::ToolSuggestDisabledTool;
use codex_config::version_for_toml;
use codex_file_system::acquire_resolved_atomic_write_lock;
use codex_file_system::write_atomically;
use codex_protocol::config_types::TrustLevel;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::path::Path;
use std::path::PathBuf;
use tokio::task;
use toml_edit::DocumentMut;
use toml_edit::Item as TomlItem;

use document::ConfigDocument;

mod disabled_tool_suggestions;
mod document;
mod project_trust;
mod toml_values;

/// Discrete config mutations supported by the persistence engine.
#[derive(Clone, Debug)]
pub enum ConfigEdit {
    /// Add a disabled tool suggestion under `[tool_suggest].disabled_tools`.
    AddToolSuggestDisabledTool(ToolSuggestDisabledTool),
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

fn config_base_dir(config_path: &Path) -> anyhow::Result<AbsolutePathBuf> {
    AbsolutePathBuf::relative_to_current_dir(config_path)?
        .parent()
        .context("config path has no parent")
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
    let mut document = ConfigDocument::new(doc);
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

