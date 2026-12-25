//! Owns the general config edits: batching them, the version check and the receipt of the exact bytes.

use anyhow::Context;
use codex_protocol::config_types::TrustLevel;
use codex_utils_absolute_path::AbsolutePathBuf;
use std::path::Path;
use std::path::PathBuf;
use tokio::task;
use toml_edit::Item as TomlItem;

use crate::CONFIG_TOML_FILE;
use crate::fingerprint::version_for_toml;
use crate::types::ToolSuggestDisabledTool;
use super::document::ConfigDocument;
use super::locked_file::Edited;
use super::locked_file::LockedConfigFile;
use super::locked_file::stage_edit;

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

struct PreparedConfigWrite<T> {
    file: LockedConfigFile,
    contents: Option<String>,
    /// `None` when the file no longer has the expected version.
    receipt: Option<T>,
}

impl<T> PreparedConfigWrite<T> {
    fn commit(self) -> anyhow::Result<Option<T>> {
        if let Some(contents) = self.contents {
            self.file.publish(&contents).with_context(|| {
                format!("failed to persist config at {}", self.file.path().display())
            })?;
        }
        Ok(self.receipt)
    }
}

fn prepare_blocking<T>(
    config_path: &Path,
    edits: &[ConfigEdit],
    expected_version: Option<&str>,
    snapshot: impl FnOnce(&str, Option<toml::Value>) -> anyhow::Result<T>,
) -> anyhow::Result<PreparedConfigWrite<T>> {
    let file = LockedConfigFile::acquire(config_path)
        .with_context(|| format!("failed to lock config at {}", config_path.display()))?;
    let serialized = file.read()?;

    let versioned_value = if let Some(expected_version) = expected_version {
        let value = toml::from_str(&serialized)?;
        if version_for_toml(&value) != expected_version {
            return Ok(PreparedConfigWrite {
                file,
                contents: None,
                receipt: None,
            });
        }
        Some(value)
    } else {
        None
    };

    if edits.is_empty() {
        return Ok(PreparedConfigWrite {
            file,
            contents: None,
            receipt: Some(snapshot(&serialized, versioned_value)?),
        });
    }

    let (original, updated) = stage_edit(&serialized, |doc| {
        let original = match versioned_value {
            Some(value) => value,
            None => toml::from_str(&serialized)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?,
        };
        let mut document = ConfigDocument::new(doc);
        let mut changed = false;
        for edit in edits {
            changed |= document.apply(edit)?;
        }
        anyhow::Ok(Edited {
            changed,
            outcome: original,
        })
    })?;
    // Construct any fallible receipt from the exact buffer before committing,
    // while the same lock still excludes independent writers.
    let receipt = match &updated {
        Some(updated) => snapshot(updated, None)?,
        None => snapshot(&serialized, Some(original))?,
    };
    Ok(PreparedConfigWrite {
        file,
        contents: updated,
        receipt: Some(receipt),
    })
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
        let prepared = prepare_blocking(
            &self.config_path,
            &self.edits,
            self.expected_version.as_deref(),
            |serialized, parsed| {
                let value = match parsed {
                    Some(value) => value,
                    None => toml::from_str(serialized)?,
                };
                let base_dir = config_base_dir(&self.config_path)?;
                Ok(crate::loader::resolve_relative_paths_in_config_toml(
                    value, base_dir.as_path(),
                )?)
            },
        )?;
        Ok(move || prepared.commit())
    }

    /// Apply edits asynchronously via a blocking offload, returning an error on version conflict.
    pub async fn apply(self) -> anyhow::Result<()> {
        task::spawn_blocking(move || {
            let receipt = prepare_blocking(
                &self.config_path,
                &self.edits,
                self.expected_version.as_deref(),
                |_, _| Ok(()),
            )?
            .commit()?;
            receipt.context(
                "configuration was modified since last read; fetch the latest version and retry",
            )
        })
        .await
        .context("config persistence task panicked")?
    }
}

