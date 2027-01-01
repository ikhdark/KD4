//! Owns applying a client's edits to the user's config file.

use super::ConfigManagerError;
use super::key_path::KEY_PATH_EMPTY;
use super::key_path::LayerPathValue;
use super::key_path::layer_path_value;
use super::otel_headers::redact_otel_exporter_headers;
use super::otel_headers::restore_redacted_otel_headers;
use super::parse_key_path;
use super::value_at_path;
use crate::config_layer::config_layer_metadata_to_api;
use crate::config_manager::ConfigManager;
use crate::config_manager::policy_generation::MAX_REPEATS;
use crate::config_manager::policy_generation::is_generation_change;
use codex_app_server_protocol_types::ConfigBatchWriteParams;
use codex_app_server_protocol_types::ConfigValueWriteParams;
use codex_app_server_protocol_types::ConfigWriteErrorCode;
use codex_app_server_protocol_types::ConfigWriteResponse;
use codex_app_server_protocol_types::MergeStrategy;
use codex_app_server_protocol_types::OverriddenMetadata;
use codex_app_server_protocol_types::WriteStatus;
use codex_config::CONFIG_TOML_FILE;
use codex_config::ConfigEdit;
use codex_config::ConfigEditsBuilder;
use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerMetadata;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::merge_owned_config_values;
use codex_core::config::validate_feature_requirements_for_config_toml;
use codex_file_system::SymlinkWritePaths;
use codex_file_system::resolve_symlink_write_paths;
use codex_protocol::timing::observations;
use codex_utils_absolute_path as path_utils;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Value as JsonValue;
use std::borrow::Cow;
use std::path::PathBuf;
use toml::Value as TomlValue;
use toml_edit::Item as TomlItem;

type RequestedEdit = (String, JsonValue, MergeStrategy);

enum WriteAttempt {
    Written(ConfigWriteResponse),
    /// Another writer came first and nothing was written. Holds the error for the client.
    Overtaken(ConfigManagerError),
}

const USER_CONFIG_PATH_UNRESOLVED: &str = "failed to resolve user config path";

impl ConfigManagerError {
    fn version_conflict() -> Self {
        Self::write(
            ConfigWriteErrorCode::ConfigVersionConflict,
            "Configuration was modified since last read. Fetch latest version and retry.",
        )
    }

    fn invalid_edit(message: String) -> Self {
        Self::write(ConfigWriteErrorCode::ConfigValidationError, message)
    }

    fn invalid_config(err: impl std::fmt::Display) -> Self {
        Self::invalid_edit(format!("Invalid configuration: {err}"))
    }
}

impl ConfigManager {
    pub async fn write_value(
        &self,
        params: ConfigValueWriteParams,
    ) -> Result<ConfigWriteResponse, ConfigManagerError> {
        let edits = vec![(params.key_path, params.value, params.merge_strategy)];
        self.apply_edits(params.file_path, params.expected_version, edits)
            .await
    }

    pub async fn batch_write(
        &self,
        params: ConfigBatchWriteParams,
    ) -> Result<ConfigWriteResponse, ConfigManagerError> {
        let edits = params
            .edits
            .into_iter()
            .map(|edit| (edit.key_path, edit.value, edit.merge_strategy))
            .collect();

        self.apply_edits(params.file_path, params.expected_version, edits)
            .await
    }

    async fn apply_edits(
        &self,
        file_path: Option<String>,
        expected_version: Option<String>,
        edits: Vec<RequestedEdit>,
    ) -> Result<ConfigWriteResponse, ConfigManagerError> {
        let allowed_path = self.user_config_path();
        let provided_path = match file_path {
            Some(path) => AbsolutePathBuf::from_absolute_path(PathBuf::from(path))
                .map_err(|err| ConfigManagerError::io(USER_CONFIG_PATH_UNRESOLVED, err))?,
            None => allowed_path.clone(),
        };

        if !path_utils::paths_match_after_normalization(&allowed_path, &provided_path) {
            return Err(ConfigManagerError::write(
                ConfigWriteErrorCode::ConfigLayerReadonly,
                "Only writes to the user config are allowed",
            ));
        }

        for _ in 0..MAX_REPEATS {
            let attempt =
                self.try_apply_edits(&allowed_path, &provided_path, expected_version.as_deref(), &edits);
            if let WriteAttempt::Written(response) = attempt.await? {
                return Ok(response);
            }
        }
        let attempt =
            self.try_apply_edits(&allowed_path, &provided_path, expected_version.as_deref(), &edits);
        match attempt.await? {
            WriteAttempt::Written(response) => Ok(response),
            WriteAttempt::Overtaken(error) => Err(error),
        }
    }

    async fn try_apply_edits(
        &self,
        allowed_path: &AbsolutePathBuf,
        provided_path: &AbsolutePathBuf,
        expected_version: Option<&str>,
        edits: &[RequestedEdit],
    ) -> Result<WriteAttempt, ConfigManagerError> {
        // Capture the exact on-disk representation before loading the config
        // layer. The client version fingerprints the loader's projection,
        // while the atomic writer compares the raw TOML under its file lock.
        // Feature normalization preserves intent against the latest document.
        // Reject an intervening write rather than validate/report an older view.
        let writer_expected_version = Some(codex_config::version_for_toml(
            &read_raw_user_config(allowed_path).await?,
        ));
        let policy_generation = self.policy_generation();
        let layers = self
            .load_thread_agnostic_config()
            .await
            .map_err(|err| ConfigManagerError::io("failed to load configuration", err))?;
        let user_layer = match layers.get_active_user_layer() {
            Some(layer) => Cow::Borrowed(layer),
            None => Cow::Owned(create_empty_user_layer(allowed_path).await?),
        };

        let inherited_config = layers.effective_config();
        let mut user_config = user_layer.config.clone();
        let mut parsed_segments = Vec::new();
        let mut set_paths = Vec::new();
        let mut config_edits = Vec::new();

        for (key_path, value, strategy) in edits {
            let mut segments = parse_key_path(key_path).map_err(ConfigManagerError::invalid_edit)?;
            let original_value = value_at_path(&user_config, &segments).cloned();
            // An array is stored whole, also when the edit names one of its elements.
            let stored_path = whole_array_path(&user_config, &segments).to_vec();
            let original_stored = value_at_path(&user_config, &stored_path).cloned();
            let parsed_value =
                parse_value(value.clone()).map_err(ConfigManagerError::invalid_edit)?;
            let upsert = match strategy {
                MergeStrategy::Replace => false,
                MergeStrategy::Upsert => true,
            };
            apply_merge(&mut user_config, &segments, parsed_value.as_ref(), upsert)
                .map_err(ConfigManagerError::invalid_edit)?;
            restore_redacted_otel_headers(&mut user_config, &user_layer.config, &inherited_config)
                .map_err(ConfigManagerError::invalid_edit)?;

            let updated_stored = value_at_path(&user_config, &stored_path).cloned();
            if original_stored != updated_stored {
                let edit = match updated_stored {
                    Some(value) => set_path_edit(stored_path, &value)?,
                    None => ConfigEdit::ClearPath {
                        segments: stored_path,
                    },
                };
                config_edits.push(edit);
            }
            if parsed_value.is_some() {
                set_paths.push(segments.clone());
            }

            record_edit_paths(
                &mut parsed_segments,
                &mut segments,
                parsed_value.as_ref(),
                original_value.as_ref(),
                upsert,
            );
        }

        // The client edited an older document. Only a change to the same settings is a conflict.
        if let Some(expected) = expected_version
            && expected != user_layer.version
            && !self.read_versions.document(expected).is_some_and(|read| {
                parsed_segments.iter().all(|path| {
                    let path = whole_array_path(&user_layer.config, path);
                    value_at_path(&read, path) == value_at_path(&user_layer.config, path)
                })
            })
        {
            return Err(ConfigManagerError::version_conflict());
        }

        // hooks/list returns an opaque declaration/content approval value for plugin
        // hooks. Hook discovery compares the declaration and the content separately.
        if let Some(states) = user_config
            .get_mut("hooks")
            .and_then(|hooks| hooks.get_mut("state"))
            .and_then(TomlValue::as_table_mut)
        {
            for (key, state) in states {
                let Some(state) = state.as_table_mut() else {
                    continue;
                };
                let Some((declaration, content)) = state
                    .get("trusted_hash")
                    .and_then(TomlValue::as_str)
                    .and_then(|hash| hash.split_once('/'))
                    .map(|(declaration, content)| (declaration.to_owned(), content.to_owned()))
                else {
                    continue;
                };
                for (field, hash) in [
                    ("trusted_hash", declaration),
                    ("trusted_content_hash", content),
                ] {
                    let value = TomlValue::String(hash);
                    config_edits.push(set_path_edit(
                        vec!["hooks".into(), "state".into(), key.clone(), field.into()],
                        &value,
                    )?);
                    state.insert(field.to_string(), value);
                }
            }
        }

        // A user layer can inherit its MCP transport. Validate its own
        // fields before overrides, then the complete effective document.
        let user_config_toml = codex_config::validate_user_config_fragment(
            user_config.clone(),
            allowed_path.as_path(),
            self.strict_config,
        )
        .map_err(ConfigManagerError::invalid_config)?;
        refuse_unknown_settings(&user_config, &set_paths)?;
        validate_feature_requirements_for_config_toml(
            &user_config_toml,
            layers.requirements().feature_requirements.as_ref(),
        )
        .map_err(ConfigManagerError::invalid_config)?;
        let updated_layers = layers.with_user_config(allowed_path, user_config);
        let effective_config = updated_layers
            .deserialize_effective_config()
            .map_err(ConfigManagerError::invalid_config)?;
        codex_core::config::validate_runtime_settings(&effective_config)
            .map_err(ConfigManagerError::invalid_config)?;
        codex_core::config::validate_default_permissions(&effective_config, layers.requirements_toml())
            .map_err(ConfigManagerError::invalid_config)?;

        let builder = ConfigEditsBuilder::for_config_path(allowed_path.as_path())
            .with_edits(config_edits)
            .with_expected_version(writer_expected_version);
        let manager = self.clone();
        let write_id = observations::next_instance().to_string();
        let observation = observations::Span::start_queued(
            "config_write", "", "", &write_id, serde_json::Value::Null);
        // Acquire the file lock and prepare the edit without holding the policy
        // or auth read fence. Recheck the epoch before committing, with the file
        // lock still held, so a policy change during staging cannot authorize it.
        let committed_config = tokio::task::spawn_blocking(move || {
            let _ = observations::enqueue_runtime(
                "config_write_worker_started", "", "", &write_id, serde_json::Value::Null);
            manager.validate_policy_generation(policy_generation)?;
            let prepared = builder.prepare_blocking_with_config();
            manager.commit_config_with_current_policy(policy_generation, || {
                prepared.and_then(|commit| commit())
            })
        })
            .await
            .map_err(|err| ConfigManagerError::io("config persistence task failed", std::io::Error::other(err)))?;
        let committed_config = match committed_config {
            Ok(committed) => committed
                .map_err(|err| ConfigManagerError::anyhow("failed to persist config.toml", err))?,
            Err(err) => {
                let overtaken = is_generation_change(&err);
                let error = ConfigManagerError::io("configuration policy changed before commit", err);
                return if overtaken { Ok(WriteAttempt::Overtaken(error)) } else { Err(error) };
            }
        };
        let Some(committed_config) = committed_config else {
            return Ok(WriteAttempt::Overtaken(ConfigManagerError::version_conflict()));
        };

        observation.finish("committed", serde_json::Value::Null);

        // The locked writer projected the exact serialized commit as the loader
        // sees it. No unlocked or fallible reload follows.
        let committed_version = codex_config::version_for_toml(&committed_config);
        self.read_versions.remember(&committed_version, &committed_config);
        let updated_layers = layers.with_user_config(allowed_path, committed_config);
        let effective = updated_layers.effective_config();
        let overridden = overridden_edits(&updated_layers, &effective, &parsed_segments);
        let status = overridden
            .as_ref()
            .map(|_| WriteStatus::OkOverridden)
            .unwrap_or(WriteStatus::Ok);

        Ok(WriteAttempt::Written(ConfigWriteResponse {
            status,
            version: committed_version,
            file_path: provided_path.clone(),
            overridden_metadata: overridden,
        }))
    }
}

/// Refuses a setting that this build does not know. Clearing one is allowed, and so is writing back
/// a table that holds one. Features are left to each session, which names the unknown ones.
fn refuse_unknown_settings(
    user_config: &TomlValue,
    set_paths: &[Vec<String>],
) -> Result<(), ConfigManagerError> {
    let unknown = codex_config::ignored_settings(user_config);
    let refused = unknown
        .iter()
        .filter(|unknown| unknown[0] != "features")
        .find(|unknown| set_paths.iter().any(|path| path.starts_with(unknown)));
    match refused {
        Some(setting) => Err(ConfigManagerError::invalid_edit(format!(
            "Unknown setting {}; nothing was written",
            codex_config::describe_unknown_setting(setting)
        ))),
        None => Ok(()),
    }
}

async fn read_raw_user_config(
    config_toml: &AbsolutePathBuf,
) -> Result<TomlValue, ConfigManagerError> {
    let SymlinkWritePaths {
        read_path,
        write_path: _,
    } = resolve_symlink_write_paths(config_toml.as_path())
        .map_err(|err| ConfigManagerError::io(USER_CONFIG_PATH_UNRESOLVED, err))?;
    let toml_value = match read_path {
        Some(path) => match tokio::fs::read_to_string(&path).await {
            Ok(contents) => toml::from_str(&contents).map_err(|err| {
                ConfigManagerError::toml("failed to parse existing user config.toml", err)
            })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                TomlValue::Table(toml::map::Map::new())
            }
            Err(err) => {
                return Err(ConfigManagerError::io(
                    "failed to read user config.toml",
                    err,
                ));
            }
        },
        None => TomlValue::Table(toml::map::Map::new()),
    };
    Ok(toml_value)
}

async fn create_empty_user_layer(
    config_toml: &AbsolutePathBuf,
) -> Result<ConfigLayerEntry, ConfigManagerError> {
    let toml_value = read_raw_user_config(config_toml).await?;
    Ok(ConfigLayerEntry::new(
        ConfigLayerSource::User {
            file: config_toml.clone(),
            profile: None,
        },
        toml_value,
    ))
}

fn parse_value(value: JsonValue) -> Result<Option<TomlValue>, String> {
    if value.is_null() {
        return Ok(None);
    }

    serde_json::from_value::<TomlValue>(value)
        .map(Some)
        .map_err(|err| format!("invalid value: {err}"))
}

fn apply_merge(
    root: &mut TomlValue,
    segments: &[String],
    value: Option<&TomlValue>,
    upsert: bool,
) -> Result<(), String> {
    let Some((last, parents)) = segments.split_last() else {
        return Err(KEY_PATH_EMPTY.to_string());
    };

    // Missing clears are no-ops.
    let mut current = &mut *root;
    let mut inside_array = false;
    for segment in parents {
        current = match current {
            TomlValue::Table(table) => {
                if value.is_none() && !table.contains_key(segment) {
                    return Ok(());
                }
                table
                    .entry(segment.clone())
                    .or_insert_with(|| TomlValue::Table(toml::map::Map::new()))
            }
            TomlValue::Array(items) => {
                inside_array = true;
                match array_index(items, segment) {
                    Ok(index) => &mut items[index],
                    Err(_) if value.is_none() => return Ok(()),
                    Err(err) => return Err(err),
                }
            }
            _ if value.is_none() => return Ok(()),
            _ => return Err(NON_TABLE_PARENT.to_string()),
        };
    }

    let Some(value) = value else {
        match current {
            TomlValue::Table(table) => {
                table.remove(last);
            }
            TomlValue::Array(items) => {
                if let Ok(index) = array_index(items, last) {
                    items.remove(index);
                }
            }
            _ => {}
        }
        return Ok(());
    };
    let previous = match current {
        TomlValue::Table(table) => {
            table.entry(last.clone()).or_insert_with(|| TomlValue::Boolean(false))
        }
        TomlValue::Array(items) => {
            let index = array_index(items, last)?;
            &mut items[index]
        }
        _ => return Err(NON_TABLE_PARENT.to_string()),
    };
    if !(upsert && previous.is_table() && value.is_table()) {
        *previous = value.clone();
    } else if inside_array {
        merge_owned_config_values(previous, value.clone());
    } else {
        // Merge only the requested subtree into the original document.
        merge_owned_config_values(root, sparse_overlay(segments, value));
    }
    Ok(())
}

const NON_TABLE_PARENT: &str = "cannot set value on non-table parent";

fn array_index(items: &[TomlValue], segment: &str) -> Result<usize, String> {
    segment.parse::<usize>().ok().filter(|index| *index < items.len()).ok_or_else(|| {
        format!("keyPath segment `{segment}` names no element of an array with {} elements", items.len())
    })
}

/// `segments` up to the first array on the way, or all of them.
fn whole_array_path<'a>(root: &TomlValue, segments: &'a [String]) -> &'a [String] {
    let array = (1..segments.len())
        .find(|length| value_at_path(root, &segments[..*length]).is_some_and(TomlValue::is_array));
    &segments[..array.unwrap_or(segments.len())]
}
fn sparse_overlay(segments: &[String], value: &TomlValue) -> TomlValue {
    segments.iter().rev().fold(value.clone(), |value, segment| {
        TomlValue::Table(toml::map::Map::from_iter([(segment.clone(), value)]))
    })
}

fn set_path_edit(
    segments: Vec<String>,
    value: &TomlValue,
) -> Result<ConfigEdit, ConfigManagerError> {
    Ok(ConfigEdit::SetPath {
        segments,
        value: toml_value_to_item(value)
            .map_err(|err| ConfigManagerError::anyhow("failed to build config edits", err))?,
    })
}

fn toml_value_to_item(value: &TomlValue) -> anyhow::Result<TomlItem> {
    match value {
        TomlValue::Table(table) => {
            let mut table_item = toml_edit::Table::new();
            table_item.set_implicit(false);
            for (key, val) in table {
                table_item.insert(key, toml_value_to_item(val)?);
            }
            Ok(TomlItem::Table(table_item))
        }
        other => Ok(TomlItem::Value(toml_value_to_value(other)?)),
    }
}

fn toml_value_to_value(value: &TomlValue) -> anyhow::Result<toml_edit::Value> {
    match value {
        TomlValue::String(val) => Ok(toml_edit::Value::from(val.clone())),
        TomlValue::Integer(val) => Ok(toml_edit::Value::from(*val)),
        TomlValue::Float(val) => Ok(toml_edit::Value::from(*val)),
        TomlValue::Boolean(val) => Ok(toml_edit::Value::from(*val)),
        TomlValue::Datetime(val) => Ok(toml_edit::Value::from(*val)),
        TomlValue::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(toml_value_to_value(item)?);
            }
            Ok(toml_edit::Value::Array(array))
        }
        TomlValue::Table(table) => {
            let mut inline = toml_edit::InlineTable::new();
            for (key, val) in table {
                inline.insert(key, toml_value_to_value(val)?);
            }
            Ok(toml_edit::Value::InlineTable(inline))
        }
    }
}

fn override_message(layer: &ConfigLayerSource) -> String {
    match layer {
        ConfigLayerSource::System { file } => {
            format!("Overridden by managed config (system): {}", file.display())
        }
        ConfigLayerSource::CloudBaseline { name, .. }
        | ConfigLayerSource::EnterpriseManaged { name, .. }
        | ConfigLayerSource::CloudSystemOverlay { name, .. } => {
            format!("Overridden by enterprise-managed config: {name}")
        }
        ConfigLayerSource::Project { dot_codex_folder } => format!(
            "Overridden by project config: {}/{CONFIG_TOML_FILE}",
            dot_codex_folder.display(),
        ),
        ConfigLayerSource::SessionFlags => "Overridden by session flags".to_string(),
        ConfigLayerSource::User { file, .. } => {
            format!("Overridden by user config: {}", file.display())
        }
        ConfigLayerSource::ManagedConfigToml { file } => {
            format!(
                "Overridden by managed_config.toml: {}",
                file.display()
            )
        }
    }
}

fn record_edit_paths(
    edits: &mut Vec<Vec<String>>,
    segments: &mut Vec<String>,
    value: Option<&TomlValue>,
    previous: Option<&TomlValue>,
    upsert: bool,
) {
    // Upsert inherits existing siblings. Use only the request's leaves, never
    // the final merged table, to choose which settings can be overridden.
    if upsert && let Some(TomlValue::Table(table)) = value {
        if table.is_empty() && !previous.is_some_and(TomlValue::is_table) {
            edits.push(segments.clone());
        }
        for (key, child) in table {
            segments.push(key.clone());
            let previous_child = previous
                .and_then(TomlValue::as_table)
                .and_then(|previous| previous.get(key));
            record_edit_paths(edits, segments, Some(child), previous_child, upsert);
            segments.pop();
        }
        return;
    }

    edits.push(segments.clone());
}

/// Adds every setting under `segments` that another layer overrides, with its key path.
fn collect_overridden(
    layers: &ConfigLayerStack,
    effective: &TomlValue,
    segments: &[String],
    overridden: &mut Vec<(String, OverriddenMetadata)>,
) {
    let Some(user_layer) = layers.get_active_user_layer() else {
        return;
    };
    let user_value = value_at_path(&user_layer.config, segments);
    let effective_value = value_at_path(effective, segments);

    // Table merges inherit unrelated lower-precedence leaves. Only requested
    // user leaves that actually differ can be overridden, not the whole table.
    if let Some(TomlValue::Table(table)) = user_value {
        if !table.is_empty() {
            for key in table.keys() {
                let mut leaf = segments.to_vec();
                leaf.push(key.clone());
                collect_overridden(layers, effective, &leaf, overridden);
            }
            return;
        }
        if effective_value.is_some_and(TomlValue::is_table) {
            return;
        }
    }

    if user_value == effective_value {
        return;
    }

    let Some(overriding_layer) = find_effective_layer(layers, segments) else {
        return;
    };
    let message = override_message(&overriding_layer.name);

    // Redact the whole OTEL table before selecting the path, which may name an
    // entire exporter or a single credential header.
    let effective_value = if segments.first().is_some_and(|segment| segment == "otel") {
        effective
            .get("otel")
            .and_then(|otel| serde_json::to_value(otel).ok())
            .and_then(|mut otel| {
                redact_otel_exporter_headers(&mut otel);
                segments[1..]
                    .iter()
                    .try_fold(&otel, |value, segment| value.get(segment.as_str()))
                    .cloned()
            })
    } else {
        effective_value.and_then(|value| serde_json::to_value(value).ok())
    }
    .unwrap_or(JsonValue::Null);

    overridden.push((
        segments.join("."),
        OverriddenMetadata {
            message,
            overriding_layer: config_layer_metadata_to_api(overriding_layer),
            effective_value,
        },
    ));
}

/// The response has room for one overridden setting. Its message names all of them.
fn overridden_edits(
    layers: &ConfigLayerStack,
    effective: &TomlValue,
    edits: &[Vec<String>],
) -> Option<OverriddenMetadata> {
    let mut overridden = Vec::new();
    for segments in edits {
        collect_overridden(layers, effective, segments, &mut overridden);
    }
    let all = overridden
        .iter()
        .map(|(path, metadata)| format!("{path}: {}", metadata.message))
        .collect::<Vec<_>>();
    let (_, mut first) = overridden.into_iter().next()?;
    if all.len() > 1 {
        first.message = all.join("\n");
    }
    Some(first)
}
fn find_effective_layer(
    layers: &ConfigLayerStack,
    segments: &[String],
) -> Option<ConfigLayerMetadata> {
    for layer in layers.layers_high_to_low() {
        // Clearing a user key intentionally exposes lower-precedence defaults.
        // Neither those defaults nor the user layer itself is an overrider.
        if matches!(layer.name, ConfigLayerSource::User { .. }) {
            break;
        }
        match layer_path_value(&layer.config, segments) {
            LayerPathValue::Present(_) | LayerPathValue::Replaced => {
                return Some(layer.metadata());
            }
            LayerPathValue::Missing => {}
        }
    }

    None
}
